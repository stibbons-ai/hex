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
deadline)` returns a `Call` or refuses, before admission and without connecting, with
`Refused::Busy` at capacity or `Refused::Deadline` for a zero deadline or one past what
`Instant` can represent; the caller blocks in `Call::wait`, can
cancel from another handle, and `shutdown` consumes the boundary.

| | A: [`SyncWorkers`](src/sync_workers.rs) | B: [`IsolatedRuntime`](src/isolated_runtime.rs) |
| --- | --- | --- |
| Threads | exactly `capacity` OS threads, started once | one OS thread running a current-thread Tokio runtime |
| Admission | registry of admitted calls, `len < capacity` else `Refused::Busy`; never queues more than idle workers can take | `Semaphore::try_acquire_owned` else `Refused::Busy` |
| Deadline | socket connect/read/write timeouts, recomputed before every blocking step; expired means `Timeout` before connecting or sending | `tokio::time::timeout_at` around the exchange (1 ms timer resolution), plus an expiry check before connecting and before sending |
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
   submit is refused immediately with `Refused::Busy`. `shutdown` ends both held calls: they
   report `Shutdown` and the peer observes both connections closed. That the threads were
   joined is pinned by unit tests below.
2. **Deadline** (capacity 1): `stall t` with a 300 ms budget ends with `Timeout`, never before
   300 ms; the peer observes the close while the caller still holds a `Canceller` (so the close
   comes from the boundary, not from dropping the call's last handle), and the single slot
   serves `ok u`.
3. **Cancellation** (capacity 1): `stall x` with a 60 s budget; while held the slot is full
   (`Refused::Busy`); `cancel` ends it with `Cancelled`, the peer observes the close, and `ok y` succeeds
   on the freed slot.
4. **Immediate stop** (capacity 1): `stall z` cancelled right after `submit`, without waiting
   for `Stalled`, ends with `Cancelled` and `ok v` succeeds on the freed slot; `stall w` shut
   down right after `submit` ends with `Shutdown`. Where the stop lands (queued, before connect,
   while held) is up to the scheduler, so this probe only proves the outcome and the release.
5. **Invalid and expired deadline** (capacity 1, a listener that accepts into its backlog and
   never answers): `Duration::ZERO` and `Duration::MAX` are both refused with
   `Refused::Deadline`; a 1 ns budget is admitted and ends with `Timeout`; the single slot then
   admits `stall f`, whose connection is the first and only one the listener has, so the
   expired call never connected. Before the refusal, A panicked on `MAX` after taking the slot
   (capacity lost for good). Before B's own expiry check, a deadline that expired before its
   task ran (not only `ZERO`) still connected, sent the request and could return `Ok` after the
   deadline, because `timeout_at` polls the exchange before its timer.

Two unit tests pin `shutdown` joins without sleeps, each with calls held by a silent listener:
`sync_workers::tests::shutdown_joins_every_worker` checks that the workers' clones of the
admission registry, captured by each worker thread's closure, are gone once `shutdown`
returns (a `Weak` no longer upgrades); `isolated_runtime::tests::shutdown_joins_the_runtime_thread`
plants a thread-local exit witness on the runtime thread and checks it has already reported.
Both read the state without blocking, so a worker or runtime thread still finishing after
`shutdown` returns fails them.

Two unit tests pin the stop-before-start branches deterministically:
`sync_workers::tests::stopped_before_attach_closes_without_sending` runs A's exchange with a
slot already stopped (`Cancelled`, then `Shutdown`) and checks the peer got a connection that
closed without a byte; `isolated_runtime::tests::cancel_before_the_task_runs_counts` holds B's
runtime thread in a blocking receive, cancels a call whose task cannot have run yet, and
expects `Cancelled`.

Every probe and every unit test runs under the same 10 s watchdog
([`src/watchdog.rs`](src/watchdog.rs), included by the integration tests via `#[path]`),
covering setup, every wait and shutdown, independent of the 60 s call deadline; a panic is
re-raised, and on timeout the test fails while the stuck thread is left to the exiting test
process. Within that, every timed step asserts it finished within 5 s and peer events are
awaited for at most 5 s, so a regression fails within 10 s instead of hanging or waiting out
60 s. Checked on a disposable copy with temporary mutations (times as reported by the test
harness):

