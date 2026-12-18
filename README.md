# hex

Daniel's personal agentic assistant (see [GLOSSARY.md](GLOSSARY.md) and [docs/adr](docs/adr)).
What runs today is [hex-sync](crates/hex-sync/README.md): it moves filed Documents from the
Outbox into the Archive, one way and additively.

## What it does

With the Outbox `~/hex/Outbox` and the Archive `~/Archive`, an eligible
`~/hex/Outbox/2026-11/ER/invoice.pdf` goes to the same relative path,
`~/Archive/2026-11/ER/invoice.pdf`. The source is removed only after the Archive copy is
verified to match it byte for byte. If the Archive already holds an identical file there, that
copy is reused and the source removed. If it holds a different file, that file is left as it
is and the Document is copied next to it as `invoice (1).pdf` if that name is free (else the
lowest free `invoice (n).pdf`). Nothing in the Archive is ever deleted or overwritten.

- Both roots are local folders that already exist, are not the same folder and don't contain
  each other; otherwise the run stops before touching anything.
- A file is eligible once it was last modified at least `min_age_secs` ago (default 60
  seconds). `*.partial` files and symlinks are skipped.

Mail intake, Filing, Forwarding, Slack and the recovery service are planned in
[#76](https://github.com/stibbons-ai/hex/issues/76) and not available.

## Setup

Requires Rust 1.100.1 or later. Write a config, for example `~/.config/hex/sync.toml` (paths
absolute or starting with `~/`):

```toml
outbox = "~/hex/Outbox"                 # required
archive = "~/Archive"                   # required
log = "~/Library/Logs/hex/sync.log"     # required, appended to; outside both roots
min_age_secs = 60                       # optional, default 60
```

Then, from `crates/hex-sync`, look at the plan first, and sync once it looks right:

```sh
cd crates/hex-sync
cargo run --locked -- --config ~/.config/hex/sync.toml --dry-run   # prints the plan; changes nothing
cargo run --locked -- --config ~/.config/hex/sync.toml             # syncs once
```

Scheduling, the log format, exit codes and limits: [crates/hex-sync/README.md](crates/hex-sync/README.md).

## Development

Design and testing rules for humans and agents. [#76](https://github.com/stibbons-ai/hex/issues/76) is the authority for V1 (planned, not a runnable workspace); `crates/hex-sync` is the only production crate. It uses Rust edition 2024. [`spikes/`](spikes/composition/README.md) holds non-production experiments, including the standalone Rust 2024 binary [`spikes/rig-loop`](spikes/rig-loop/README.md) for [#82](https://github.com/stibbons-ai/hex/issues/82). Before designing, read the list in [docs/agents/domain.md](docs/agents/domain.md#before-designing-read-these).

### Design

- Smallest design justified by a concrete risk. Domain owns rules and values, Application owns use cases and ports, Adapters implement ports, Server alone binds services.
- Every service dependency, including service to service inside Application, is a trait; data stays concrete.
- Borrow first, `Box` for exclusive ownership, `Arc` only for necessary sharing; dependency injection never imposes `'static`, `Send` or `Sync`.
- Business logic is synchronous. Isolate justified async, and bound every external operation and retry.
- The Server crate wires services with plain constructors, no DI container ([ADR 0010](docs/adr/0010-v1-composes-services-explicitly-without-shaku.md)). Runtime, engine and model-client choices are left to spikes.
- IDs, dates, addresses and paths are validated, distinct newtypes, also on decode and persistence reads. Share repeated ID behaviour with a small declarative macro; no aliases, no raw UUIDs.
- Give each internal UUID type an explicit, unique prefix that survives Rust renames. The macro uses `<prefix>_<canonical UUID>` (e.g. `doc_550e8400-e29b-51d4-a716-446655440000`) for `Display` and serialization, and includes it in `Debug`. `FromStr` and deserialization must round-trip that form and reject missing or wrong prefixes.
- Bind UUIDs directly to native UUID columns or 16-byte SQLite BLOBs. Keep prefixes out of database keys and UUIDv5 inputs; never derive either from formatted or serialized IDs.
- Keep external IDs, generated UUIDv7 and deterministic UUIDv5 apart. UUIDv5 uses fixed namespaces and unambiguous canonical inputs, with stable vectors across rename and restart. Logical work is distinct from its attempts: Forwarding is keyed by Document and stable target; a retry creates another attempt for that same work.
- Model states as variants carrying only valid data.
- Adapters map dependency failures into typed port errors that keep decision fields and safe causes, not library types or string matching. Retryable, permanent and uncertain outcomes stay separate.
- One public error covering several actionable causes: distinguish each privately, using only already-known safe context (operation, configured limit). Never probe payloads, keys or source hooks for diagnostics. Never expose secrets, mail, sensitive tool data or raw provider errors.

### Testing

- Drive public behaviour against controlled peers and isolated state; for recovery, really terminate and restart.
- Use narrower contract tests for mixed IDs, stable vectors, validation and error mapping. No wiring assertions.
- Multi-cause public errors: a source test per cause, plus tests over the real transport proving the same redacted public result and exactly one correct private attribution per failure.
- From `crates/hex-sync`, run the [development check chain](crates/hex-sync/README.md#development). [CI](.github/workflows/hex-sync.yml) runs the full chain on stable Rust on macOS and Linux, plus `cargo test --locked` on Linux with the minimum supported Rust version ([`rust-version`](crates/hex-sync/Cargo.toml)). With `SELF_HOSTED_LINUX_ENABLED` or `SELF_HOSTED_MACOS_ENABLED` on, main pushes and same-repository PRs run that platform's checks on a self-hosted runner instead; fork PRs stay hosted ([Self-hosted CI](.github/self-hosted/README.md)).

### Licences

hex is MIT ([LICENSE](LICENSE)); dependency licences are in [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES). When dependencies change, check licence compatibility and refresh the notices from locked metadata, including transitive, target-specific and dev dependencies, as its header describes.

## More

- [eval/README.md](eval/README.md): the public synthetic eval fixtures (data only, no runnable eval).
- [spikes/async-boundary](spikes/async-boundary/README.md): the #80 spike on isolating async I/O
  from synchronous Rust (experiment and findings, not part of V1).
- [spikes/81-intake-recovery](spikes/81-intake-recovery/FINDINGS.md): spike #81, recovering a partial Intake fan-out with Durare and Restate (an experiment, not part of V1).
- [spikes/rig-loop/README.md](spikes/rig-loop/README.md): the Rig model-client spike (#82): commands, observations, fit and limits.
- [spikes/83-durable-tool-replay](spikes/83-durable-tool-replay/FINDINGS.md): spike #83, crashing an assistant Conversation around a mutating tool call on Restate with Rig (an experiment, not part of V1).
- [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES): dependency licences.
- The retired TypeScript workspace (server, Intake, chat channels, evals) is kept in the signed
  tag [`archive/typescript-v1`](https://github.com/stibbons-ai/hex/tree/archive/typescript-v1)
  (commit `ccdb6f2`). Consult it only for a named historical behaviour, fixture or regression,
  never for architecture, tooling or current requirements.
