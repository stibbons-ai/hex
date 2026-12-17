# Spike #81 findings: Durare vs Restate for a partial Intake fan-out

Evidence and a recommendation for [#76](https://github.com/stibbons-ai/hex/issues/76), not
an adoption decision. Observed on 2026-12-17, macOS (Apple silicon), Rust 1.100.1, with
Durare 0.5.0 (`sqlite` feature only), Restate Rust SDK 0.14.0 and `restate-server` 1.8.2.
Every result below comes from the tests in `harness/tests/`, rerun with the commands in
[README.md](README.md#run); each test's `target/spike-81/<engine>-<test>/` folder keeps
the evidence log and every process's output.

## What ran

One Intake with five Documents. Its workflow publishes one `DocumentReceived` handoff per
Document, keyed by a stable UUIDv5, to an independent consumer workflow, and finishes
without waiting for them. Each consumer hands its Document to a controlled peer over
loopback TCP with a bounded deadline. The engine retries it a bounded number of times.

- **Durare**: one process. Workflows run in-process on a SQLite file. `accept` inserts the
  Intake row `ENQUEUED`; the worker's queue dispatcher runs it. Each handoff is
  `ctx.start_workflow` onto a queue under the handoff's ID: a child row plus the parent's
  checkpoint.
- **Restate**: `restate-server` (journal, scheduler, ingress and admin API) plus one worker
  process serving an HTTP/2 endpoint. `accept` goes through ingress. Each handoff is a
  one-way call to a Restate workflow keyed by the handoff's ID, awaited until the server
  returns its invocation ID.

"Kill" is SIGKILL: the worker for Durare; the worker and `restate-server` for Restate. Both
restart against the same state directory.

## Results

| Scenario (test name) | Durare 0.5 + SQLite | Restate 1.8.2 |
| --- | --- | --- |
| Kill after exactly 3 durable handoffs; restart (`recovers_partial_fan_out`) | Passed. After the kill, before any worker ran: the Intake was unfinished and exactly handoffs 0–2 were durable. After restart: 5/5 consumers finished, each completed exactly once at the peer (5 completions in 8 attempts; the 3 extra were attempts held when the kill hit). A second restart re-ran nothing. | Passed, with the same counts. |
| Duplicate submission (`duplicate_submission_starts_once`) | Passed. Four concurrent `accept` processes returned 1 `accepted` and 3 `already_accepted`. Also `already_accepted` after completion and after a restart. 5 peer completions. | Passed, with the same outcome (ingress `Accepted` / `PreviouslyAccepted`). |
| Bounded retry, real timeout, sibling progress (`bounded_retry_timeout_and_sibling_progress`) | Passed. Consumer 0 was held by the peer, hit its 700 ms deadline 3 times and failed. Consumer 1 succeeded on attempt 3 after 2 `RETRY`s. Consumer 2 was refused once and failed without retry. Consumers 3–4 and the parent succeeded while consumer 0 was still running. | Passed, with the same attempt counts (3/3/1/1/1). |
| External effect done, not yet recorded, then kill (`effect_before_record_repeats`) | Passed, with the at-least-once gap visible: all 5 effects repeated once (2 peer completions each). | Passed, with the same repetition. |
| Changed workflow (v2 hands off in reverse) over unfinished v1 history, no versioning (`unversioned_change_*`) | **Silent loss.** Replay matched child starts by workflow name and position only, so v2's starts re-attached to v1's children. Handoffs 3 and 4 were never started; the Intake reported **succeeded** with 3/5 consumers. `verify_replay`, Durare's pre-deploy check, reported `divergence=None matched=5 recorded=5`. Reproducer: `unversioned_change_silently_drops_handoffs`. | **Rejected.** The server logged `Detected journal mismatch … [570 Journal mismatch]` and kept the Intake `backing-off`. No new handoff was accepted and nothing was lost. Restoring v1 code at the same endpoint finished it 5/5, once each (`unversioned_change_is_rejected_until_old_code_returns`). |
| Same change with the engine's versioning (`patched_change_…`, `new_deployment_…`) | Passed with `ctx.patch`: old history finished on the v1 path (order 0–4) and a new Intake took v2 (order 4–0). Each consumer completed once. | Passed with v2 registered as a new deployment and the v1 endpoint kept running: the old invocation stayed pinned to v1 and the new Intake ran on v2. Each consumer completed once. |
| Version limit (`other_app_version_leaves_old_history_unrecovered`) | A worker with another application version recovered nothing (`READY recovered=0`) and the old Intake stayed at 3/5. A worker with the original version then finished it once. | Not applicable: in-flight invocations are pinned to their deployment, which must stay reachable (previous row). |
| Retention limit (`duplicate_after_workflow_retention_runs_again`) | Not tested. Durare keeps history until a `RetentionPolicy` deletes it; none is configured by default. | With retention cut to 1 s, the server purged the completed Intake. The same `accept` then returned `accepted` and **re-ran all five consumers** (2 completions each). Default retention is `1d` (`default-workflow-completion-retention`, `default-journal-retention`). |

Engine failures and harness failures stay separate. Every engine assertion starts
`engine:`, and every harness problem (missing binary, process start, marker timeout)
surfaces as `HarnessError`. Neither engine produced a harness failure in the final runs.

## Comparison

### Deployment and runtime

| | Durare | Restate |
| --- | --- | --- |
| Processes | The hex process only | hex worker endpoint plus `restate-server`, a second supervised service with its own state |
| State | One SQLite file (WAL, `synchronous=NORMAL`) | RocksDB data under the server's base dir |
| Listeners | None | Server: ingress, admin and node fabric ports. Worker: an HTTP/2 endpoint the server calls. All bound to `127.0.0.1` here (checked with `lsof`). None are authenticated by default. |
| Idle memory (RSS, measured) | Worker ~12 MB | Server ~163 MB; worker endpoint ~8 MB |
| Size | `intake-durare` release 9.0 MB | `intake-restate` release 10.5 MB; `restate-server` binary 242 MB |
| Restart to work | Immediate (`recover()` at start) | Server health, then partition leadership: state queries failed for a moment after `/health` returned 200. The harness waits for a query to succeed. The server retries the endpoint with backoff (max 2 s in the harness; default policy 500 ms × 2ⁿ up to 1 min, 70 attempts, then **pause**). |
| Telemetry | None found | **On by default** (`disable-telemetry = false`); the harness sets `RESTATE_DISABLE_TELEMETRY=true` |
| Upgrades | Pin the application version. Durare's default is a SHA-256 of the executable, so every rebuild would strand unfinished runs; `DBOS__APPVERSION` in the environment overrides code. Wrap workflow changes in `ctx.patch`. | Register each release as a new deployment and keep every older endpoint reachable until its pinned invocations finish. An in-place code change is rejected loudly, not lost. |
| Fencing | `recover()` requires that the previous executor has stopped. There is no lease: two workers on one file can run the same workflow. | The server owns invocation ownership. |
| Maturity | Community crate, first published 2026-06, 2 contributors, 0.x API | Server and SDK by Restate, project since 2023, 60+ contributors |

### Compatibility with hex's rules

- **No engine context in Application: holds for both.** `cargo tree -p application -e normal` shows only `serde` and `uuid`. The ports are synchronous and take no engine type. Engine macros (`#[restate_sdk::workflow]`) and contexts stay in the adapter crates. Neither adapter builds a second engine: the halt hooks only park a task, and retries, recovery and versioning are the engines' own.
- **Dependency injection: both impose `Send + Sync + 'static` at the adapter.** Durare's `register` needs `F: Fn + Send + Sync + 'static` with `Send + 'static` futures. Restate's `Endpoint` stores services as `Send + Sync + 'static` with `Send + 'static` futures. Both adapters therefore hold the consumer as `Arc<dyn DocumentReceivedConsumer + Send + Sync>`. The README rule ("DI never imposes `'static`, `Send` or `Sync`") holds for Application traits, not for the engine boundary, with either engine. Durare's own docs recommend a process global (`OnceLock`) for dependencies. The spike uses closures instead.
- **ADR 0005 / 0008.** Durare fits the current shape: one process, one file on the data volume. Restate adds a stateful service to the compose stack and three unauthenticated APIs. On a compose network every container can reach the admin API, which registers deployments and kills invocations. The admin API needs the same loopback-publish discipline as ADR 0005, plus request identity keys (`Endpoint::identity_key`) on the worker endpoint. [INFERENCE] The official Restate container image should run under OrbStack. The spike did not run it in a container.
- **Licences.** Durare and the Restate SDK are MIT-compatible (MIT OR Apache-2.0; MIT). `restate-server` is BSL 1.1 with an Additional Use Grant that permits running it for one's own services, converting to Apache-2.0 four years after each release. It is downloaded, not linked or redistributed. The Restate SDK enables `reqwest`'s default TLS (`aws-lc-rs`, a C build) regardless of the spike's `default-features = false`. One build-only dependency is MPL-2.0 (`version-ranges`, via the SDK's code generator). Every package is listed in [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES).

### Side-effect gaps (both engines)

- A step or `run` body is at least once. An effect that happened before the engine
  recorded it is repeated after a crash; `effect_before_record_repeats` shows it for both.
  Neither engine makes SMTP exactly once. Forwarding keeps #76's documented trade-off
  (accept a possible duplicate) and must not count on recipient deduplication.
- Stable logical IDs carry duplicate protection: Intake keyed by Message-ID, handoffs by
  Document. With Durare, a crash between a child insert and the parent's checkpoint would
  re-insert under the same ID, which is a no-op. [INFERENCE] The spike never killed inside
  that window.
- Restate forgets a completed workflow key after retention (1 day by default). After that,
  the same key starts the work again. #76's "retain processing and deduplication history"
  must therefore live in hex's own SQLite, not in Restate's retention.

## Recommendation for #76

**Restate, conditionally.** Durare fails the "replay after workflow changes" criterion
dangerously. Restate passes every criterion here, at a higher operational cost.

1. **Durare's failure is silent.** An ordinary code change, reordering or swapping which
   Document a handoff goes to, completed an Intake with two Documents never handed off and
   reported success. Its own replay verifier passed the change. Avoiding this needs
   `ctx.patch` discipline on every change plus a pinned application version, enforced by
   review alone. That is exactly the failure #76's "replaying a partial fan-out must neither
   lose pending consumers" rules out. Adding a hex-side journal check to compensate would
   be the "second workflow engine" #76 forbids.
2. **Restate's failure mode is loud and recoverable.** A mismatch stops the invocation and
   loses nothing. Deployment pinning is built in.
3. **Costs to accept with Restate:**
   - a second supervised, stateful service (~163 MB idle);
   - keeping old worker versions reachable until their invocations finish;
   - BSL licensing of the server;
   - telemetry to switch off;
   - three loopback APIs to secure;
   - hex-owned deduplication history, because the 1-day retention would otherwise let a late duplicate run again.

Before adopting either, prove these in their own slices:

- Restate under compose per ADR 0008: the container, its volume, backup, restart policy and loopback publish.
- An identity key between server and worker.
- Server version upgrades with invocations in flight.
- The official DBOS Rust SDK (`dbos-transact-rust`), not evaluated here. It shares Durare's model, so check its replay guard specifically.

## Limitations

- One machine, several full runs during development and one final pass. The only
  intermittent failure was a harness bug (querying Restate before partition leadership),
  fixed by the readiness wait. Nothing was soak-tested.
- Power loss or OS crash was not simulated. Durare's `synchronous=NORMAL` WAL can lose the
  last commits on power loss. Restate's RocksDB WAL fsync is on by default
  (`rocksdb-disable-wal-fsync = false`).
- Restate ran as a native binary, not in a container. The restart delay (endpoint backoff)
  was tuned short for the tests.
- Engine-level timeouts were not exercised: Durare `WorkflowOptions::timeout`, Restate
  inactivity and abort timeouts. The tested timeout is the consumer's own I/O deadline,
  retried within the engine's bounded policy.
- After a Restate mismatch, the default policy pauses the invocation after 70 attempts. The
  test fixed the code before that, so resuming a paused invocation is untested.
- The fixture is synthetic: one Message-ID and five Documents, no real mail or data.
