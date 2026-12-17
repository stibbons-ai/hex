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

Requires Rust 1.88 or later. Write a config, for example `~/.config/hex/sync.toml` (paths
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

## More

- [eval/README.md](eval/README.md): the public synthetic eval fixtures (data only, no runnable eval).
- [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES): dependency licences.
- The retired TypeScript workspace (server, Intake, chat channels, evals) is kept in the signed
  tag [`archive/typescript-v1`](https://github.com/stibbons-ai/hex/tree/archive/typescript-v1)
  (commit `ccdb6f2`).
