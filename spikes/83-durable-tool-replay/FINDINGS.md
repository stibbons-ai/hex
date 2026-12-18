# Spike #83 findings: durable tool replay in a Conversation

Evidence for [#76](https://github.com/stibbons-ai/hex/issues/76) story 32 ("restarting the
assistant does not launch a second manual retry"), not an adoption decision. Observed on
2026-12-18, macOS 27.2 (Apple silicon), Rust 1.100.1, with Restate Rust SDK 0.14.0,
`restate-server` 1.8.2, `rig-core` 0.47.2 and `rusqlite` 0.44.0 (bundled SQLite).
Crash and replay observations come from `tests/crash.rs`, run with the commands in
[README.md](README.md#run); each test records them in `target/spike-83/<test>/evidence.log`.

## What ran

One Conversation: the user asks to retry a failed Run. The scripted model peer answers turn 1
with signed thinking (`sig-turn-1`), text and one `retry_workflow` call (`toolu_retry_1`) for
that Run ID, and any later request with the tool result it was sent. The tool creates a new
Run of the same work (attempt 2) through the `RunControl` port.

- **Application** (`src/application.rs`, plus #82's `rig_loop::agent::run` and transcript
  types, unchanged): synchronous; the loop decides every step from the entries it holds.
- **Engine adapter** (`src/main.rs`): a Restate workflow keyed by the Conversation ID. The
  loop runs on its own OS thread. Its `LanguageModel` and `ToolRunner` ports send each step
  to the async handler, which runs it in `ctx.run` (`model`, `tool`) and hands back the
  journaled result. After a restart, Restate replays the handler: the loop starts again
  from the prompt, and every recorded step comes back from the journal without running its closure.
- **Model adapter**: #82's `RigAnthropic` (its own current-thread Tokio runtime, 5 s deadline),
  called on a separate thread per call so it never blocks inside Restate's runtime.
- **Effect owner** (`src/run_store.rs`): SQLite (WAL, `synchronous=FULL`). A committed
  transaction survives process death in any synchronous mode; FULL adds a WAL sync per commit
  for OS crash and power loss. This spike does not test either. One `BEGIN
  IMMEDIATE` transaction per call logs it in `retry_calls` and creates the retry Run in `runs`
  only if no Run carries its operation identity (`UNIQUE`). The operation identity is UUIDv5
  of the Conversation's UUID bytes and the provider call id. Two tables keep every committed
  call (`retry_calls`, attempts at the owner) and the Runs (`runs`, effects), so a duplicate
  effect and a duplicate call are told apart.

"Kill" is SIGKILL of the worker and `restate-server`. Both restart against the same state.
The harness kills on the worker's `HALT <cut>` line; the worker stops at the cut for good, so
no timing is guessed.

## Results

Three passing runs in a row of `tests/crash.rs` (`--test-threads=1`; three crash cuts, the
workflow-key refusal, the reused call id and the model transport over an http and an https
redirect; 25 to 26 s each). The model
peer and the SQLite file sit outside the killed processes and are read directly.

| Cut (test) | At the kill | After restart |
| --- | --- | --- |
| `before-effect`: in the tool, before the control transaction (`kill_before_the_effect_runs_the_tool_once`) | 1 model request (0 assistant turns); 0 calls; only the failed Run | 2 requests in total (0 and 1 assistant turns); 1 call; 1 retry Run (attempt 2, `retry_of` the failed Run, the call's operation identity) |
| `after-effect`: control committed, before the engine records the tool result (`kill_between_effect_and_checkpoint_reenters_with_the_same_operation`) | 1 request; 1 call; the retry Run committed | 2 requests; **2 calls with the same operation identity, both answered with the same retry Run**; still 1 retry Run |
| `after-checkpoint`: `ctx.run` for the tool returned, before the next model call (`kill_after_the_checkpoint_reuses_the_recorded_tool_result`) | 1 request; 1 call; the retry Run committed | 2 requests; **still 1 call**: the tool did not run again; 1 retry Run |

In every cut:

- The recorded first model turn was reused: the peer never saw a second request with 0
  assistant turns. Request 2 carried the turn back exactly as received: the thinking block with
  `sig-turn-1`, the text, then `tool_use` `toolu_retry_1` with its input. It also carried a
  `tool_result` for `toolu_retry_1` whose text is the retry Run (`{"failed":…,"retry":…,"attempt":2}`).
- The answer, read from Restate's workflow output after recovery, names that same retry Run.
- Observed in each `evidence.log`, not asserted by a test: the Restate journal (`sys_journal`)
  of the finished Conversation had 8 entries: input, `model` run and its notification, `tool`
  run and its notification, `model` run and its notification, output.

What replayed per cut:

| Cut | Model turn 1 | Tool call | Model turn 2 |
| --- | --- | --- | --- |
| before-effect | from the journal | executed (first time at the owner) | executed |
| after-effect | from the journal | **executed again**, same operation identity; the owner returned the Run it had committed | executed |
| after-checkpoint | from the journal | from the journal | executed |

The harness detects the failures it targets. Each temporary mutation below, reverted
afterwards, failed the expected test:

| Mutation | Failed test | Observed |
| --- | --- | --- |
| No deduplication at the effect owner (lookup disabled, `UNIQUE` dropped) | `…reenters_with_the_same_operation` | 3 Runs: attempts 2 and 3 for one operation |
| Tool called outside `ctx.run` | `…reuses_the_recorded_tool_result` | the recorded call ran again |
| Model called outside `ctx.run` | all three | requests by assistant turns not `[0, 1]` |

### The post-checkpoint barrier

The `after-checkpoint` cut relies on `ctx.run` resolving only after the server has stored the
result. In SDK 0.14.0 the run future waits for the server: `propose_run_completion`
(`restate-sdk-0.14.0/src/endpoint/context.rs:1177-1231`, `RunCommand::poll_closure`) only proposes
the result. With service protocol v7 or later, shared core 8.7.4 caches the result and
completes the future when `ProposeRunCompletionAck` arrives
(`restate-sdk-shared-core-8.7.4/src/vm/transitions/journal.rs:894-921`,
`async_results_state.rs` `enqueue_run_completion_ack`). Before v7 it waits for the stored
notification. The protocol says the ack is sent once "the proposal was correctly stored and
replicated" (`restate-sdk-shared-core-8.7.4/service-protocol/dev/restate/service/protocol.proto:245`).
The crash test observed reuse of the recorded result without a second owner call. It does not
independently observe acknowledgement, and the negotiated protocol version was not logged.

## Property: one retry per explicit request

**Holds as tested, because of the effect owner, not the engine.** In the `after-effect` cut
Restate ran the tool body again, as #81 found for every `run` body (at least once). Only the
owner's atomic dedup on the stable operation identity kept it at one retry Run. The engine
contributes the rest: the recorded model turn is reused, so the model cannot issue a new call
id (a new operation identity) for the same request. After the tool checkpoint, the tool does
not run again at all.

Scope and limits of the property:

- One explicit request means one provider call id in one recorded assistant turn. A model
  that asks twice in different turns, with distinct call ids, creates two operation identities
  and two retries, by design. A later turn that reuses a recorded call id gets no retry (next
  point).
- The identity assumes provider call ids are unique within a Conversation. Anthropic's are;
  OpenAI-compatible or local providers may emit per-turn ids such as `call_0`. #82's model
  adapter refuses a turn whose `tool_use` reuses a call id from an earlier turn as
  `Permanent(InvalidOutput)`, before the turn is recorded or any tool runs; this adapter makes
  that a terminal failure of the whole Conversation. No second turn is accepted and the owner
  gets no second call (`a_call_id_reused_in_the_next_turn_fails_the_conversation`). With such a
  provider, every Conversation that makes a second tool call fails, so V1 needs a call identity
  that does not rely on provider ids, or must restrict providers. The owner's own refusal of an
  identity reused for another Run (tool fails with "already retried", nothing created, call
  logged; `tests/owner.rs`) is an independent second guard for an adapter without that check;
  through this adapter it is unreachable. Ids empty or repeated within one turn are #82's
  refusal (Rig gives them a local id), not tested here.
- The owner must be hex's own transactional store. An effect without dedup by operation
  identity (SMTP, a remote API without idempotency keys) repeats across the gap.
- The model turn is safe only once it is journaled. A crash after the provider answered and
  before the `model` run was acknowledged repeats the request. That costs a request, and the new
  turn may carry other call ids, which is harmless only because no tool from the lost turn ran.
- Authorization of the request (#76: allowed identity, explicit and unambiguous) was not
  built; the spike starts the workflow directly.

## Chosen stack for this experiment (evidence, not binding)

Restate (self-hosted server 1.8.2, SDK 0.14.0) for durable execution of the Conversation; #82's
application-owned loop and Rig 0.47.2 as model client; hex's SQLite as the owner of every
mutating effect, deduplicating by operation identity.

### Execution boundaries

| Layer | Runs on | Async? |
| --- | --- | --- |
| Application: loop | one OS thread per running Conversation invocation | no |
| Restate handler, endpoint | the worker's multi-threaded Tokio runtime | yes, only in `src/main.rs` |
| Rig model call | one OS thread per call, running Rig's own current-thread runtime | inside the adapter only |
| `retry_workflow` tool (including the operation ID) and its SQLite control store | Tokio's blocking pool (`spawn_blocking`) | no |

The Conversation ID is parsed and checked against the workflow key in the async handler.

No engine context, macro or Tokio type reaches `src/application.rs`; its only engine-facing
contract is the two #82 ports. The bridge between the synchronous loop and the async handler is
about 100 lines (`Step`, `JournaledModel`, `JournaledTools`). This is a module boundary, not a
crate boundary: the single crate also links Restate, Rig and SQLite. V1 would split them as
#81 did.

### Costs

Measured on 2026-12-18 with the versions above (one sample each, release build, Darwin arm64):

| | Value |
| --- | --- |
| `conversation-restate` release binary | 12,964,128 bytes |
| Idle worker RSS, 10 s after `READY`, no Conversation | 14,304 KiB |
| Locked external packages | 303 (137 are the same versions as `spikes/rig-loop`) |
| Journal per Conversation with one tool call | 8 entries; the model entries hold the full Rig turn, thinking signature included |
| One crash test (server start, kill, restart, answer) | about 4 to 5 s wall time (suite of 7 above: 25 to 26 s) |

From #81 (not remeasured): `restate-server` 241,739,040 bytes and 168,720 KiB idle RSS, a
second supervised stateful service with three unauthenticated loopback APIs, telemetry on by
default, BSL 1.1.

Evidenced in code here: the loop replays from the prompt on every recovery (CPU and
`validate` per recorded step, no I/O). The journal holds the steps of this spike's single user
message, not a Conversation's history: a workflow's `run` executes once per key (see
[Unresolved constraints](#unresolved-constraints)).

### Against Durare, with #81 plus this Conversation

Durare was not run here (no bake-off, per the brief). What this experiment adds to #81:

- **The tool property does not choose the engine.** Both engines run a step body at least once
  (#81 `effect_before_record_repeats`), so either needs the same hex-owned dedup at the effect
  owner. Reusing the recorded model turn and tool result is what a journaling engine provides;
  #81 shows Durare records step outputs in SQLite. [INFERENCE] Durare would reuse them the same
  way; not run.
- **Upgrades weigh more for Conversations than for Filing.** A Conversation is long-lived and
  its journal holds Rig's serialized turn. A deploy that changes the tool set, limits or step
  order meets old journals. #81 found Restate pins an invocation to its deployment and rejected
  the tested change, while Durare under a stable version replayed a changed order silently. That
  difference matters here, because a silent mismatch between step and journal could hand a tool
  result to the wrong call.
- **Operational cost is #81's**: Restate is a second service and store against #76's "SQLite
  for V1 application state" and "no standalone broker", while Durare runs in-process.

Restate is this experiment's stack, not a V1 adoption. No new V1 engine decision is made here;
#81's conditional Restate recommendation stands, now also backed by Conversation evidence, with
the added conditions below.

## Unresolved constraints

- **Unrecorded effects**: anything a tool does outside an owner that deduplicates by operation
  identity repeats in the `after-effect` gap. V1 tools need that owner, or must accept repeats
  as Forwarding does.
- **Retention**: Restate purges a completed workflow after 1 day by default (#81). A Conversation
  start resent after that runs again, a new model request whose new call id is a new operation
  identity. Conversation and message dedup must live in hex's store (#76 already keys chat by
  incoming message), not in Restate's retention. The journal also holds the model's thinking
  and tool results in Restate's RocksDB until purged.
- **Deployment**: old deployments must stay reachable until their Conversations finish (#81).
  Not tested with a Conversation.
- **One message per workflow run**: restate-sdk 0.14.0 runs a workflow's `run` handler
  "exactly once per workflow instance" and accepts one submit per workflow ID (`lib.rs:176`,
  `:513`). This spike keys the workflow by Conversation ID and handles one user message, but a
  Conversation is a root and its replies (GLOSSARY) and #76 keys chat by incoming message. So
  each user message needs its own invocation (a workflow keyed by message, or a Virtual Object
  keyed by Conversation with one call per message); the journal holds only that message's
  steps, and hex's SQLite owns the cross-message history from which the next model turn is
  rebuilt. Untested here, and not a binding architecture decision.
- **Model identity**: replay sends the stored continuation. #82 shows a changed model id
  silently replays thinking as plain text, so the model must stay fixed for an in-flight Conversation.
- **Threads**: one loop thread per running invocation, plus one per model call, both unbounded
  `std::thread::spawn`. The only cap is Restate's `concurrent-invocations-limit`, 24000 by
  default in restate-server 1.8.2: no practical bound. This spike follows #80's isolation but
  not its bounded pool; V1 needs #80's try-admission in the model and tool adapters.
- **Model transport**: `--listen` and `--model-url` must be loopback IP literals
  (`tests/cli.rs`). Rig's shared reqwest client (rig-reqwest 0.47.2) reads proxies from the
  environment and follows up to 10 redirects across origins with the request body, and #82's
  `RigAnthropic::new` takes no client of its own. The worker therefore overwrites the proxy
  environment at startup (dead proxy `127.0.0.1:0` for every host but loopback IPs, CGI mode
  off). Tested with a hostile proxy environment (`HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY`
  naming a loopback stand-in, `NO_PROXY` empty, CGI mode on) and a redirect to a host name, once
  as `http://localhost:<port>` and once as `https://localhost:<port>`
  (`model_traffic_ignores_proxies_and_does_not_follow_{http,https}_redirects_off_loopback_ips`).
  Removing any one override fails at least one of them: `HTTP_PROXY` and CGI off the http case,
  `HTTPS_PROXY` the https case, `NO_PROXY` both. Limits: a redirect to another loopback IP and port is
  still followed; macOS system proxy settings are not compiled into this build
  (no `client-proxy-system`); V1 should inject its own HTTP client with redirects off.
- **Retries**: `ctx.run` stops retrying a retryable model or tool failure after 5 attempts, the
  first included (backoff 100 ms to 1 s; the SDK notes actual attempts may exceed the limit),
  then the workflow fails terminally. The tuning is arbitrary. Each transport test observes
  exactly 5 direct requests at the peer.
- **Store errors**: every rusqlite error becomes the unit `ControlUnavailable` and its cause is
  dropped. A permanent fault (schema, corrupt file) is retried like an outage, then fails with
  only "tool infrastructure failure in retry_workflow". V1 needs typed store errors (#76).
- **IDs for V1** (input to #85; unchanged here): this spike's `prefixed_id!` differs from #81's
  `uuid_id!` (a unit `InvalidId` where #81 has the typed `IdError`, and `uuid(&self)` where #81
  takes `self`), and the workflow key is the formatted `cnv_…` ID where #81 keys by the bare
  UUID.
- **Not covered**: power loss or OS crash; concurrent workers; a crash inside the model call
  before its ack; Restate pausing after its retry budget; workflow versioning with in-flight
  Conversations; real providers; authorization; several tools or turns. One machine, three
  passes plus development runs.
- **Untested branches**: the loop finishing with an error (`Finished(Err)`) or without an
  answer; a dead model or tool thread; the engine's handling of an unreachable control store
  (retried, then terminal); an invalid `--run` or `--halt` value, a missing command or flag;
  `seed` ignoring an existing Run; a malformed Conversation input; a failed tool outcome on the
  wire as `is_error`.
  Tested guards: unknown, non-failed and reused-operation targets, an unknown tool name, an
  absent or malformed `run_id`, and an unopenable or missing store as an infrastructure failure,
  the missing file left absent (`tests/owner.rs`); a Conversation ID other than the workflow
  key and a call id reused in a later turn, a permanent model error, a retryable transport
  error retried to 5 attempts, then terminal (`tests/crash.rs`); a flag without value, an unknown, other command's or
  repeated flag, non-loopback addresses and an occupied listen port, each exit 2 before any
  effect (`tests/cli.rs`).

No ADR is contradicted by this spike. Adopting Restate would need the decisions #81 lists
against ADRs 0005 and 0008.
