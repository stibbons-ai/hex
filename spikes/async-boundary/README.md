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
| Admission | `Refused::Busy` once the admitted calls (queued or running) reach `capacity` | `Semaphore::try_acquire_owned` else `Refused::Busy` |
| Deadline | remaining budget checked before connect, `write_all` and each read; the write timeout applies to each syscall, so a `write_all` that takes several writes can exceed the remaining budget | `tokio::time::timeout_at` around the exchange (1 ms timer resolution), plus an expiry check before connecting and before sending |
| Cancel | `shutdown(2)` on a clone of the call's socket wakes the blocked `read` | `Notify` races the exchange in `select!`; the losing future and its socket are dropped |
| Shutdown | stop every admitted call as above, close the job queue, join every worker | drop the runtime on its own thread (every task dropped at its `.await`), join that thread |
| Dependencies | std only | `tokio` 1.54.2 (`rt`, `net`, `time`, `sync`, `io-util`, `macros`) |

Both implementations release the slot before sending the outcome. The probes check reuse
after `wait`, not the internal release-before-reply ordering.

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
2. **Deadline** (capacity 1): `stall t` with a 300 ms budget ends with `Timeout` in
   [300 ms, 800 ms), allowing up to 500 ms of scheduling slack. The peer observes the close
   while the caller still holds a `Canceller` (so the close comes from the boundary, not from
   dropping the call's last handle), and the single slot serves `ok u`.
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
6. **Trickle deadline** (capacity 1): the peer answers `trickle k` with one byte per 100 ms and
   no newline (a full line only after 20 bytes, about 2 s). With a 300 ms budget, timed from
   before `submit`, the call ends with `Timeout` in [300 ms, 800 ms); after `wait` the peer
   reports it wrote between 2 and 19 bytes before observing the close, while the caller still
   holds a `Canceller`; the slot then serves `ok l`. A checks the remaining budget and adjusts
   the socket timeout before each read. This probe detects relying on an idle timeout alone;
   it does not distinguish an adjusted socket timeout from a fixed one paired with a pre-read
   deadline check. B uses `timeout_at` around the whole exchange. The peer paces with a 100 ms
   read timeout that also notices the close; the test synchronizes on peer events and `wait`.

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

| Mutation | Example failing tests | Observed failure |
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
| B: no expiry check before connect (pre-send check kept) | `isolated_runtime::invalid_deadline_is_refused` | listener's first connection is empty, not `stall f` |
| A: `while let Ok(job) = queue.lock().unwrap().recv()` (the historical bug below) | `shutdown_joins_every_worker` | watchdog, 10.01 s |
| B: `std::mem::forget(runtime)` after `block_on` | `shutdown_joins_the_runtime_thread` | watchdog, 10.01 s |
| A: `finish` keeps `state.socket` | `sync_workers::deadline_releases_the_slot` | "peer event" (no close while a `Canceller` is held), 5.31 s |
| A: read timeout set once before the read loop, not recomputed per read | `sync_workers::trickle_times_out_at_the_deadline` | `Ok("....................")` instead of `Timeout`, 2.04 s |
| A: socket read timeout `remaining()? + 2 s` | `sync_workers::deadline_releases_the_slot` | "deadline overrun: 2.301746875s" (`tests/boundary.rs:196`), 2.30 s |

Not pinned:

- The expiry check right before sending, in either alternative. A deadline that expires
  exactly during connect cannot be produced without a timing race, so only the pre-connect
  checks are proven; removing B's pre-send check alone leaves every test green.
- A's connect timeout. A loopback connect to a listening port completes at once, so replacing
  `connect_timeout(&peer, remaining()?)` with an expiry check plus `TcpStream::connect(peer)`
  leaves every test green. Nothing here demonstrates a hanging connect or its bound.

## Evidence

Abridged output from the 2026-12-17 debug run of `cargo test --locked -- --nocapture --test-threads=1`.
The shutdown rows time the return of `shutdown` with two stalled calls. Despite the log
label “workers joined”, only the separate unit tests witness thread exit.

macOS 27.2.1 (Darwin 27.2.0, arm64, Apple M4 Max, 16 cores), rustc 1.100.1:

```text
test result: ok. 4 passed; 0 failed (unit tests)
isolated_runtime  cancel       stall x, 60 s budget                   26.916µs
isolated_runtime  deadline     stall t, 300 ms budget                303.197ms
isolated_runtime  cancel-now   stall z, cancel right after submit     63.125µs
isolated_runtime  shutdown-now stall w, shutdown right after submit   24.667µs
isolated_runtime  bad-deadline Duration::ZERO refused                166.000ns
isolated_runtime  bad-deadline Duration::MAX refused                 125.000ns
isolated_runtime  bad-deadline 1 ns expired before connect            13.459µs
isolated_runtime  progress     ok b while a stalled                   92.291µs
isolated_runtime  backpressure submit at capacity 2/2 refused        167.000ns
isolated_runtime  shutdown     2 stalled calls, workers joined        40.750µs
isolated_runtime  trickle      trickle k, 300 ms budget              304.033ms
sync_workers      cancel       stall x, 60 s budget                   28.459µs
sync_workers      deadline     stall t, 300 ms budget                302.078ms
sync_workers      cancel-now   stall z, cancel right after submit    177.959µs
sync_workers      shutdown-now stall w, shutdown right after submit  291.708µs
sync_workers      bad-deadline Duration::ZERO refused                333.000ns
sync_workers      bad-deadline Duration::MAX refused                 542.000ns
sync_workers      bad-deadline 1 ns expired before connect            41.041µs
sync_workers      progress     ok b while a stalled                    2.732ms
sync_workers      backpressure submit at capacity 2/2 refused          1.833µs
sync_workers      shutdown     2 stalled calls, workers joined        71.208µs
sync_workers      trickle      trickle k, 300 ms budget              302.082ms
test result: ok. 12 passed; 0 failed
```

20 consecutive parallel runs (`cargo test --locked -q`): 20 × (`4 passed`, `12 passed`).

Earlier revision on Linux 7.2.12 (OrbStack, `rust:1.100.1-bookworm` image, x86_64 emulated),
rustc 1.100.1: 5 parallel runs from clean build inputs, each `4 passed` and `10 passed`.
These runs predate the 1 ns probe, the trickle probe, the held canceller and the unit-test
watchdog;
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
| HTTP | ureq 3.6.0 | none, but see Limitations | blocking; `timeout_global` budgets a request; default agent manages its sockets; a timeout that applies to DNS makes the default resolver start a thread for the lookup (Limitations) |
| HTTP | reqwest 0.13.5 | Tokio | Tokio is a non-optional dependency. `reqwest::blocking` spawns its own thread running a current-thread Tokio runtime (`src/blocking/client.rs`, `thread::Builder` and `block_on`) |
| Model client | rig-core 0.47.2 | an executor; Tokio with either bundled transport on native targets | pluggable transport; [`reqwest` and `tungstenite` are opt-in](https://docs.rs/crate/rig-core/0.47.2/features). They enable [`rig-reqwest`](https://docs.rs/crate/rig-reqwest/0.47.2/source/Cargo.toml) and [`rig-tungstenite`](https://docs.rs/crate/rig-tungstenite/0.47.2/source/Cargo.toml.orig), respectively; both pull Tokio |
| Workflow engine | restate-sdk 0.14.0 | Tokio | non-optional `tokio` (`sync`, `time`); default `http_server` adds hyper and Tokio `net`, `signal`, `macros` |
| Workflow engine | durare 0.5.0 | Tokio | non-optional `tokio` (`full`) and `sqlx` with `runtime-tokio` |

Rig requires an executor, and both engine candidates require Tokio. Mail, SMTP, SQLite,
Socket Mode and plain HTTP have synchronous options; a synchronous API such as
`reqwest::blocking` can still hide a runtime. [#76](https://github.com/stibbons-ai/hex/issues/76)
assigns engine selection to a separate spike.

## Recommendation: smallest viable boundary

Proposed for V1, not a library selection. [#76](https://github.com/stibbons-ai/hex/issues/76)
says: “Prefer synchronous business logic; isolate async runtimes where justified. Bound
external operations, retries, connection liveness and reconnects.”

1. Keep Application and Domain synchronous. Ports are synchronous traits returning typed
   outcomes; no `async fn`, `Future` or runtime type crosses a port.
2. Inside each I/O adapter, use a fixed, bounded pool of synchronous workers (alternative A)
   with try-admission: a full adapter refuses (`Busy`, a retryable port error) instead of
   queueing or spawning. One slow provider then only uses up its own adapter's capacity. Give
   every external operation a deadline the adapter enforces through the library's own timeout
   or a socket it owns. A library timeout can itself spawn unbounded work: with ureq, use a
   custom `Resolver` (see Limitations).
3. Only where the chosen library is async-only (a Rig model client, a Tokio-based engine SDK),
   put one isolated runtime inside that adapter (alternative B): a current-thread runtime on a
   dedicated thread, semaphore admission, a synchronous `submit`/`wait` facade. B's bounds and
   joined shutdown hold only while nothing in the runtime blocks: the spike's own code uses no
   `spawn_blocking`, but both bundled Rig transports can do so for DNS (see Limitations).
   For reqwest, enable reqwest's `hickory-dns` feature in the adapter's manifest and keep
   `ReqwestClient::default()`. rig-reqwest 0.47.2 depends on `reqwest = "0.13"`, so Cargo
   unifies it with the adapter's `reqwest` 0.13 into one package with the feature on, and
   reqwest 0.13.5's builder defaults to `hickory_dns: cfg!(feature = "hickory-dns")`
   (`src/async_impl/client.rs:371`): Rig's shared client then resolves through hickory without
   `spawn_blocking`, and keeps Rig's cross-origin redirect guard. Do not wrap a custom client
   with `ReqwestClient::from(client)` (including one built for `ClientBuilder::dns_resolver`)
   unless it sets `redirect::Policy::none()`: rig-reqwest follows redirects itself only for its
   shared client (`src/lib.rs:451`, `matches!(self.0, Built::Shared(_))`; doc at `:45-49`), and
   reqwest's own policy strips only `Authorization`, `Cookie`, `cookie2`,
   `Proxy-Authorization` and `WWW-Authenticate` cross-origin (`src/redirect.rs:239-250`), so
   Anthropic's `x-api-key` (rig-core `src/providers/anthropic/wire.rs:464`) would follow a
   redirect to another origin. With `Policy::none()` a custom client returns redirects
   unfollowed. Limits of hickory (source, not run): reqwest's `HickoryDnsResolver` builds its
   resolver inside the first lookup's future from the system configuration (a synchronous
   file read, once), falling back to Google DNS if that fails (`src/dns/hickory.rs`); it is
   not `getaddrinfo`, so system-specific resolution may differ. For WebSocket,
   a proposed alternative is a custom transport that dials a pre-resolved `SocketAddr` and
   preserves the hostname for TLS. Make Rig calls from a task on B's runtime so `rig-http`
   does not start its fallback runtime.
   `reqwest::blocking` is not a shortcut: it hides one more runtime thread per client behind a
   sync call that the caller can bound only through reqwest's own timeouts.

Both alternatives met every probe. A needs no dependency; B costs `tokio` plus 13 more locked
packages (10 built on macOS/Linux; the rest are Windows/WASI-only). B is justified only where a
dependency forces a runtime, not as a general concurrency model.

## Limitations

- **A's per-call cancellation requires a socket the boundary controls.** A calls `shutdown(2)`
  on its own socket clone. With library-owned I/O, abandoning the wait does not stop the
  worker; keeping the slot occupied bounds concurrency, not time. IMAP and tungstenite
  accept a caller-owned stream. ureq defaults to owning its connections but supports
  a custom connector via an unversioned API; its
  [`Agent::shutdown`](https://docs.rs/crate/ureq/3.6.0/source/src/agent.rs) interrupts all
  registered connections across that agent's clones, not one request or a pending DNS lookup
  or connect. These are source findings, not provider probes.
- **A requires explicit `shutdown` to stop and join its workers.** Dropping it closes the
  queue but does not stop or join admitted work. A's connect is bounded by the call's
  remaining budget, not interrupted by stop. A call stopped before socket attachment can
  still connect and close without sending.
- **A's write timeout is per syscall, not per request.** For a request larger than the socket
  buffer, repeated partial writes can compound the overrun; the write duration depends on how
  slowly the peer reads. The one-line probes do not cover that workload.
- **ureq can leave timed-out DNS lookups running.** In ureq 3.6.0, direct resolution uses
  [`Timeout::Resolve`](https://docs.rs/ureq/3.6.0/src/ureq/run.rs.html#387-390), which checks
  `timeout_resolve`, `timeout_global` and `timeout_per_call`
  ([timeout selection](https://docs.rs/ureq/3.6.0/src/ureq/timings.rs.html#68-86)).
  Unrelated timeouts do not trigger this path. When a timeout applies to the lookup, the
  [`DefaultResolver`](https://docs.rs/crate/ureq/3.6.0/source/src/unversioned/resolver.rs)
  calls `resolve_async`: it runs `thread::spawn(move || tx.send(addr.to_socket_addrs()))` and returns
  `Error::Timeout` from `rx.recv_timeout` without joining it (`:147-153`). Under a stalled
  resolver those threads outlive the call and A's slot, growing with request rate × stall
  time, outside the pool's bound. IP literals or pre-resolved addresses in the URL do not skip
  the spawn (the host string still goes to `resolve_async`), but std parses a literal without
  `getaddrinfo`, so that thread ends at once. To avoid the spawn, give the agent a custom
  `Resolver` (unversioned API) that returns pre-resolved addresses.
- **The fixture sends one line, trickles bytes or stalls.** B stops reading at the first newline. A reads
  until its accumulated buffer ends in a newline, so trailing bytes can change the result
  rather than being ignored.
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
  [process-wide fallback runtime](https://docs.rs/crate/rig-http/0.47.2/source/src/runtime.rs)
  with one worker thread that lives for the rest of the process. This differs from
  `reqwest::blocking`'s per-client runtime thread, joined when the last client handle drops.
- **Rig over tungstenite also blocks in DNS.** The [bundled transport](https://docs.rs/crate/rig-tungstenite/0.47.2/source/src/native.rs)
  calls [`connect_async`](https://docs.rs/crate/tokio-tungstenite/0.29.0/source/src/connect.rs),
  which passes a hostname and port to Tokio. For hostnames, [Tokio's string address resolver](https://docs.rs/crate/tokio/1.54.2/source/src/net/addr.rs)
  runs the lookup in `spawn_blocking`; the reqwest resolver setting does not affect that path.
  This is a source finding, not a provider probe.
- **B cancels at `.await` points only.** Blocking code inside a task (or `spawn_blocking`,
  `tokio::fs`, DNS through `ToSocketAddrs`) is not interrupted, and dropping a runtime waits for
  its blocking-pool work. The spike uses none of these and connects to a resolved `SocketAddr`.
- **Completion can win a stop race.** A returns a stop recorded before `Slot::finish`;
  B's `select!` can choose completion if both branches are ready. A late stop cannot
  change an outcome already determined.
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
