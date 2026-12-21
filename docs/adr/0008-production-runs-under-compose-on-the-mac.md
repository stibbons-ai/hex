# Production runs under docker compose on Daniel's Mac

Supersedes [ADR 0006](0006-production-in-a-proxmox-lxc-tofu-and-one-deploy-script.md) and [ADR 0007](0007-hex-sync-pulls-the-outbox-over-ssh.md). hex is going to control Daniel's coding agents from Slack, and those agents run under herdr-core on his Mac Studio, whose API is a unix socket on that Mac ([ADR 0009](0009-hex-reaches-herdr-core-over-ssh-through-a-gate.md)). hex's only production deployment is therefore the existing `compose.yaml` stack on that Mac under OrbStack: the locally built arm64 image, the `hex-data` volume and the Outbox bind-mounted from a host folder, with the port published on loopback as [ADR 0005](0005-container-binds-all-interfaces-publish-on-loopback.md) decided. The server, the Outbox, hex-sync, Proton Drive and herdr-core all live on one machine.

Superseded: production runs as a launchd agent confined by a Seatbelt profile ([ADR 0011](0011-v1-runs-as-a-seatbelt-confined-launchd-agent.md)).

## Considered Options

- The Proxmox LXC of ADR 0006: reaches herdr-core only over SSH across the LAN into the Mac, and needs ADR 0007's Outbox pull, since the Outbox sits on another machine than the Archive.
- A Linux VM under Lume on the Mac: Lume starts VMs but doesn't supervise them, so ADR 0006's systemd deployment would be rebuilt inside a VM with a launchd job to keep it running; the Outbox would cross a virtiofs share, where hex-sync's no-replace renames and device/inode checks are unproven; Lume sends telemetry by default. OrbStack already runs hex's image in a lightweight Linux VM.
- `bun` as a launchd agent directly on the Mac: hex would run with Daniel's full user rights over his home folder, where the container only sees its data volume and the Outbox.

## Consequences

- ADR 0001 holds again unamended: hex-sync reads the Outbox locally (the host folder `compose.yaml` bind-mounts), with no `pull` source and no `hexsync` user anywhere.
- hex runs only while the Mac is on, awake and logged in, since OrbStack is started at login. Mail waits in the mailbox until hex is back; an Intake run cut off by a stop resumes at the next start (README, Run).
- Chat needs no inbound exposure from anywhere: Slack's socket mode connects out from the container.
- Proxmox backups no longer cover the state: `mastra.db` and `observability.duckdb` sit in the `hex_hex-data` volume inside OrbStack, which no backup covers yet.
- `compose.yaml` becomes the production path as well as the development and CI one: it still needs a restart policy and a mounted config file (`HEX_CONFIG`) before chat, Intake reports, Forwarding and the mailbox watcher run in production.
- One instance only, as before: a second hex anywhere else would poll the same mailbox again.
