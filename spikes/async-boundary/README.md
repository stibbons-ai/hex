# Spike #80: isolate async I/O from synchronous Rust

Throwaway experiment for [#80](https://github.com/stibbons-ai/hex/issues/80) under
[#76](https://github.com/stibbons-ai/hex/issues/76). Not part of hex-sync or a V1 workspace;
it selects no workflow engine, DI or model client.

Question: with synchronous business logic, what is the smallest boundary that keeps a stalled
provider from stopping unrelated work, with bounded deadlines, cancellation and shutdown?

## Run

```sh
cd spikes/async-boundary
cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings
cargo test --locked -- --nocapture --test-threads=1
```

`--nocapture` prints one timing line per probe step; `--test-threads=1` only keeps them
readable. The tests also pass in parallel. A clean input is a fresh clone; nothing outside a
temporary loopback port and `target/` is used.

## What is compared

Both alternatives implement the same synchronous [`Boundary`](src/lib.rs): `submit(request,
deadline)` returns a `Call` or refuses with `Busy`; the caller blocks in `Call::wait`, can
cancel from another handle, and `shutdown` consumes the boundary.

| | A: [`SyncWorkers`](src/sync_workers.rs) | B: [`IsolatedRuntime`](src/isolated_runtime.rs) |
| --- | --- | --- |
| Threads | exactly `capacity` OS threads, started once | one OS thread running a current-thread Tokio runtime |
| Admission | registry of admitted calls, `len < capacity` else `Busy`; never queues more than idle workers can take | `Semaphore::try_acquire_owned` else `Busy` |
| Deadline | socket connect/read/write timeouts, recomputed before every blocking step | `tokio::time::timeout_at` around the exchange |
| Cancel | `shutdown(2)` on a clone of the call's socket wakes the blocked `read` | `Notify` races the exchange in `select!`; the losing future and its socket are dropped |
| Shutdown | stop every admitted call as above, close the job queue, join every worker | drop the runtime on its own thread (every task dropped at its `.await`), join that thread |
| Dependencies | std only | `tokio` 1.54.2 (`rt`, `net`, `time`, `sync`, `io-util`, `macros`) |

The slot is released before `wait` returns, so "the next call is admitted" is a deterministic
check, not a race.

## Probes

[`tests/boundary.rs`](tests/boundary.rs) runs each probe against both alternatives. The peer is a
real loopback TCP server: it answers `ok <id>` with `done <id>`, and on `stall <id>` reports
`Stalled`, withholds its response and reports `Closed` only when the client side actually
closes the connection. Tests synchronize on those peer events, never on sleeps.

1. **Progress, backpressure, shutdown** (capacity 2): `stall a` is held; `ok b` completes
   while the peer still holds `a` open (no `Closed(a)` yet). `stall c` fills capacity; the next
   submit is refused immediately with `Busy`. `shutdown` returns only after every worker
   thread (A) or the runtime thread (B) has been joined; both calls then report `Shutdown`, and
   the peer observes both connections closed.
2. **Deadline** (capacity 1): `stall t` with a 300 ms budget ends with `Timeout`, never before
   300 ms; the peer observes the close and the single slot serves `ok u`.
3. **Cancellation** (capacity 1): `stall x` with a 60 s budget; while held the slot is full
   (`Busy`); `cancel` ends it with `Cancelled`, the peer observes the close, and `ok y` succeeds
   on the freed slot.
4. **Immediate stop** (capacity 1): `stall z` cancelled right after `submit`, without waiting
   for `Stalled`, ends with `Cancelled` and `ok v` succeeds on the freed slot; `stall w` shut
   down right after `submit` ends with `Shutdown`. Where the stop lands (queued, before connect,
   while held) is up to the scheduler, so this probe only proves the outcome and the release.

Two unit tests pin the stop-before-start branches deterministically:
`sync_workers::tests::stopped_before_attach_closes_without_sending` runs A's exchange with a
slot already stopped (`Cancelled`, then `Shutdown`) and checks the peer got a connection that
closed without a byte; `isolated_runtime::tests::cancel_before_the_task_runs_counts` holds B's
runtime thread in a blocking receive, cancels a call whose task cannot have run yet, and
expects `Cancelled`.

Every probe runs under a 10 s watchdog covering setup, every wait and shutdown, independent of
the 60 s call deadline; a probe panic is re-raised, and on timeout the test fails while the
stuck probe thread is left to the exiting test process. Within that, every timed step asserts
it finished within 5 s, peer events are awaited for at most 5 s, and the unit tests use a 5 s
call deadline, so a regression fails within 10 s instead of hanging or waiting out 60 s.
Checked on a disposable copy with temporary mutations (times as reported by the test harness):

| Mutation | Failing test | Failure |
| --- | --- | --- |
| A: no socket read timeout | `sync_workers::deadline_releases_the_slot` | watchdog, 10.01 s |
| A: `shutdown` skips `slot.stop` | `sync_workers::progress_backpressure_and_shutdown`, `sync_workers::immediate_stop_releases_the_slot` | watchdog, 10.00 s |
| A: `attach` ignores a prior stop | `stopped_before_attach_closes_without_sending` | `Timeout` instead of `Cancelled`, 5.00 s |
| B: `notify_waiters` instead of `notify_one` | `cancel_before_the_task_runs_counts` | `Timeout` instead of `Cancelled`, 5.00 s |

## Evidence

Observed on 2026-12-17, debug build, `cargo test --locked -- --nocapture --test-threads=1`.

macOS 27.2.1 (Darwin 27.2.0, arm64, Apple M4 Max, 16 cores), rustc 1.100.1:

```text
test result: ok. 2 passed; 0 failed (unit tests)
isolated_runtime  cancel       stall x, 60 s budget                   52.792µs
isolated_runtime  deadline     stall t, 300 ms budget                301.885ms
isolated_runtime  cancel-now   stall z, cancel right after submit    199.333µs
isolated_runtime  shutdown-now stall w, shutdown right after submit   45.792µs
isolated_runtime  progress     ok b while a stalled                  441.125µs
isolated_runtime  backpressure submit at capacity 2/2 refused        417.000ns
isolated_runtime  shutdown     2 stalled calls, workers joined       152.792µs
sync_workers      cancel       stall x, 60 s budget                   77.125µs
sync_workers      deadline     stall t, 300 ms budget                301.087ms
sync_workers      cancel-now   stall z, cancel right after submit    241.709µs
sync_workers      shutdown-now stall w, shutdown right after submit  140.250µs
sync_workers      progress     ok b while a stalled                  233.458µs
sync_workers      backpressure submit at capacity 2/2 refused          1.000µs
sync_workers      shutdown     2 stalled calls, workers joined        89.042µs
test result: ok. 8 passed; 0 failed
```

20 consecutive parallel runs (`cargo test --locked -q`): 20 × (`2 passed`, `8 passed`).

Linux 7.2.12 (OrbStack, `rust:1.100.1-bookworm` image, x86_64 emulated), rustc 1.100.1, from
a copy of the sources with `target/` removed: 5 parallel runs, each `2 passed` and `8 passed`;
with `--test-threads=1` cancel 0.7 ms (A) / 3.1 ms (B), deadline 304 ms / 306 ms, cancel-now
0.2 ms / 0.3 ms, shutdown-now 0.2 ms / 1.4 ms, progress 0.5 ms / 1.2 ms, shutdown 0.5 ms /
0.4 ms. This confirms `shutdown(2)` wakes a
blocked `recv` on Linux as on macOS.

The first run of A failed the progress probe: `while let Ok(job) = queue.lock().unwrap().recv()`
keeps the queue lock for the whole loop body, so the second worker never received `ok b`, which
timed out. The probe is what caught it; the fix receives in a separate statement.

## Which dependencies require a runtime

Candidates are crates V1 might pick; none is a hex dependency today. The existing hex
dependencies (hex-sync: clap, humantime, libc, serde, sha2, toml; filetime and tempfile for
tests) are all synchronous. Versions are the latest stable releases on crates.io on
2026-12-17; dependency facts come from the published crates.io dependency metadata and, where
named, the crate source.

| V1 need | Crate (version) | Runtime | Evidence |
| --- | --- | --- | --- |
| SQLite state | rusqlite 0.44.0 | none | no async dependencies; `Connection::get_interrupt_handle` / `InterruptHandle::interrupt` cancel a running statement (`src/lib.rs`) |
| IMAP | imap 2.4.1 | none | blocking `Session<T: Read + Write>`; `Client::new(stream)` takes a caller-owned stream (`src/client.rs`) |
| IMAP | async-imap 0.12.0 | async-std (default) or Tokio (`runtime-tokio`) | both runtimes are optional dependencies; one is required |
| SMTP | lettre 0.11.26 | none for `SmtpTransport` | `impl Transport for SmtpTransport` is blocking with `SmtpTransportBuilder::timeout` (`src/transport/smtp/transport.rs`); Tokio is optional (`tokio1`) |
| Slack Socket Mode | tungstenite 0.30.0 | none | blocking `WebSocket<Stream: Read + Write>`; `client(request, stream)` takes a caller-owned stream |
| Slack Socket Mode | slack-morphism 2.35.0 | Tokio | the Socket Mode client lives in `src/hyper_tokio/socket_mode`, gated by feature `hyper-base`, which enables Tokio (`rt-multi-thread`, `signal`) and tokio-tungstenite |
| HTTP | ureq 3.6.0 | none | blocking; `timeout_global` bounds a whole request; owns its sockets |
| HTTP | reqwest 0.13.5 | Tokio | Tokio is a non-optional dependency. `reqwest::blocking` spawns its own thread running a current-thread Tokio runtime (`src/blocking/client.rs`, `thread::Builder` and `block_on`) |
| Model client | rig-core 0.47.2 | Tokio via its transport | async API (`futures`); its HTTP transport `rig-reqwest` 0.47.2 depends on reqwest and `rig-http` with the `tokio` feature |
| Workflow engine | restate-sdk 0.14.0 | Tokio | non-optional `tokio` (`sync`, `time`); default `http_server` adds hyper and Tokio `net`, `signal`, `macros` |
| Workflow engine | durare 0.5.0 | Tokio | non-optional `tokio` (`full`) and `sqlx` with `runtime-tokio` |

So a runtime is forced only by the async-only candidates: the model client (Rig) and either
workflow engine candidate. Mail, SMTP, SQLite, Socket Mode and plain HTTP all have synchronous
options. Engine choice stays with its own spike; if it picks Restate or Durare, that engine's
runtime is its adapter's concern, not Application's.

## Recommendation: smallest viable boundary

1. Keep Application and Domain synchronous. Ports are synchronous traits returning typed
   outcomes; no `async fn`, `Future` or runtime type crosses a port.
2. Inside each I/O adapter, use a fixed, bounded pool of synchronous workers (alternative A)
   with try-admission: a full adapter refuses (`Busy`, a retryable port error) instead of
   queueing or spawning. One slow provider then only uses up its own adapter's capacity. Give
   every external operation a deadline the adapter enforces through the library's own timeout
   or a socket it owns.
3. Only where the chosen library is async-only (a Rig model client, a Tokio-based engine SDK),
   put one isolated runtime inside that adapter (alternative B): a current-thread runtime on a
   dedicated thread, semaphore admission, a synchronous `submit`/`wait` facade, no
   `spawn_blocking`. `reqwest::blocking` is not a shortcut: it hides one more runtime thread per
   client behind a sync call that the caller can bound only through reqwest's own timeouts.

Both alternatives met every probe. A needs no dependency; B costs `tokio` plus 13 more locked
packages (10 built on macOS/Linux; the rest are Windows/WASI-only). B is justified only where a
dependency forces a runtime, not as a general concurrency model.

## Limitations

- **Cancelling blocking I/O works only on a socket the boundary owns.** A cancels by
  `shutdown(2)` on its own socket clone. A library that owns its connection (lettre
  `SmtpTransport`, ureq) cannot be cancelled that way; abandoning the wait leaves the worker
  occupied until the library's own timeout, so the slot stays used (bounded, not freed). imap
  and tungstenite accept a caller-owned stream, so A's technique applies there. Connect is not
  interruptible in A; only its deadline bounds it. A call stopped before a worker picks it up
  still connects once, then closes without sending (unit-tested).
- **Abandoning a wait does not cancel a syscall already in the kernel** and never undoes a
  remote effect: bytes already written may have reached the peer, and an SMTP server may have
  accepted a message whose reply was lost. That is an uncertain outcome, per #76, not a
  cancellation.
- **B cancels at `.await` points only.** Blocking code inside a task (or `spawn_blocking`,
  `tokio::fs`, DNS through `ToSocketAddrs`) is not interrupted, and dropping a runtime waits for
  its blocking-pool work. The spike uses none of these and connects to a resolved `SocketAddr`.
- A stop that races a finished exchange reports the stop (`Cancelled`/`Shutdown`), not the
  response.
- Bounds hold for the demonstrated loopback operations; they do not cover OS scheduling,
  DNS, TLS handshakes or arbitrary blocking calls. Peer fixture threads in the tests are
  unbounded by design (test only), and a probe the watchdog gives up on keeps its thread until
  the test process exits.
- Not covered: TLS, reconnects, retries, process termination and restart (later spikes and
  #76's recovery tests), and contention between several adapters' pools.

No ADR is contradicted. ADRs 0002 and 0004 describe the retired TypeScript runtime and do not
bind this choice.
