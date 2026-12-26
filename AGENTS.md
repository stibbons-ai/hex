# hex

## Agent skills

### Issue tracker

GitHub Issues on `stibbons-ai/hex` via `gh`. See `docs/agents/issue-tracker.md`.

### Triage labels

Default five canonical labels (`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: root `GLOSSARY.md` + `docs/adr/`. See `docs/agents/domain.md`.

## Rust implementation and review

Before designing, read the list in [`docs/agents/domain.md`](docs/agents/domain.md#before-designing-read-these).

[Cargo dependencies, including spikes](docs/adr/0011-delay-new-crate-releases.md): `cargo add`/`cargo remove` only; never hand-edit `Cargo.toml`. Exceptions require Daniel's explicit approval.
