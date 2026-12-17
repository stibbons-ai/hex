# Composition spike (#79)

Not production code. Compares explicit composition with Shaku 0.6.4 for V1's ownership rules;
the decision and its evidence are in
[ADR 0010](../../docs/adr/0010-v1-composes-services-explicitly-without-shaku.md).

- `inner/`: Domain and Application, std only. One use case, `ResolveFilingMonth`, files a
  Document by its Document date or, when none is printed, by its received date in the
  configured time zone, and records that fallback.
- `roots/`: adapters (`adapters.rs`), the awaited startup (`startup.rs`), the explicit root
  (`explicit.rs`) and the Shaku root (`shaku_root.rs`); `tests/` drives both roots.
- `probes/`: each feature turns one line of a compiling control into a variant Shaku rejects;
  `tests/compile.rs` checks the error code and message of each.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo run --locked -- <explicit|shaku> fixtures/utc-plus-1.toml /tmp/fallback.log \
  fixtures/invoice.txt@1796081400 fixtures/undated.txt@1796081400 \
  fixtures/impossible-date.txt@1796081400 fixtures/scan.bin@1796081400
```

The run prints, for either root, and appends `undated.txt 2026-12` to the fallback log:

```text
invoice.txt -> 2026-11 (document date)
undated.txt -> 2026-12 (received date)
impossible-date.txt failed: date extraction failed
scan.bin failed: date extraction failed
```
