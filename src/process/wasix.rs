//! FIREBOX wasi (`wasm32-wasmer-wasi`, env=p1) `tokio::process` backend (ESV).
//!
//! # Why this exists
//!
//! tokio gates the `process` feature OFF on `target_os = "wasi"` (`cfg_process!`)
//! because the **unix** `imp` (`src/process/unix/mod.rs`) detects child exit through
//! the **SIGCHLD signal reactor** (`Reaper<StdChild, _, Signal>` over
//! `tokio::signal::unix`). That reactor needs `mio::net::UnixStream::pair` (an AF_UNIX
//! self-pipe) — neither AF_UNIX nor a wasi signal reactor is wired on the firebox wasi
//! triple — and that is the *only* reason `process` is gated off there.
//!
//! Firebox doesn't need SIGCHLD at all. Its std fork
//! (`firebox-rust/.../sys/process/unix/wasix.rs`) implements child wait directly over
//! `wasi::proc_join`: a **blocking** `Child::wait()` (`proc_join(pid, 0)`) and a
//! **non-blocking** `Child::try_wait()` (`proc_join(pid, JOIN_FLAGS_NON_BLOCKING)`).
//! `proc_join` IS the native exit mechanism — on Linux you only get SIGCHLD, which is
//! why upstream tokio reaches for the signal reactor; on firebox we have a direct join.
//!
//! So this backend bridges the blocking `proc_join` into async via `spawn_blocking`
//! (no SIGCHLD reactor, no AF_UNIX, no #TD6 dependency). The child's stdin/stdout/stderr
//! pipes are made async exactly like the unix arm — wrapped in `PollEvented<Pipe>` over
//! **nonblocking** pipe fds (`fd_fdstat_set_flags(FDFLAGS_NONBLOCK)`), registered with
//! the **mio wasip1 `poll_oneoff` reactor** (the CN8 net arm; this arm reuses the
//! ESV-added `mio::wasi::SourceFd`).
//!
//! # Contract
//!
//! The generic `process/mod.rs` consumes from `imp`: `Child` (`id`/`try_wait`/`Future`
//! wait/`Kill`), `ChildStdio` (`AsyncRead`+`AsyncWrite`+`AsRawFd`), `build_child`,
//! `stdio<IntoRawFd>`, and `convert_to_stdio`. This file provides all of them with the
//! same shapes as the unix arm, swapping only the wait-future (proc_join instead of
//! SIGCHLD) and the pipe `event::Source` registration (mio wasi SourceFd).
//!
//! RETIREMENT: upstreamable to tokio-rs/mio + tokio-rs/tokio alongside the CN8 wasip1
//! client-socket arm — "wasip1 `tokio::process` for hosts that expose `proc_join` and
//! `poll_oneoff` fd readiness." Retires when that lands AND firebox's vendored tokio
//! tracks it. This is the durable substrate fix, not a temporary shim — there is no
//! separate "Path A" to supersede it; `proc_join` makes the SIGCHLD design unnecessary.

use crate::io::{AsyncRead, AsyncWrite, PollEvented, ReadBuf};
use crate::process::kill::Kill;
use crate::process::SpawnedChild;

use mio::event::Source;
use mio::wasi::SourceFd;
use std::fmt;
use std::fs::File;
use std::future::Future;
use std::io;
use std::os::wasi::io::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::pin::Pin;
use std::process::{Child as StdChild, ExitStatus, Stdio};
use std::task::{ready, Context, Poll};

/// Async wrapper over a `std::process::Child` for the firebox wasi triple.
///
/// Exit is detected via `spawn_blocking(|| std_child.wait())` — bridging firebox's
/// blocking `proc_join` into the async world. `try_wait`/`kill`/`id` operate on the
/// owned `StdChild` until the wait-future is first polled (after which the child has
/// been moved into the blocking task; `try_wait` then reports the cached status and
/// `kill` is a best-effort no-op, matching the post-`wait` reality).
pub(crate) struct Child {
    /// The pid, captured at construction so `id()` is always available even after the
    /// child is moved into the blocking wait task.
    pid: u32,
    /// The std child. `Some` until the wait-future is first polled, then `None`.
    inner: Option<StdChild>,
    /// The blocking-wait task, lazily spawned on first `poll`.
    wait: Option<crate::task::JoinHandle<io::Result<ExitStatus>>>,
    /// Cached exit status once the wait future has resolved.
    status: Option<ExitStatus>,
}

