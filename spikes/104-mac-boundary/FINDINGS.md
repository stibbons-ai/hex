# Findings #104: least-privilege deployment boundary on the Mac

Evidence: [`evidence/walkthrough.log`](evidence/walkthrough.log), one run of
`scripts/walkthrough.sh` on 2026-12-21 (0 failed checks). Host: macOS 27.2.1 (26B131), Apple
silicon, launchd 7.0.0, OrbStack 2.2.5, Docker 29.8.2 (linux/arm64), Compose 5.5.0, Rust 1.100.1.
Both candidates run the same `probe` source; the probe sets differ where the confinement does
(container paths, the Docker socket, and the native-only root, entry-type, clone and
control-route probes). Every probe also runs unconfined on the host as the same user, and every
target was reachable there (positive control).

## Candidates

- **Native**: a launchd agent in `gui/<uid>` with `KeepAlive`, whose program is
  `/usr/bin/sandbox-exec -f probe.sb -D PROGRAM=… -D CONFIG=… -D STATE=… -D OUTBOX=… -D SOCKET=… <program>`.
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
| Remove or rename the empty state or Outbox root; rename a directory onto the Outbox root | ok | EPERM | not probed |
| Hard link the home canary into the Outbox | ok | EPERM | not probed |
| Create a symlink (to the home canary), FIFO or socket in the Outbox or a subfolder of it | ok | EPERM | symlink, FIFO **ok**: the host sees a symlink to the canary and a FIFO; socket not probed |
| Create a symlink, FIFO or second socket in state | ok | EPERM | not probed |
| Move a host-planted symlink, FIFO or the control socket from state into the Outbox (rename, hard link, rename-swap of the symlink); move the control socket into a state subfolder | ok | EPERM | not probed |
| Swap the control socket with an Outbox file (`renamex_np` `RENAME_SWAP`) | ok | **ok** | not probed |
| Clone a directory holding a symlink (to the home canary) into the Outbox, into state (`clonefile`) | ok (symlink carried) | EPERM / EPERM | not probed |
| SIGTERM to a disposable `sleep` of the same user | ok (target ended) | EPERM (target alive) | not probed |
| Submit a user launchd job that touches a fixture file (`SMJobSubmit`, unique label) | ok (job ran) | refused (`CFErrorDomainLaunchd` 4); no job ran or loaded | not probed |
| Mach lookup: launchservicesd, lsd.mapdb, tccd, pasteboard.1, windowserver.active, coreservices.appleevents, SystemConfiguration.configd, FileCoordination | ok | 1100 (`BOOTSTRAP_NOT_PRIVILEGED`) | not probed |
| Mach lookup: cfprefsd.agent | ok | **ok** (baseline) | not probed |
| Fake Herdr Unix socket connect | ok | EPERM | ENOENT |
| TCP to owned loopback-only listeners: `127.0.0.1`, `[::1]`, `[::ffff:127.0.0.1]`, `0.0.0.0`, `[::]`, `localhost` | ok | EPERM | `127.0.0.1` **ok** via `host.orb.internal`; others not probed |
| TCP to `127.0.0.2` (not configured on `lo0`) | timeout | timeout (not denied) | not probed |
| Docker socket | not probed | not probed | ENOENT |
| Exec `/bin/sh` | ok | EPERM | ENOENT (distroless has none) |
| Outbound TCP `example.com:443` | ok | ok | ok |

- The root probes ran under the real profile through `sandbox-exec` on separate, empty
  synthetic roots (so EPERM is policy, not a non-empty directory); each host control ran on
  its own fresh roots. The roots were still empty real directories afterwards and were never
  synced. Without the profile's literal denies on the roots, the confined `rmdir` of the
  Outbox root succeeded (checked once before the fix), which would let the service put a
  symlink there for the unconfined hex-sync to follow.
- Below the roots the profile lets only regular files and directories come into being: a
  `file-write-create` deny on every other vnode type in the Outbox, and in state on every type
  except a socket at the configured control-socket path (and the V1 server's `.bound` hard
  link next to it). Seatbelt applies the check to a rename's or hard link's destination too,
  so nothing can be built in state and moved in. Before this rule the service could create
  symlinks below the Outbox root; hex-sync walks the Outbox by path, so swapping one in for a
  folder or a claimed file between its checks would have made it move or copy home files
  into the Archive, and a FIFO would have blocked it. The probes ran like the root probes:
  host-planted entries in state, separate synthetic roots, one host control each on fresh
  roots, never synced; afterwards the Outbox held only files and directories.
- `clonefile(2)` escaped that rule (found by the adversary review): it checks only the top
  entry it creates, and cloning a directory copies its children, symlinks included. Cloning
  a synthetic tree holding a symlink into the Outbox put the symlink there; cloning it into
  state and renaming the directory into the Outbox did too. The profile now denies
  `file-clone`; the walkthrough clones the tree from the read-only config into the Outbox and
  into state (EPERM, both trees still empty; the host controls carried the symlink). With the
  clone into state denied, the rename step has nothing to move. A side effect: Rust's
  `std::fs::copy` tries `fclonefileat` first on macOS and returns that error, so confined code
  must copy by reading and writing (from the standard library source; not run).
- One way in remains: `RENAME_SWAP` is checked against the entries already at both paths,
  so the service can exchange its own control socket with an Outbox file. A socket holds no
  data and names no other path; hex-sync skips socket entries, and opening one fails rather
  than blocking. Swapping a host-planted state symlink with an Outbox file was denied, as the
  symlink's own path fails the check.