| Mutation | Failing test | Failure |
| --- | --- | --- |
| A: no socket read timeout | `sync_workers::deadline_releases_the_slot` | watchdog, 10.01 s |
| A: `shutdown` skips `slot.stop` | `sync_workers::progress_backpressure_and_shutdown`, `sync_workers::immediate_stop_releases_the_slot` | watchdog, 10.00 s |
| A: `attach` ignores a prior stop | `stopped_before_attach_closes_without_sending` | `Timeout` instead of `Cancelled`, 5.00 s |
| B: `notify_waiters` instead of `notify_one` | `cancel_before_the_task_runs_counts` | `Timeout` instead of `Cancelled`, 5.00 s |
| A: `shutdown` drops each worker handle instead of joining | `shutdown_joins_every_worker` | "a worker still runs after shutdown", 5 of 5 runs |
| B: `shutdown` drops the runtime thread handle instead of joining | `shutdown_joins_the_runtime_thread` | "runtime thread still runs", 5 of 5 runs |
| both: zero deadline accepted | `sync_workers::invalid_deadline_is_refused`, `isolated_runtime::invalid_deadline_is_refused` | `None` instead of `Some(Deadline)` for `ZERO`, 5 of 5 runs |
| both: deadline as `Instant::now() + budget` | same two probes | "overflow when adding duration to instant", 5 of 5 runs |
| A: `remaining()` returns `Ok(left)` for an expired deadline | `sync_workers::invalid_deadline_is_refused` | 1 ns call not `Timeout` |
| B: no expiry checks in `exchange` | `isolated_runtime::invalid_deadline_is_refused` | listener's first connection carries `stall e`, not `stall f` |
| B: no expiry check before connect (pre-send check kept) | same | same |
| A: `while let Ok(job) = queue.lock().unwrap().recv()` (the historical bug below) | `shutdown_joins_every_worker` | watchdog, 10.01 s |
| B: `std::mem::forget(runtime)` after `block_on` | `shutdown_joins_the_runtime_thread` | watchdog, 10.01 s |
| A: `finish` keeps `state.socket` | `sync_workers::deadline_releases_the_slot` | "peer event" (no close while a `Canceller` is held), 5.31 s |

Not pinned: the expiry check right before sending, in either alternative. A deadline that
expires exactly during connect cannot be produced without a timing race, so only the
pre-connect checks are proven; removing B's pre-send check alone leaves every test green.

## Evidence

Observed on 2026-12-17, debug build, `cargo test --locked -- --nocapture --test-threads=1`.

macOS 27.2.1 (Darwin 27.2.0, arm64, Apple M4 Max, 16 cores), rustc 1.100.1:

```text
test result: ok. 4 passed; 0 failed (unit tests)
isolated_runtime  cancel       stall x, 60 s budget                   29.250µs
isolated_runtime  deadline     stall t, 300 ms budget                301.487ms
isolated_runtime  cancel-now   stall z, cancel right after submit     38.542µs
isolated_runtime  shutdown-now stall w, shutdown right after submit   33.125µs
isolated_runtime  bad-deadline Duration::ZERO refused                125.000ns
isolated_runtime  bad-deadline Duration::MAX refused                  84.000ns
isolated_runtime  bad-deadline 1 ns expired before connect            20.208µs
isolated_runtime  progress     ok b while a stalled                  151.917µs
isolated_runtime  backpressure submit at capacity 2/2 refused        291.000ns
isolated_runtime  shutdown     2 stalled calls, workers joined        80.125µs
sync_workers      cancel       stall x, 60 s budget                   15.958µs
sync_workers      deadline     stall t, 300 ms budget                302.056ms
sync_workers      cancel-now   stall z, cancel right after submit    133.625µs
sync_workers      shutdown-now stall w, shutdown right after submit   93.375µs
sync_workers      bad-deadline Duration::ZERO refused                250.000ns
sync_workers      bad-deadline Duration::MAX refused                  84.000ns
sync_workers      bad-deadline 1 ns expired before connect            16.791µs
sync_workers      progress     ok b while a stalled                  109.750µs
sync_workers      backpressure submit at capacity 2/2 refused        625.000ns
sync_workers      shutdown     2 stalled calls, workers joined        33.917µs
test result: ok. 10 passed; 0 failed
```

20 consecutive parallel runs (`cargo test --locked -q`): 20 × (`4 passed`, `10 passed`).