impl fmt::Debug for Child {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("Child").field("pid", &self.pid).finish()
    }
}

pub(crate) fn build_child(mut child: StdChild) -> io::Result<SpawnedChild> {
    let stdin = child.stdin.take().map(stdio).transpose()?;
    let stdout = child.stdout.take().map(stdio).transpose()?;
    let stderr = child.stderr.take().map(stdio).transpose()?;

    let pid = child.id();

    Ok(SpawnedChild {
        child: Child {
            pid,
            inner: Some(child),
            wait: None,
            status: None,
        },
        stdin,
        stdout,
        stderr,
    })
}

impl Child {
    pub(crate) fn id(&self) -> u32 {
        self.pid
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(status) = self.status {
            return Ok(Some(status));
        }
        // Before the wait-future is polled the std child is still owned, so a true
        // non-blocking `proc_join` is available.
        if let Some(child) = self.inner.as_mut() {
            let res = child.try_wait()?;
            if let Some(status) = res {
                self.status = Some(status);
            }
            return Ok(res);
        }
        // The child was moved into the blocking wait task and hasn't resolved yet.
        // We can't issue a second `proc_join` against a pid owned by that task, so
        // report "still running"; the async `wait()` future is the source of truth.
        Ok(None)
    }
}

impl Kill for Child {
    fn kill(&mut self) -> io::Result<()> {
        if let Some(child) = self.inner.as_mut() {
            child.kill()
        } else {
            // Child already moved into the blocking wait task (in flight or done).
            // Best-effort: nothing to kill from here. Matches the unix arm's posture
            // once the reaper owns the child.
            Ok(())
        }
    }
}

impl Future for Child {
    type Output = io::Result<ExitStatus>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = Pin::into_inner(self);

        if let Some(status) = this.status {
            return Poll::Ready(Ok(status));
        }

        // Lazily move the std child into a blocking task that performs the (blocking)
        // `proc_join`. This is the wasi analogue of the unix SIGCHLD reaper.
        if this.wait.is_none() {
            let mut child = this
                .inner
                .take()
                .expect("process::wasix::Child polled after completion");
            this.wait = Some(crate::task::spawn_blocking(move || child.wait()));
        }

        let handle = this.wait.as_mut().expect("wait task present");
        match ready!(Pin::new(handle).poll(cx)) {
            Ok(Ok(status)) => {
                this.status = Some(status);
                Poll::Ready(Ok(status))
            }
            Ok(Err(e)) => Poll::Ready(Err(e)),
            Err(join_err) => Poll::Ready(Err(io::Error::new(io::ErrorKind::Other, join_err))),
        }
    }
}

/// A child stdio pipe. Reuses `std::fs::File` for close-on-drop, the same trick the
/// unix arm and mio use.
#[derive(Debug)]
pub(crate) struct Pipe {
    fd: File,
}

impl<T: IntoRawFd> From<T> for Pipe {
    fn from(fd: T) -> Self {
        let fd = unsafe { File::from_raw_fd(fd.into_raw_fd()) };
        Self { fd }
    }
}

impl io::Read for &Pipe {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        (&self.fd).read(bytes)
    }
}

impl io::Write for &Pipe {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        (&self.fd).write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&self.fd).flush()
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        (&self.fd).write_vectored(bufs)
    }
}

impl AsRawFd for Pipe {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

fn convert_to_blocking_file(io: ChildStdio) -> io::Result<File> {
    let mut fd = io.inner.into_inner()?.fd;
    // Ensure the inherited fd is *blocking*, the default virtually all programs expect.
    set_nonblocking(&mut fd, false)?;
    Ok(fd)
}

pub(crate) fn convert_to_stdio(io: ChildStdio) -> io::Result<Stdio> {
    convert_to_blocking_file(io).map(Stdio::from)
}

impl Source for Pipe {
    fn register(
        &mut self,
        registry: &mio::Registry,
        token: mio::Token,
        interest: mio::Interest,
    ) -> io::Result<()> {
        SourceFd(&self.as_raw_fd()).register(registry, token, interest)
    }

