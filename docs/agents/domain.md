# Domain Docs

How engineering agents read this repo's domain documentation. Single-context repo: one root glossary and one ADR folder.

## Before designing, read these

1. The assigned slice and [#76](https://github.com/stibbons-ai/hex/issues/76), the V1 plan.
2. [`GLOSSARY.md`](../../GLOSSARY.md): the vocabulary.
3. [`docs/adr/`](../adr/): the records that touch your area (below).
4. [`README.md#development`](../../README.md#development): design and testing rules.

## Use the glossary's vocabulary

Name domain concepts as `GLOSSARY.md` defines them (issue titles, proposals, hypotheses, test names). Don't drift to a synonym under `_Avoid_`. A concept the glossary lacks is either invented language (reconsider) or a gap (note it for `/domain-modeling`).

## Which decisions bind

ADRs 0001 to 0009 predate the V1 Rust plan ([#76](https://github.com/stibbons-ai/hex/issues/76)). This guide does not supersede any decision.

| ADR | Reading |
| --- | --- |
| [0001](../adr/0001-sync-moves-documents-out-of-the-server.md) | Binding. hex-sync is local and additive: remove a source only after a byte-identical Archive copy exists; never overwrite or delete in the Archive. Its 0007 amendment is withdrawn. |
| [0002](../adr/0002-mastra-on-bun-effect-inside-steps.md), [0003](../adr/0003-dependency-versions-only-in-the-root-catalog.md), [0004](../adr/0004-orpc-api-instead-of-mastra-routes.md) | Records of the retired TypeScript workspace's runtime, Bun catalog and API. ADR 0004 supersedes ADR 0002 in part by replacing Mastra's routes with oRPC. None are Rust requirements. |
| [0005](../adr/0005-container-binds-all-interfaces-publish-on-loopback.md), [0008](../adr/0008-production-runs-under-compose-on-the-mac.md) | Superseded by 0011. The Intake reports mentioned in 0008 are historical and no longer sent. V1 sends Failure reports only for actionable terminal failures. |
| [0006](../adr/0006-production-in-a-proxmox-lxc-tofu-and-one-deploy-script.md), [0007](../adr/0007-hex-sync-pulls-the-outbox-over-ssh.md) | Superseded by 0008. |
| [0009](../adr/0009-hex-reaches-herdr-core-over-ssh-through-a-gate.md) | Preserve the Herdr gate's fixed command set. V1 has no Herdr capability (0011). |
| [0010](../adr/0010-v1-composes-services-explicitly-without-shaku.md) | Binding for V1. Compose services with plain constructors in Server; no DI container, no DI bounds in inner layers. |
| [0011](../adr/0011-v1-runs-as-a-seatbelt-confined-launchd-agent.md) | Binding for V1 deployment. A launchd agent started through `sandbox-exec` with the repository's Seatbelt profile; every new access is a named profile rule, never the home folder or an unconfined fallback. |
| [0012](../adr/0012-delay-new-crate-releases.md) | Binding for every Cargo workspace, including spikes. Delay new crates.io releases by seven days. |
| [0013](../adr/0013-checkpoint-assistant-work-in-sqlite.md) | Binding for the V1 assistant. Checkpoint the loop in hex's own SQLite rows, without a workflow engine. Effect owners deduplicate tool effects by `ToolCallId`. |

## Flag ADR conflicts

If your output contradicts an ADR, say so by number instead of silently overriding:

> _Contradicts ADR-0001 (additive sync), but worth reopening because…_

Record a consequential change in a new numbered ADR: rationale, trade-offs, consequences, links. Edit an existing ADR only to update its status line and link ADRs that supersede or amend it.
