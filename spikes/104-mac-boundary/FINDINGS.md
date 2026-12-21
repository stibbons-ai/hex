# Findings #104: least-privilege deployment boundary on the Mac

Evidence: [`evidence/walkthrough.log`](evidence/walkthrough.log), one run of
`scripts/walkthrough.sh` on 2026-12-21 (0 failed checks). Host: macOS 27.2.1 (26B131), Apple
silicon, launchd 7.0.0, OrbStack 2.2.5, Docker 29.8.2 (linux/arm64), Compose 5.5.0, Rust 1.100.1.
Both candidates run the same `probe` source with the same probe set; the walkthrough first runs
that set unconfined on the host as the same user, and every target was reachable there
(positive control).

## Candidates

- **Native**: a launchd agent in `gui/<uid>` with `KeepAlive`, whose program is
  `/usr/bin/sandbox-exec -f probe.sb -D PROGRAM=… -D CONFIG=… -D STATE=… -D OUTBOX=… <program>`.
  Confinement is the Seatbelt profile ([`native/probe.sb`](native/probe.sb)), enforced by the
  kernel for the process and anything it could start.
- **Compose**: one service on OrbStack, distroless nonroot (uid 65532), `read_only`,
  `cap_drop: [ALL]`, `no-new-privileges`, `init`, `restart: unless-stopped`; config directory
  mounted read-only, state and Outbox read-write ([`compose/compose.yaml`](compose/compose.yaml)).
  Confinement is the container's mount and network namespace.

## Access from the confined service

| Probe | Host control | Native | Compose |
| --- | --- | --- | --- |
| Read config | ok | ok | ok |
| Write config (open existing / create in dir) | ok | EPERM / EPERM | EROFS / EROFS |
| Create in state, in Outbox | ok | ok | ok |
| Archive: read, list, open for write, create | ok | EPERM (all four) | ENOENT (not mounted; open-for-write not probed) |
| Home canary read, list `~` | ok | EPERM | ENOENT |
| Fake Herdr Unix socket connect | ok | EPERM | ENOENT |
| TCP to a 127.0.0.1-only host listener | ok | EPERM | **ok** (via `host.orb.internal`) |
| Docker socket | not probed | not probed | ENOENT |
| Exec `/bin/sh` | ok | EPERM | ENOENT (distroless has none) |
| Outbound TCP `example.com:443` | ok | ok | ok |

- Native denials are OS denials (EPERM) on paths that exist; Compose denials are absence.
  A control container with the Archive mounted read and created files there, so Compose's
  Archive protection is exactly its mount list.
- The fake Herdr socket saw exactly one connection before the controls: the host's. With its
  directory bind-mounted, the socket file is visible in a container but `connect` is refused
  (ECONNREFUSED), consistent with [ADR 0009](../../docs/adr/0009-hex-reaches-herdr-core-over-ssh-through-a-gate.md)'s OrbStack note.
- **Compose cannot keep the service off the Mac's loopback services.** `host.orb.internal`
  reached the 127.0.0.1-only listener on every boot. Anything on the Mac that trusts loopback
  (Remote Login's sshd if enabled, development servers) is reachable from the container. A
  Docker `internal` network would also cut the mail and chat egress V1 needs. The profile
  denies loopback while allowing other outbound TCP.
- Each boot reran the probes; reports after SIGKILL and restart were identical to the first
  for both candidates.
- No unconfined fallback in the native candidate: a profile with a syntax error and a missing
  profile both make `sandbox-exec` exit 65 before the program runs (no state written). The
  launchd job's only program is `sandbox-exec`.

## Control socket (the V1 CLI, #123)

- Native: the probe's peer-uid check admitted the host client, and the real `hex-server`
  (built from this branch, unchanged) ran under the same profile with `CONFIG` holding
  `hex.toml` and `STATE` the socket directory: `hex-cli status` from the host printed
  `hex is running`, and SIGTERM stopped the server with exit 0.
- Compose: a host client connecting to the socket the container created in its bind-mounted
  state directory got ECONNREFUSED. The CLI works only inside the container
  (`docker compose exec probe /probe client …`), which makes Docker access, not the socket's
  owner check, the control boundary. ADR 0005's alternative, a published HTTP port, is the
  network API #76 rules out.

## Failure and restart

| Case | Native (launchd `KeepAlive`) | Compose (`unless-stopped`) |
| --- | --- | --- |
| First start to answering | 6.2 s (probes include up to 3 s for an unroutable IPv6 address first) | 0.8 s |
| SIGKILL of the running service to answering again | 10.3 s (launchd's default 10 s throttle) | 0.7 s |
| State after restart | boot count 2, earlier Outbox Document kept | same |
| Bad config + SIGKILL, observed 25 s | `state = spawn scheduled`, `runs = 5`, `last exit code = 1`, a `bad config: unknown key` line per attempt; retries every ~10 s indefinitely | `restarts=8 status=restarting exit=1`; exponential back-off |
| Config repaired, to running again | 9.2 s, no operator step | 1.9 s, no operator step; Docker doubles the restart delay per failure, so this grows with outage length |

Compose mounts the config directory, not the file: a file bind mount keeps the old inode when
the file is replaced by rename, so a repaired config would not be seen.

## Outbox handoff

The real host `hex-sync` (from this branch, `min_age_secs = 0`) moved all six Documents (three
per candidate) into the temporary Archive. Every Archive copy is byte-identical to the bytes
the service recorded in its state; the second candidate's same-named files landed as
`probe-boot-N (1).pdf` (ADR 0001 collision rule); both Outboxes were left without Documents;
the pre-existing Archive Document was unchanged. Files the container wrote appear on the host
as `daniel:staff -rw-r--r--`, so hex-sync handles both the same way. OrbStack maps container
writes to the host user regardless of the container uid: host file modes do not confine the
container, only its mounts do.

## Limits (not shown by this spike)

- Persistence across login or reboot: neither candidate was installed (plist outside
  `~/Library/LaunchAgents`; no `orb restart` or reboot). Both run only in a logged-in session:
  a `gui/<uid>` agent, and OrbStack started at login.
- `sandbox-exec` and SBPL are marked deprecated and are not a documented interface; the profile
  imports Apple's `system.sb`, which allows a set of system Mach services (cfprefsd, logd,
  trustd, runningboard and others) that were not probed individually. A macOS update can change
  either. Compose's mechanisms are documented and stable.
- Seatbelt confines the service, not the user: other processes of the same user can still
  signal it, read its state and replace its binary or profile. The same holds for the Compose
  stack's files and for anyone with Docker access.
- Under the profile the resolver returned IPv6 first on this IPv4-only host (the
  `networkd` settings file is denied), so a client must try every address (the probe does);
  hex's mail and chat clients must not stop at the first one.
- Profile paths must be canonical (`/private/tmp`, not `/tmp`): a symlinked path is denied.
- Only the probe's synthetic workload and the status-only `hex-server` ran confined. Later V1
  dependencies (SQLite in state, TLS for IMAP/SMTP/Slack, a model client) can need further
  profile rules; each one widens the profile and must be named.
- Herdr was never contacted; the fake socket stands in for it. No real SSH or other control
  attempt was made.