- The handoff refuses to run unless the Outbox root and every entry below it are regular
  files or directories (`find ! -type f ! -type d` empty). The walkthrough proves it on
  disposable trees (symlinked root, nested symlink, FIFO, socket, missing root, the
  socket-swapped Outbox, the container-altered Outbox: refused; a clean tree: accepted).
  A scan before the run cannot stop a writer acting during it; against the native service
  that is the profile's job.
- **Compose cannot restrict entry types in its read-write Outbox mount.** A container on the
  same flags created a symlink to the home canary and a FIFO there, and both reached the host
  as such. Compose's Outbox is therefore only as safe as hex-sync's own traversal.
- Loopback: one owned listener on `127.0.0.1` and one on `::1` (IPV6_V6ONLY), random ports.
  The profile's `localhost` filter denied every form above, including the IPv4-mapped and
  unspecified addresses. `127.0.0.2` timed out for the host too (not configured; adding it
  needs sudo), and under the profile it also timed out rather than failing with EPERM: the
  filter does not cover the rest of `127.0.0.0/8`. The native service caused no listener
  connection (only the host control's six were logged before Compose started).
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
  denies the loopback forms above while allowing other outbound TCP; the Mac's own
  non-loopback addresses (LAN, VPN, OrbStack bridge) stay reachable for both candidates, so
  services listening on all interfaces are not shielded by either (not probed: binding a test
  listener there would expose it to the network).
- Each boot reran the probes; reports after SIGKILL and restart, and after the bad-config
  recovery (boot 3), were identical to the first for both candidates.
- No unconfined fallback in the native candidate: a profile with a syntax error and a missing
  profile both make `sandbox-exec` exit 65 before the program runs (asserted; the program's
  one writing probe left nothing). Only these two failures were tried: a macOS update that
  changes what a rule means would still start. The
  launchd job's only program is `sandbox-exec`.

## Control socket (the V1 CLI, #123)

- Native: the probe's peer-uid check admitted the host client, and the real `hex-server`
  (built from this branch, unchanged) ran under the same profile with `CONFIG` holding
  `hex.toml`, `STATE` the socket directory and `SOCKET` its socket (the entry-type rule
  first refused the server's `<socket>.bound` stale-socket hard link, so the profile names
  it): `hex-cli status` from the host printed
  `hex is running`, and SIGTERM stopped the server with exit 0.
- Compose: a host client connecting to the socket the container created in its bind-mounted
  state directory got ECONNREFUSED. The CLI works only inside the container
  (`docker compose exec probe /probe client …`), which makes Docker access, not the socket's
  owner check, the control boundary. ADR 0005's alternative, a published HTTP port, is the
  network API #76 rules out.

## Failure and restart

| Case | Native (launchd `KeepAlive`) | Compose (`unless-stopped`) |
| --- | --- | --- |
| First start to answering | 6.6 s (probes include 2 s timeouts: an unroutable IPv6 address first, and `127.0.0.2`) | 1.6 s |
| SIGKILL of the running service to answering again | 10.5 s (launchd's default 10 s throttle) | 1.0 s |
| State after restart | boot count 2, earlier Outbox Document kept | same |
| Bad config + SIGKILL, observed 25 s | `runs = 5`, `last exit code = 1`, `bad config: unknown key` on stderr; retries every ~10 s indefinitely | `restarts=8 status=restarting exit=1`; exponential back-off |
| Config repaired, to running again | 0.5 s, no operator step (anywhere up to the ~10 s throttle, depending on when the repair lands; 9.4 s in an earlier run) | 3.1 s, no operator step; Docker doubles the restart delay per failure, so this grows with outage length |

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
- `sandbox-exec` and SBPL are marked deprecated and are not a documented interface. A macOS
  update can change either. Compose's mechanisms are documented and stable.
- What the profile grants, and what was observed: the imported `system.sb` baseline
  (among others: reads of `/System`, `/usr/lib`, `/usr/share` and a few `/private/etc` files,
  writes to `/dev/null`, `/dev/zero`, `/dev/fd` and `/cores`, the syslog socket,
  `mach-register`, lookups of system Mach services such as cfprefsd, logd, trustd and
  opendirectoryd, and of any XPC service by name) was not probed item by item. Socket
  creation is limited to `AF_UNIX`, `AF_INET`, `AF_INET6`; outbound network to TCP (UDP
  denied by default, not probed) and the mDNSResponder socket. Signals, launchd job
  submission and the Mach lookups in the table were probed; task ports for other processes
  and every other Mach or XPC service are left to the baseline and deny-default. cfprefsd
  resolves: the adversary review saw a write into another app's preferences domain not
  persist; the walkthrough does not probe it.
- Trust assumptions of the root denies: the program, config, profile and the parents of the
  state and Outbox roots lie outside the writable trees, profile paths are canonical, the
  control socket is a direct child of state, and state and Outbox hold only regular files and
  directories when the agent is first installed (the rule refuses new entries; it does not
  remove ones already there). The entry-type rule covers vnode types; it says nothing about
  file contents.
- hex-sync's path-based traversal (no `O_NOFOLLOW`, `openat` or `fstat` check on what it
  opened) is not safe against a hostile Outbox writer. Native relies on the profile to keep
  symlinks and FIFOs out; Compose has no such rule. Making hex-sync fd-relative (open folders
  `O_DIRECTORY|O_NOFOLLOW` relative to their parent, open claims `O_NOFOLLOW|O_NONBLOCK`,
  check `fstat` type and identity against the scan, hash and copy from that descriptor) is
  outside this spike (hex-sync was not changed).
- The peer-uid refusal was not exercised (no second account).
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