    fn reregister(
        &mut self,
        registry: &mio::Registry,
        token: mio::Token,
        interest: mio::Interest,
    ) -> io::Result<()> {
        SourceFd(&self.as_raw_fd()).reregister(registry, token, interest)
    }

    fn deregister(&mut self, registry: &mio::Registry) -> io::Result<()> {
        SourceFd(&self.as_raw_fd()).deregister(registry)
    }
}

pub(crate) struct ChildStdio {
    inner: PollEvented<Pipe>,
}

impl fmt::Debug for ChildStdio {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(fmt)
    }
}

impl AsRawFd for ChildStdio {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }
}

impl AsyncWrite for ChildStdio {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.inner.poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<Result<usize, io::Error>> {
        self.inner.poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        true
    }
}

impl AsyncRead for ChildStdio {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // Safety: pipes support reading into uninitialized memory.
        unsafe { self.inner.poll_read(cx, buf) }
    }
}

/// Set/clear `O_NONBLOCK` on a pipe fd via the wasi fdstat flags. Mirrors the unix
/// arm's `fcntl(F_SETFL)` using the firebox-faithful `fd_fdstat_set_flags`.
fn set_nonblocking<T: AsRawFd>(fd: &mut T, nonblocking: bool) -> io::Result<()> {
    let raw = fd.as_raw_fd() as wasi::Fd;
    // SAFETY: `raw` is a live fd owned by `fd`.
    let fdstat = unsafe { wasi::fd_fdstat_get(raw) }
        .map_err(|e| io::Error::from_raw_os_error(e.raw() as i32))?;
    let mut flags = fdstat.fs_flags;
    if nonblocking {
        flags |= wasi::FDFLAGS_NONBLOCK;
    } else {
        flags &= !wasi::FDFLAGS_NONBLOCK;
    }
    unsafe { wasi::fd_fdstat_set_flags(raw, flags) }
        .map_err(|e| io::Error::from_raw_os_error(e.raw() as i32))?;
    Ok(())
}

pub(super) fn stdio<T>(io: T) -> io::Result<ChildStdio>
where
    T: IntoRawFd,
{
    // `crate::io::Interest` is re-exported only under `cfg_net_or_uring!`; the `interest`
    // module itself is available whenever the io driver is (which the wasi process arm
    // enables), so reach it by module path.
    use crate::io::interest::Interest;

    // Set the fd to nonblocking before handing it to the event loop.
    let mut pipe = Pipe::from(io);
    set_nonblocking(&mut pipe, true)?;

    // FIREBOX (ESV): register ONLY the interest the pipe end actually supports.
    //
    // The unix arm registers `READABLE | WRITABLE` on every child pipe end and relies
    // on epoll silently ignoring the unsupported direction. Firebox's `poll_oneoff` is
    // FAITHFUL: subscribing FD_WRITE on a read-only pipe end (a child's stdout/stderr,
    // which the parent only reads) — or FD_READ on a write-only end (the child's stdin,
    // which the parent only writes) — fails the rights check with `EACCES`, which the
    // tokio io driver treats as fatal. So derive the direction from the fd's actual
    // rights (`fd_fdstat_get().fs_rights_base`) and register the matching interest only.
    // This is the correct, faithful registration on a real OS pipe; the unix both-ways
    // registration is an epoll-specific tolerance, not a portable contract.
    let raw = pipe.as_raw_fd() as wasi::Fd;
    let stat = unsafe { wasi::fd_fdstat_get(raw) }
        .map_err(|e| io::Error::from_raw_os_error(e.raw() as i32))?;
    let can_read = stat.fs_rights_base & wasi::RIGHTS_FD_READ != 0;
    let can_write = stat.fs_rights_base & wasi::RIGHTS_FD_WRITE != 0;

    let interest = match (can_read, can_write) {
        (true, true) => Interest::READABLE | Interest::WRITABLE,
        (true, false) => Interest::READABLE,
        (false, true) => Interest::WRITABLE,
        // No R/W rights at all is unexpected for a child pipe; fall back to readable so
        // registration still succeeds rather than constructing an empty interest.
        (false, false) => Interest::READABLE,
    };

    PollEvented::new_with_interest(pipe, interest).map(|inner| ChildStdio { inner })
}
