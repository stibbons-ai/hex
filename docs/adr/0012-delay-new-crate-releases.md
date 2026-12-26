# Delay new crate releases by seven days

For every Hex workspace, including spikes, use `cargo add crate@X.Y.Z` or `cargo remove`, never hand-edit `Cargo.toml`. A new or changed direct crates.io declaration must use the highest stable, non-yanked release published at least seven days ago as its plain `X.Y.Z` minimum, not an exact pin. Leave unchanged declarations alone. If the newest eligible release needs a newer Rust compiler, raise that conflict rather than silently selecting an older release.

## Considered options

Immediate adoption gives faster fixes but leaves less time for maintainers to discover and yank compromised releases. A delay reduces exposure without proving a crate safe. [Cargo's resolver](https://doc.rust-lang.org/cargo/reference/resolver.html#publish-age) delays new resolutions but accepts already locked versions. Checking only direct dependencies would miss transitive updates.

## Consequences

Before compilation CI checks the age of every tracked crates.io lock entry on PRs and pushes. Only PRs check changed declarations against the latest eligible release at check time. A PR rerun can therefore require a newer minimum, but merging does not repeat that moving check. Hosted CI compares the merge result with the base; the trusted gate compares the approved head with its merge base. Missing registry evidence blocks builds. CI checks the result, not the command used. Run `bun .github/dependencies/policy.mjs "$(git merge-base origin/main HEAD)"` locally from the root; omit the base for locks alone.

Exceptions, including urgent security fixes, require Daniel's explicit approval and a reviewed, version-specific change to `.github/dependencies/policy.mjs`. With self-hosted checks enabled, merge that change into `main` before submitting the dependency bump: the trusted gate runs the base branch's policy.

[Renovate](https://github.com/apps/renovate) needs repository access to propose eligible Cargo updates on Mondays. Existing exact pins require manual updates to plain minima. Its PRs run [hosted](../../.github/self-hosted/README.md), never on the trusted VMs. Review compatibility and update [licence notices](../../README.md#licences) before merging; no automerge.