Linux 7.2.12 (OrbStack, `rust:1.100.1-bookworm` image, x86_64 emulated), rustc 1.100.1, from
a copy of the sources with `target/` removed, before the 1 ns probe, the held canceller and the
unit-test watchdog were added: 5 parallel runs, each `4 passed` and `10 passed`;
with `--test-threads=1` cancel 0.7 ms (A) / 4.3 ms (B), deadline 307 ms / 304 ms, cancel-now
0.2 ms / 0.4 ms, shutdown-now 0.2 ms / 0.8 ms, bad deadline ≤ 11 µs / ≤ 13 µs, progress
0.2 ms / 1.0 ms, shutdown 0.4 ms / 0.4 ms. This confirms `shutdown(2)` wakes a blocked `recv`
on Linux as on macOS, and the join tests' thread-exit witnesses hold there too.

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
| Model client | rig-core 0.47.2 | an executor; Tokio only with the optional `reqwest` feature | async API (`futures`); Tokio is only a dev-dependency. The transport is pluggable (`rig_http::http_client::HttpClientExt`); the bundled one, `rig-reqwest` 0.47.2, is behind feature `reqwest` (not default: `default = ["derive", "rustls"]`, and `rustls = ["rig-reqwest?/rustls", …]` is weak) and depends on reqwest and on `rig-http` with its `tokio` feature |
| Workflow engine | restate-sdk 0.14.0 | Tokio | non-optional `tokio` (`sync`, `time`); default `http_server` adds hyper and Tokio `net`, `signal`, `macros` |
| Workflow engine | durare 0.5.0 | Tokio | non-optional `tokio` (`full`) and `sqlx` with `runtime-tokio` |

So a runtime is forced only by the async-only candidates: the model client (Rig: an executor,
Tokio with its bundled reqwest transport) and either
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
   dedicated thread, semaphore admission, a synchronous `submit`/`wait` facade. B's bounds and
   joined shutdown hold only while nothing in the runtime blocks: the spike's own code uses no
   `spawn_blocking`, but a library may. Rig over reqwest does (see Limitations), so give it a
   client with a non-blocking resolver (reqwest feature `hickory-dns`, or
   `ClientBuilder::dns_resolver`) wrapped with `ReqwestClient::from(client)`, and make every Rig
   call from a task on B's runtime so `rig-http` does not start its fallback runtime.
   `reqwest::blocking` is not a shortcut: it hides one more runtime thread per client behind a
   sync call that the caller can bound only through reqwest's own timeouts.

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
- **Rig over reqwest blocks in DNS and may start a hidden runtime.** Verified in the published
  sources, not run: `rig-reqwest` 0.47.2 builds its shared client with
  `reqwest::Client::builder()` and no resolver (`src/lib.rs`, `shared_builder`), and depends on
  reqwest without `hickory-dns`; reqwest 0.13.5 then uses `GaiResolver`
  (`src/async_impl/client.rs`, `false => Arc::new(GaiResolver::new())`), whose lookup is
  `tokio::task::spawn_blocking` around `getaddrinfo` (hyper-util 0.1.22,
  `src/client/legacy/connect/dns.rs`). Dropping a timed-out or cancelled call aborts only the
  join handle (`impl Drop for GaiFuture`); Tokio documents that a started `spawn_blocking` task
  is not stopped by abort (tokio 1.54.2 `src/task/blocking.rs`). So B's permit is freed while
  `getaddrinfo` still runs: blocking threads can outnumber admitted calls, up to Tokio's
  default `max_blocking_threads` of 512 (`src/runtime/builder.rs`), and dropping the runtime
  waits for each of them without limit (`BlockingPool::drop` calls `shutdown(None)`,
  `src/runtime/blocking/pool.rs`). `Builder::max_blocking_threads` caps the threads but not
  the queued lookups behind them, and `Runtime::shutdown_timeout` only stops waiting: the
  threads stay detached. Neither makes it equivalent to a non-blocking resolver. Separately,
  `rig-http` 0.47.2 polls every request with the current Tokio handle or, outside a runtime, a
  process-wide fallback multi-thread runtime (`worker_threads(1)`, never shut down;
  `src/runtime.rs`), the same hidden runtime as `reqwest::blocking`.
- **B cancels at `.await` points only.** Blocking code inside a task (or `spawn_blocking`,
  `tokio::fs`, DNS through `ToSocketAddrs`) is not interrupted, and dropping a runtime waits for
  its blocking-pool work. The spike uses none of these and connects to a resolved `SocketAddr`.
- A stop that races a finished exchange reports the stop (`Cancelled`/`Shutdown`), not the
  response.
- **Deadlines are checked, not enforced in real time.** Both check expiry before connecting
  and before sending, but a deadline that passes during a step is noticed only by that step's
  timeout (A: socket timeouts; B: Tokio's timer, 1 ms resolution). So a late `Ok` is possible
  in both alternatives for budgets near timer and scheduling granularity, and a request sent
  just before expiry may still reach the peer.
- Bounds hold for the demonstrated loopback operations; they do not cover OS scheduling,
  DNS, TLS handshakes or arbitrary blocking calls. Peer fixture threads in the tests are
  unbounded by design (test only), and a probe the watchdog gives up on keeps its thread until
  the test process exits.
- Not covered: TLS, reconnects, retries, process termination and restart (later spikes and
  #76's recovery tests), and contention between several adapters' pools.

No ADR is contradicted. ADRs 0002 and 0004 describe the retired TypeScript runtime and do not
bind this choice.
