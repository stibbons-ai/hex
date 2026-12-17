# Spike #81: recover a partial Intake fan-out

Runs one typed Intake through two durable-execution engines behind the same Application
ports and kills them after three of five handoffs. Findings and the recommendation for
[#76](https://github.com/stibbons-ai/hex/issues/76) are in [FINDINGS.md](FINDINGS.md).
This is an experiment: nothing here is part of V1, and no hex service uses it.

## Layout

| Crate | Role |
| --- | --- |
| `application` | Engine-neutral Intake, Document and DocumentReceived data (prefixed, validated UUIDv5 IDs) and the ports `IntakeWorkflow`, `DocumentReceivedConsumer`, `FanOutProgress`. Synchronous; depends only on `serde` and `uuid`. |
| `peer` | The controlled consumer peer (loopback TCP, records every attempt, never deduplicates), its `PeerConsumer` adapter and the process contract both engine binaries share. |
| `engine-durare` | `intake-durare`: embedded [Durare](https://crates.io/crates/durare) 0.5.0 over SQLite. |
| `engine-restate` | `intake-restate`: a [Restate](https://restate.dev) Rust SDK 0.14.0 service endpoint for a self-hosted `restate-server` 1.8.2. |
| `harness` | Starts the real binaries (and `restate-server`), SIGKILLs and restarts them against the same state, and asserts through the shared contract. |

Both binaries implement the same commands: `worker` (runs the workflows; `--halt-after N`
parks the Intake after N durable handoffs, `--halt-after-effect yes` parks each consumer
after its peer accepted and before the engine records it), `accept` (the `IntakeWorkflow`
port) and `progress` (the `FanOutProgress` port, as JSON). Durare adds `verify` (its
replay check); Restate adds `register` (a deployment) and `diagnose` (raw invocation rows).

## Run

Requires Rust 1.100.1, macOS on Apple silicon (the pinned `restate-server` build) and
`sqlite3` on `PATH`: the Durare tests read engine rows with it for `evidence.log`, and
four of them fail without it. `curl` fetches the server, `jq` builds notices, and the measurement
needs `curl`, `jq`, `python3` and `lsof`. Everything binds `127.0.0.1`; state and logs go to
`target/spike-81/<engine>-<test>/` (wiped when that test starts again; `cargo clean`
removes it).

```sh
cd spikes/81-intake-recovery
scripts/fetch-restate-server.sh        # once: restate-server 1.8.2 into .tools/, SHA-256 checked
cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings
cargo test --locked -p application
cargo test --locked -p harness --test durare
cargo test --locked -p harness --test restate -- --test-threads=1
scripts/measure-runtime.sh             # sizes, idle RSS and listeners (FINDINGS "Deployment and runtime")
```

`RESTATE_SERVER_BIN` overrides the server path. A missing or different server fails the
Restate tests with `harness setup failed`, never a skip. Harness failures print as
`harness …`; engine behaviour failures as `engine: …`.

Each test's `evidence.log` records progress snapshots, peer counts and engine rows; the
`*.out`/`*.err` files hold every process's output, including `restate-server` logs.

## Dependencies

Its own `Cargo.lock` and [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES), regenerated with
`scripts/notices.sh > THIRD_PARTY_NOTICES` whenever the lockfile changes.
