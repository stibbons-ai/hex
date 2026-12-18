# Spike #83: durable tool replay in a crashable Conversation

Combines [#80](../async-boundary/README.md)'s isolated async boundary,
[#81](../81-intake-recovery/FINDINGS.md)'s conditional Restate recommendation and
[#82](../rig-loop/README.md)'s Rig client and agent loop in one assistant Conversation that
is killed around a mutating `retry_workflow` call. Findings for
[#76](https://github.com/stibbons-ai/hex/issues/76) story 32 are in [FINDINGS.md](FINDINGS.md).
An experiment: nothing here is part of V1, and no hex service uses it. Synthetic state, loopback
only, no live model.

## Layout

| Path | Role |
| --- | --- |
| `src/application.rs` | Engine-neutral: prefixed UUID IDs (`cnv_`, `run_`, `op_`), the `RunControl` port and the `retry_workflow` tool (a `rig_loop::agent::ToolRunner`). Synchronous; imports no engine, runtime or Rig type. The loop is #82's `rig_loop::agent::run`, unchanged. |
| `src/run_store.rs` | `RunControl` over SQLite: the effect owner. One `BEGIN IMMEDIATE` transaction logs the call in `retry_calls` and creates the retry Run in `runs` only if its operation identity (`UNIQUE`) has none. |
| `src/main.rs` | `conversation-restate`: the Restate adapter (SDK 0.14.0 workflow `ConversationFlow`) and the composition root. |
| `src/halt.rs` | Test-only crash cuts: print `HALT <cut>`, then stop for good. |
| `tests/crash.rs`, `tests/support/` | The walkthrough: real restate-server and worker processes, SIGKILL and restart, a scripted model peer; also the workflow-key refusal and a call id reused in a later turn. |
| `tests/owner.rs`, `tests/cli.rs` | The tool against the real SQLite owner (unknown, non-failed and reused-operation targets, unknown tool, bad `run_id`, unopenable store); CLI flag parsing (missing value, unknown or other command's flag). |

`conversation-restate seed --db FILE --run RUN_ID --work TEXT` creates the control store with
one failed Run. `conversation-restate worker --listen ADDR --db FILE --model-url URL [--halt CUT]`
serves the workflow; `CUT` is `before-effect`, `after-effect` or `after-checkpoint`.

## Run

Requires Rust 1.100.1 and macOS on Apple silicon (the pinned `restate-server` build). The
harness uses the server spike #81 downloads; `RESTATE_SERVER_BIN` overrides its path. State and
logs go to `target/spike-83/<cut>/` (wiped when that test starts again): `evidence.log` holds the
model requests, control-store rows, answer and the Restate journal of each run; `*.out`/`*.err`
hold every process's output.

```sh
cd spikes/83-durable-tool-replay
../81-intake-recovery/scripts/fetch-restate-server.sh   # once: restate-server 1.8.2, SHA-256 checked
cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings
cargo test --locked -- --test-threads=1
```

A missing or different server fails the crash tests with `harness: restate-server 1.8.2 not
runnable`, never a skip. `harness:` failures are setup or timeouts (inconclusive); `engine:`
failures are observed property violations, including a Conversation that failed terminally.

## Dependencies

Its own `Cargo.lock` and [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES), regenerated with
`scripts/notices.sh > THIRD_PARTY_NOTICES` whenever the lockfile changes. `rig-loop` is a path
dependency on `../rig-loop`.
