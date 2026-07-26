# Firebox patches — tokio

**Upstream base:** tokio `1.52.3` (crates.io tarball, commit `d6dbf797`).
**Branch:** `firebox-patches` — the rolling head (firebox `docs/reference/forks.md` §2/§3.5).
**Remote:** `jmfirth/firebox-tokio`.
**Consumed by:** the codex `[patch.crates-io]` graph (`../firebox-forks/codex`, `codex-rs/Cargo.toml`).

Every patch is `#[cfg]`-scoped to wasi. Non-wasi targets compile byte-identically to upstream 1.52.3.

## The arms

| Arm | Files | What |
|---|---|---|
| **CN8** — wasi net cfg-flip | `src/macros/cfg.rs`, `src/net/mod.rs`, `src/io/poll_evented.rs`, `src/runtime/builder.rs`, `Cargo.toml`, `src/lib.rs` | Flips `cfg_not_wasip1!` so `TcpStream::connect` / `TcpSocket` / `bind` compile on `(wasi, p1)` now that the mio fork backs them, plus the `socket2` dep on the triple. |
| **ESV** — `tokio::process` wasi arm | `src/process/wasix.rs`, `src/process/mod.rs` | A wasi process backend registering child pipe fds through the mio fork's wasip1 `SourceFd`. |
| **#XWJ** — `unpark()` wakes the wasi IO driver | `src/runtime/io/driver.rs` | Upstream's `Handle::unpark()` body is **empty** on `target_os = "wasi"` (there was no `mio::Waker` on wasi to call). Every other platform wakes the mio IO `Waker` so a worker blocked in `poll()` returns; on wasi the wake is omitted. Consequence: any task woken from a **foreign** OS thread — a `spawn_blocking` worker, a sqlx connection thread, a cross-worker mpsc send — cannot reach the worker parked inside `poll_oneoff`, and the awaiting future parks forever. IO-*readiness* wakes were unaffected, which is why reqwest HTTPS appeared to work while codex-exec's boot wedged deterministically at its first `spawn_blocking` (`resolve_installation_id`). Now `waker: Option<mio::Waker>` on wasi, and `unpark()` wakes it. |
| **#C2G arm 1** — remote-schedule poke | `src/runtime/scheduler/multi_thread/worker.rs` (`Handle::notify_parked_remote`) | The "at most one searcher" optimization returns `None` from `worker_to_notify()` when a worker is already searching — Linux-safe, because a searching worker that then parks is roused by any later readiness on the always-pollable IO driver. On a wasip1 `poll_oneoff` reactor there is a window: the last searcher finds inject empty, leaves searching, and parks with the task's own (possibly infinite) timeout *before* a foreign blocking-pool thread (e.g. the `spawn_blocking` `getaddrinfo` behind `TcpStream::connect`) injects the woken task. The injector sees a searcher → no unpark → permanent park. Fix: on wasi, when nobody was selected, still poke the IO driver — one coalesced byte to the Waker pipe. |
| **#C2G arm 2** — bounded IO-driver park | `src/runtime/io/driver.rs` (`Driver::park` **and** `Driver::park_timeout`) | Liveness safety net: cap the wasi park at 1s. Arm 1 provably does not cover this — run3 exposed a lost **timer** registration (a `tokio::time::timeout(11.6s)` that never reached the wheel, leaving the driver parked for a far-future next timer, ~463s), which is not a scheduler wake at all. |

### Why arm 2 must cap BOTH entry points

With the time driver active, tokio parks via `park_timeout(next)`, **not** `park(None)`. run4 capped
only `park()` and showed `poll_oneoff timeout=None count = 0` (the cap worked) yet a terminal
`timeout=Some(463.5s)` slipping through `park_timeout`. `duration.min(1s)` only ever *shortens* a
park, so timers still fire on time; it just adds a 1s floor on re-checks, which tokio's park loop
already tolerates (it re-checks state and re-parks).

## Validation (banked)

`../firebox-backup/codex-c2g-dispatchfix-2026-06-16/runs/run5-DECISIVE-PROOF.txt` — codex-exec under
`firebox run --net`: 4 completed websocket connects to `api.openai.com:443`, 4× HTTP 401 printed,
retry loop advanced `Reconnecting… 2/5` → `3/5`, **0 `never-woken`**; `poll_oneoff timeout=None`
count **0** and `timeout=Some(1s)` count **4534** (the cap self-healing continuously), against a
pre-fix terminal 463s park.

⚠️ That proof binary carried diagnostic `eprintln!` breadcrumbs. This branch is **breadcrumb-free**
(verified: the diff against the CN8 base contains zero `eprintln!`) but has **not** been rebuilt and
re-validated. Removing observation-only `eprintln!`s cannot change scheduling, so the re-confirm is
mechanical — it is nonetheless owed, and is filed as a firebox follow-up to task #6EJ.

## Retirement criterion

All arms retire when **upstream `tokio-rs/mio` ships a real wasip1 cross-thread `Waker`** (so
upstream tokio's `unpark()` stops being a wasi no-op and these missed-wakeup windows close) **and**
firebox's vendored tokio tracks it. Checkable: `mio::Waker` exists on `(wasi, p1)` upstream **and**
`src/runtime/io/driver.rs` no longer gates its `waker` field behind `#[cfg(not(target_os = "wasi"))]`.
