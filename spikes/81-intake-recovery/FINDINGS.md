# Spike #81 findings: Durare vs Restate for a partial Intake fan-out

Evidence and a recommendation for [#76](https://github.com/stibbons-ai/hex/issues/76), not
an adoption decision. Observed on 2026-12-17, macOS (Apple silicon), Rust 1.100.1, with
Durare 0.5.0 (`sqlite` feature only), Restate Rust SDK 0.14.0 and `restate-server` 1.8.2.
Every scenario result below comes from the tests in `harness/tests/`, rerun with the
commands in [README.md](README.md#run); each test's `target/spike-81/<engine>-<test>/`
folder keeps the evidence log and every process's output. Runtime measurements,
source references and project data carry their own footnotes.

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
| Kill after exactly 3 durable handoffs; restart (`recovers_partial_fan_out`) | Passed. The peer answered consumer 0 and held the others; the kill came once consumer 0 was recorded `succeeded`. After the kill, before any worker ran: the Intake was unfinished, handoff 0 succeeded, 1–2 unfinished, 3–4 absent. After restart: 5/5 consumers finished, each completed exactly once at the peer (5 completions in 7 attempts; consumer 0 had its single attempt; the 2 extra were attempts on 1–2 held when the kill hit). A second restart re-ran nothing. The other crash tests below kill with all three started consumers held. | Passed, with the same counts. |
| Duplicate submission (`duplicate_submission_starts_once`) | Passed. Four concurrent `accept` processes returned 1 `accepted` and 3 `already_accepted`. Also `already_accepted` after completion and after a restart. 5 peer completions. | Passed, with the same outcome (ingress `Accepted` / `PreviouslyAccepted`). |
| Bounded retry, real timeout, sibling progress (`bounded_retry_timeout_and_sibling_progress`) | Passed. Consumer 0 was held by the peer, hit its 700 ms deadline 3 times and failed. Consumer 1 succeeded on attempt 3 after 2 `RETRY`s. Consumer 2 was refused once and failed without retry. The test waits for one snapshot in which the parent and consumers 3–4 report `succeeded` and asserts in that same snapshot that consumer 0 is `unfinished`. Observed: Intake `succeeded`; consumers 0 and 1 `unfinished`, 2 `failed`, 3 and 4 `succeeded`. | Passed, with the same attempt counts (3/3/1/1/1) and the same early snapshot. |
| External effect done, not yet recorded, then kill (`effect_before_record_repeats`) | Passed, with the at-least-once gap visible: all 5 effects repeated once (2 peer completions each). | Passed, with the same repetition. |
| Changed workflow (v2 hands off in reverse) over unfinished v1 history, no versioning (`unversioned_change_*`) | **Silent loss under the same application version.** v1 and v2 are one binary selected by `--variant`, and both ran under the same explicit application version `spike-81`, so recovery was not version-gated. Replay matched child starts by workflow name and position only, so v2's starts re-attached to v1's children. Handoffs 3 and 4 were never started; the Intake reported **succeeded** with 3/5 consumers. `verify_replay`, Durare's pre-deploy check, run with v2 on the unfinished 3-step v1 history before any v2 worker started, reported `divergence=None matched=3 recorded=3`. Reproducer: `unversioned_change_silently_drops_handoffs`. | **Rejected.** The server logged `Detected journal mismatch … [570 Journal mismatch]` and kept the Intake `backing-off`. No new handoff was accepted and nothing was lost. Restoring v1 code at the same endpoint finished it 5/5, once each (`unversioned_change_is_rejected_until_old_code_returns`). |
| Same change with the engine's versioning (`patched_change_…`, `new_deployment_…`) | Passed with `ctx.patch`: old history finished on the v1 path (order 0–4) and a new Intake took v2 (order 4–0). Each consumer completed once. | Passed with v2 registered as a new deployment while the v1 worker was down, then the v1 worker restarted on its registered endpoint (order in `evidence.log`: `REGISTERED` of v2, then v1 `READY`). The old Intake stayed pinned to v1 (`pinned_deployment_id` = v1's deployment) and finished its handoffs in v1 order; the new Intake ran on v2. Each consumer completed once. Old handoffs 3–4, started after v2 was registered, ran as new invocations pinned to v2: a consumer change in a release applies to an old Intake's not-yet-started handoffs. |
| Version limit (`other_app_version_leaves_old_history_unrecovered`) | A worker with another explicit application version (`spike-81-next`) recovered nothing (`READY recovered=0`) and the old Intake stayed at 3/5: stranded, neither rejected nor lost. A worker with the original version then finished it once. Durare's default version (the executable hash) was not run. | Not applicable: in-flight invocations are pinned to their deployment, which must stay reachable (previous row). |
| Retention limit (`duplicate_after_workflow_retention_runs_again`) | Not tested. Durare keeps history until a `RetentionPolicy` deletes it; none is configured by default. | With retention cut to 1 s, the server purged the completed Intake and, on their own schedule, the five consumer workflows. Once a snapshot showed the Intake and all five consumers absent, the same `accept` returned `accepted` and **re-ran all five consumers** (2 completions each). Historical, not reproduced by the current suite: a superseded version of this test re-accepted as soon as the Intake alone was absent; the new Intake handed off all five again (`HANDOFF 0..4` twice in the worker log), yet the peer counted 5 completions in total after 60 s, so no consumer ran again; their keys were still retained. Default retention is `1d` (`default-workflow-completion-retention`, `default-journal-retention`). |

An `engine:` failure is an observed violation: a snapshot the engine returned contradicted
an assertion. `harness setup failed` and `harness process failed` are harness or
environment failures. `harness timed out` is inconclusive: a lost handoff, a missing `HALT`
marker or a stalled sibling and a slow or broken harness all end as a deadline. Progress
waits put the last snapshot into the timeout message, and `evidence.log`, the worker's
`HANDOFF`/`HALT` lines and the server logs show which it was. An incomplete snapshot taken
before a deadline is not treated as final.

## Comparison

### Deployment and runtime

| | Durare | Restate |
| --- | --- | --- |
| Processes | The hex process only | hex worker endpoint plus `restate-server`, a second supervised service with its own state |
| State | One SQLite file (WAL, `synchronous=NORMAL`) | RocksDB data under the server's base dir |
| Listeners¹ | None (no TCP listener or UDP socket) | Server: ingress, admin and node fabric ports. Worker: an HTTP/2 endpoint the server calls. All four on `127.0.0.1`, no UDP. None are authenticated by default. |
| Idle RSS¹ | Worker 12,608 KiB | Server 168,144 KiB; worker endpoint 8,784 KiB |
| Size¹ (bytes) | `intake-durare` release 9,048,304 | `intake-restate` release 10,548,256; `restate-server` 241,739,040 |
| Restart to work | Immediate (`recover()` at start) | Server health, then partition leadership: state queries failed after `/health` returned 200 until every partition they touch had a leader. The harness waits until this server start has logged `Processor became leader of epoch` for each of its 4 partitions, then for one query to succeed; `evidence.log` records the readiness line before each snapshot. The server retries the endpoint with backoff (max 2 s in the harness; default policy 500 ms × 2ⁿ up to 1 min, 70 attempts, then **pause**). |
| Telemetry | None found | **On by default** (`disable-telemetry = false`); the harness sets `RESTATE_DISABLE_TELEMETRY=true` |
| Upgrades² | Recovery and queue dispatch only claim runs stamped with this process's application version. Its value is `DBOS__APPVERSION`, else the configured one, else a SHA-256 of the executable. Two safe routes: **(a)** keep the default per-build version and run the old binary against the same database until its runs drain; otherwise they stay stranded without any error. **(b)** Keep one stable version and wrap every incompatible change in `ctx.patch`. A stable version with an unguarded change loses handoffs silently, and `verify_replay` passes it. Tested: (b), the loss, and stranding under an explicit second version. Not run: the default hash, and two versions draining side by side on one file. Mitigation, from source analysis only (not run): on replay `ctx.start_workflow` returns a handle whose `id()` is the recorded child's ID, so an adapter check `handle.id() == handoff ID` after each start would turn the tested reorder into an error: detection, not recovery. It misses changes to other steps or consumer bodies under the same step name, a changed handoff input under the same ID, removal of the last handoff and stranding under another version; what the run does after the check fails was not checked. | Register each release as a new deployment and keep every older endpoint reachable until its pinned invocations finish; the server routes old invocations to them. The one in-place incompatible change tested (reversed handoff order) was rejected at replay, not lost. |
| Fencing | `recover()` requires that the previous executor has stopped. There is no lease: two workers on one file can run the same workflow. | The server owns invocation ownership. |
| Maturity³ | Community crate, 0.x API: repository created 2026-06-10, first crates.io release 2026-07-11, 10 versions, 2 contributors | Server and SDK by Restate: `restatedev/restate` created 2023-01-04, 61 contributors; `restatedev/sdk-rust` created 2024-08-08, 15 contributors |

¹ One run of `scripts/measure-runtime.sh` on 2026-12-17 (Darwin arm64, release builds, restate-server 1.8.2,
the harness's loopback, telemetry, web UI, Prometheus and partition settings). The run starts each process on loopback with temporary state and registers the Restate
worker as a deployment. After 20 s idle, with no Intake accepted, it reads `ps -o rss=` and
`lsof -nP -a -p <pids> -iTCP -sTCP:LISTEN` / `-iUDP` for its own PIDs. Sizes come from `ls -lL`. One sample,
not a load or steady-state measurement.

² Durare 0.5.0 source: version resolution `engine.rs:175-186, 327-337`; executable hash `engine.rs:356-381`;
recovery filter `engine.rs:2659-2685`; dequeue gate `sqlite.rs:843-863`. Replay of a child start compares only
the workflow name recorded at that step position (`check_recorded`, `context.rs:687-705`), and re-attaches to the
recorded child whatever ID the new code passes (`context.rs:972-982`, `sqlite.rs:1600-1617`); the returned
`WorkflowHandle::id()` (`handle.rs:107`) is that recorded child's ID. Patch markers: `context.rs:820-878`. The harness pins
`--app-version spike-81` (`harness/src/lib.rs`).

³ Retrieved 2026-12-17: `curl https://crates.io/api/v1/crates/durare` (`created_at`, `versions`);
`gh api repos/<owner>/<repo> --jq .created_at`; contributors are the paged count of
`gh api 'repos/<owner>/<repo>/contributors?per_page=100&anon=1' --paginate`, anonymous included.
Durare's repository is `SamuelXing/durare`.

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
  the same key starts the work again. Each consumer is a workflow under its own key with
  its own retention clock, so it is purged separately from the Intake. Observed: a
  duplicate sent after all six purges re-ran all five. Historical, from a superseded test
  version not in the current suite: a duplicate sent after the Intake's purge but while the
  consumer keys were retained re-ran none of them. [INFERENCE] A duplicate
  that lands while only some consumer keys are purged re-runs just those consumers, a
  partial repeat; the spike did not catch that state. #76's "retain processing and
  deduplication history" must therefore live in hex's own SQLite, not in Restate's
  retention.

## Recommendation for #76

**Restate, conditionally.** Durare recovers the partial fan-out, but whether "replay after
workflow changes" is safe depends on deploy discipline, and each way that discipline can
fail is silent. Restate passed every scenario in the final runs, at a higher operational
cost; earlier failing runs traced to two harness races, both fixed (see Limitations).

1. **Durare's upgrade safety depends on deploy discipline, and both failure modes are
   silent.** Under one stable application version, reversing which Document each handoff
   goes to completed an Intake with two Documents never handed off and reported success.
   Its replay verifier, run on the unfinished history before the change was deployed,
   passed it. Under a new version, old runs are not lost but are stranded until the old
   binary drains them; nothing reports it. The default per-build version makes every
   deploy a drain. A stable version avoids that, but then every incompatible change needs
   `ctx.patch`, enforced by review. A per-handoff check in the adapter (the started
   child's ID against the handoff's ID; source analysis, not run, see Upgrades) would make
   the tested reorder fail loudly; it is an assertion on the engine's own handle, not a
   second engine. It does not cover changed steps or consumer bodies under the same name,
   a changed input under the same ID, a removed last handoff or stranding, and a miss
   there is exactly the loss #76's "replaying a partial fan-out must neither lose pending
   consumers" rules out.
2. **Restate detected the tested change and lost nothing.** The mismatch stopped the
   invocation until v1 returned. Routing old invocations to their deployment is built in.
   Only the reversed-order mismatch was tested, so this shows detection for that change,
   not for every possible incompatible change.
3. **Costs to accept with Restate:**
   - a second supervised, stateful service (168,144 KiB idle RSS in one measurement, against 12,608 KiB for the Durare worker);
   - keeping old worker versions reachable until their invocations finish;
   - BSL licensing of the server;
   - telemetry to switch off;
   - three loopback APIs to secure;
   - hex-owned deduplication history, because the 1-day retention would otherwise let a late duplicate run again;
   - a second durable store (RocksDB under the server) beside hex's SQLite, against #76's "SQLite for V1 application state";
   - a separate networked service that every handoff passes through, to weigh against #76's "No standalone broker".

Before adopting either, prove these in their own slices:

- Restate under compose per ADR 0008: the container, its volume, backup, restart policy and loopback publish.
- An identity key between server and worker.
- Restate handlers that reject a payload whose ID differs from `ctx.key()`. The spike's handlers do not check it, so anyone with ingress access (unauthenticated by default) can submit a valid `DocumentReceived` under another key and re-run its effect.
- For Durare, the per-handoff child-ID check above, with a test that the reorder then fails loudly.
- Server version upgrades with invocations in flight.
- The official DBOS Rust SDK (`dbos-transact-rust`), not evaluated here. It shares Durare's model, so check its replay guard specifically.

## Limitations

- One machine, several full runs during development, three Restate passes of the previous
  revision (one alone, two beside the Durare suite, the last with it looping throughout)
  and one serial pass of each suite on the current revision. Two
  intermittent Restate failures came from harness races, each seen only with other builds
  running: a state query after a restart before
  every partition had a leader (the harness waited on a probe whose keys covered only some
  partitions; it now waits for a logged leader on all 4), and the retention duplicate sent
  before the consumer keys were purged (it now waits for all six keys absent). A few final
  passes do not rule out other races. Nothing was soak-tested.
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
