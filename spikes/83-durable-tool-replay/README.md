# Spike #83: durable tool replay in a crashable Conversation

Combines [#80](../async-boundary/README.md)'s isolated async boundary,
[#81](../81-intake-recovery/FINDINGS.md)'s conditional Restate recommendation and
[#82](../rig-loop/README.md)'s Rig client and agent loop in one assistant Conversation that
is killed around a mutating `retry_workflow` call. Findings for
[#76](https://github.com/stibbons-ai/hex/issues/76) story 32 are in [FINDINGS.md](FINDINGS.md).
An experiment: nothing here is part of V1, and no hex service uses it. Synthetic state, no live
model, loopback only: the worker refuses a listen address or model URL that is not a loopback
IP literal, and routes every other model destination (a configured proxy, a redirect) to a dead
proxy.

## Layout

| Path | Role |
| --- | --- |
| `src/application.rs` | Engine-neutral: prefixed UUID IDs (`cnv_`, `run_`, `op_`), the `RunControl` port and the `retry_workflow` tool (a `rig_loop::agent::ToolRunner`). Synchronous; imports no engine, runtime or Rig type. The loop is #82's `rig_loop::agent::run`, unchanged. |
| `src/run_store.rs` | `RunControl` over SQLite: the effect owner. One `BEGIN IMMEDIATE` transaction logs the call in `retry_calls` and creates the retry Run in `runs` only if its operation identity (`UNIQUE`) has none. |
| `src/main.rs` | `conversation-restate`: the Restate adapter (SDK 0.14.0 workflow `ConversationFlow`) and the composition root. |
| `src/halt.rs` | Test-only crash cuts: print `HALT <cut>`, then stop for good. |
| `tests/crash.rs`, `tests/support/` | The walkthrough: real restate-server and worker processes, SIGKILL and restart, a scripted model peer; also the workflow-key refusal, a call id reused in a later turn, and model traffic under a hostile proxy environment with HTTP and HTTPS redirects tested separately. |
| `tests/owner.rs`, `tests/cli.rs` | The tool against the real SQLite owner (unknown, non-failed and reused-operation targets, unknown tool, bad `run_id`, unopenable or missing store); the CLI (missing value, unknown, other command's or repeated flag, non-loopback addresses, occupied listen port). |

`conversation-restate seed --db FILE --run RUN_ID --work TEXT` creates the control store if
missing and adds one failed Run; an existing Run with that ID stays unchanged, even with another
`--work`. It is the only command that creates the store.
`conversation-restate worker --listen IP:PORT --db FILE --model-url http://IP:PORT [--halt CUT]`
serves the workflow; both addresses are loopback IP literals (`127.0.0.1:…`, `[::1]:…`), and
`CUT` is `before-effect`, `after-effect` or `after-checkpoint`. Every flag is given at most once.

## Run

Requires Rust 1.100.1 and macOS on Apple silicon (the pinned `restate-server` build). The
harness uses the server spike #81 downloads; `RESTATE_SERVER_BIN` overrides its path. State and
logs go to `target/spike-83/<test>/` (wiped when that test starts again): one directory per cut
(`before-effect/`, `after-effect/`, `after-checkpoint/`) plus `key-mismatch/`,
`reused-call-id/`, `loopback-transport-http/` and `loopback-transport-https/`. `evidence.log` holds the model requests and
control-store rows of each run, and for the cuts the answer and the Restate journal;
`*.out`/`*.err` hold every process's output.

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
