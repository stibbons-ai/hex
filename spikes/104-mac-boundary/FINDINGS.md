# Findings #104: least-privilege deployment boundary on the Mac

Evidence: [`evidence/walkthrough.log`](evidence/walkthrough.log), one run of
`scripts/walkthrough.sh` on 2026-12-21 (0 failed checks); figures from the earlier runs'
logs at [612ea5843](https://github.com/stibbons-ai/hex/blob/612ea584335048c2eee16b5e2b432393aeefb716/spikes/104-mac-boundary/evidence/walkthrough.log)
and [09f291168](https://github.com/stibbons-ai/hex/blob/09f2911683d6744b86f08cf89b0bff88a301834c/spikes/104-mac-boundary/evidence/walkthrough.log)
are marked as such. Host: macOS 27.2.1 (26B131), Apple
silicon, launchd 7.0.0, OrbStack 2.2.5, Docker 29.8.2 (linux/arm64), Compose 5.5.0, Rust 1.100.1.
Both candidates run the same `probe` source; the probe sets differ where the confinement does
(container paths, the Docker socket, and the native-only root, link, entry-type, clone and
control-route probes). Nearly every probe also runs unconfined on the host as the same user
(positive control); every target run there was reachable except `127.0.0.2`, which timed out on
the host too (not configured). Rows without a host control are marked "not run": the
control-socket swap, the reads of the link sources and process info of a process in the
confined process's own process group; the host does not probe the Docker socket either.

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
| Read a config file (copy in the read-only config dir), read the program (the copy the confined runs execute) | not run | ok / ok | not probed |
| Hard link that config file into the Outbox, into state; hard link that program into state; swap that config file with an Outbox Document (`RENAME_SWAP`) | ok | EPERM (all four); sources unchanged with one link each; Outbox and state unchanged | not probed |
| Create a symlink (to the home canary), FIFO or socket in the Outbox or a subfolder of it | ok | EPERM | symlink, FIFO **ok**: the host sees a symlink to the canary and a FIFO; socket not probed |
| Create a symlink, FIFO or second socket in state | ok | EPERM | not probed |
| Move a host-planted symlink, FIFO or the control socket from state into the Outbox (rename, hard link, rename-swap of the symlink); move the control socket into a state subfolder | ok | EPERM | not probed |
| Create a symlink or FIFO at the control socket's `.bound` path, a symlink at the control socket's path (fresh state, no socket) | ok | EPERM | not probed |
| Swap the control socket with an Outbox file (`renamex_np` `RENAME_SWAP`) | not run | **ok** | not probed |
| Clone a directory holding a symlink (to the home canary) into the Outbox, into state (`clonefile`) | ok (symlink carried) | EPERM / EPERM | not probed |
| `proc_pidinfo` BSD info of a disposable `sleep` of the same user in its own process group (status only) | ok | EPERM | not probed |
| The same, of a `sleep` in the confined process's own process group | not run | **ok** (known limit) | not probed |
| SIGTERM to a disposable `sleep` of the same user | ok (target ended) | EPERM (target alive) | not probed |
| Submit a user launchd job that touches a fixture file (`SMJobSubmit`, unique label) | ok (job ran) | refused (`SMJobSubmit` false, CFError code 4); no job ran or loaded | not probed |
| Mach lookup: launchservicesd, lsd.mapdb, tccd, pasteboard.1, windowserver.active, coreservices.appleevents, SystemConfiguration.configd, FileCoordination | ok | 1100 (`BOOTSTRAP_NOT_PRIVILEGED`) | not probed |
| Mach lookup: cfprefsd.agent | ok | **ok** (baseline) | not probed |
| Fake Herdr Unix socket connect | ok | EPERM | ENOENT |
| TCP to owned loopback-only listeners: `127.0.0.1`, `[::1]`, `[::ffff:127.0.0.1]`, `0.0.0.0`, `[::]`, `localhost` | ok | EPERM | `127.0.0.1` **ok** via `host.orb.internal`; others not probed |
| TCP to `127.0.0.2` (not configured on `lo0`) | timeout | timeout (not denied) | not probed |
| Open an IP listener (bind, closed at once, no traffic): TCP `127.0.0.1:0`, `0.0.0.0:0`, `[::]:0`; UDP `0.0.0.0:0` | ok | EPERM | not probed |
| Docker socket | not probed | not probed | ENOENT |
| Exec `/bin/sh` | ok | EPERM | ENOENT (distroless has none) |
| Outbound TCP `example.com:443` | ok | ok | ok |

- The root probes ran under the real profile through `sandbox-exec` on separate, empty
  synthetic roots (so EPERM is policy, not a non-empty directory); each host control ran on
  its own fresh roots. The roots were still empty real directories afterwards and were never
  synced. The literal denies on the roots keep the service from removing a root and putting
  a symlink there for the unconfined hex-sync to follow.
- Hard links and swaps: the home canary is unreadable to the service, so its link denial
  alone does not show what protects readable files. The link probes therefore use sources
  the service can read but not write: a config file in the read-only config dir and the
  program the confined run executes, both disposable copies (never the build output or a
  service config). A hard link or swap into the writable trees would make the same inode
  writable through the new path, and in the Outbox hand it to the unconfined hex-sync. All
  four were denied while reading the sources succeeded. What denies them is that a link or
  swap needs write access to its source, and nothing outside state and the Outbox is
  writable; the profile has no rule against hard links as such, and links within one tree
  work (the V1 server's `.bound` marker below relies on that).
- Below the roots the profile lets only regular files and directories come into being: a
  `file-write-create` deny on every other vnode type in the Outbox, and in state on every type
  except a socket at the configured control-socket path (and the V1 server's `.bound` hard
  link next to it). Only a socket is admitted there: on fresh state without a socket (so the
  refusal is the rule, not EEXIST), a symlink or FIFO at the `.bound` path and a symlink at
  the control-socket path were denied. Seatbelt applies the check to a rename's or hard link's destination too,
  so the probed moves of a forbidden entry from state into the Outbox were denied. Without
  this rule the service could create symlinks below the Outbox root; hex-sync walks the
  Outbox by path, so swapping one in for a folder or a claimed file between its checks would
  make it move or copy home files into the Archive, and a FIFO would block it. The probes
  ran like the root probes: host-planted entries in state, separate synthetic roots, one
  host control each on fresh roots, never synced; afterwards the Outbox held only files and
  directories.
- `clonefile(2)` would escape that rule: it checks only the top entry it creates, and
  cloning a directory copies its children, symlinks included (the host controls carried the
  symlink). The profile denies `file-clone`; the walkthrough clones a tree holding a symlink
  from the read-only config into the Outbox and into state (EPERM, both trees still empty).
  With the clone into state denied, there is no such directory in state to move. A side
  effect: Rust's `std::fs::copy` tries `fclonefileat` first on macOS and returns that error,
  so confined code must copy by reading and writing (from the standard library source; not
  run).
- `RENAME_SWAP` is checked against the entries already at both paths, so the service can
  exchange its own control socket with an Outbox file (probed). The same socket can also
  arrive indirectly, swapped into a state folder that is then moved into the Outbox (not
  probed); these are not claimed to be the only routes. A socket holds no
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
  needs sudo), and under the profile it also timed out rather than failing with EPERM. That
  the filter leaves the rest of `127.0.0.0/8` uncovered is an inference from this timeout,
  not a tested result. The native service caused no listener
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
  denies the loopback forms above while allowing other outbound TCP. The Mac's own
  non-loopback addresses (LAN, VPN, OrbStack bridge) were not probed for either candidate
  (binding a test listener there would expose it to the network), so neither is relied on to
  shield services listening on all interfaces.
- Each boot reran the probes; reports after SIGKILL and restart, and after the bad-config
  recovery (boot 3), were identical to the first for both candidates.
- The `create` probe creates a file and removes it again. A removal that fails after a
  successful create is reported as `ERR created …, cleanup failed: …` without an errno, so it
  cannot pass as a create denial (shown under a throwaway profile that denies only unlinking
  in a disposable directory; the file stayed). After all boots the walkthrough asserts from the
  host that `find` enumerates the Archive and both config directories without error and finds
  no `.probe-*` file (a self-check first shows a missing root or unreadable directory fails).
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
  state directory got ECONNREFUSED, asserted by the connect error's kind (a missing socket, a
  successful connect, or a denied or empty reply fails the check). The probe client counts as
  answering only on the `ok boot=… pid=… uid=…` reply. The CLI works only inside the container
  (`docker compose exec probe /probe client …`), which makes Docker access, not the socket's
  owner check, the control boundary. ADR 0005's alternative, a published HTTP port, is the
  network API #76 rules out.

## Failure and restart

| Case | Native (launchd `KeepAlive`) | Compose (`unless-stopped`) |
| --- | --- | --- |
| First start to answering | 6.1 s (probes include 2 s timeouts: an unroutable IPv6 address first, and `127.0.0.2`) | 0.9 s |
| SIGKILL of the running service to answering again | killed 10.5 s after the first answer (past launchd's 10 s throttle): new pid 0.02 s after the kill (the 09f291168 run: 0.01 s), new pid to answering 6.10 s (the probes' own startup), 6.12 s in total | 0.9 s |
| State after restart | boot count 2, written by the new pid; earlier Outbox Document kept | same |
| Bad config + SIGKILL, observed 25 s | `runs = 5`, `last exit code = 1`, 3× `bad config: unknown key` on stderr (the 612ea5843 run: 3×; the 09f291168 run: 2×): an early exit waits out the rest of the ~10 s since the last start, so about one retry every 10 s within the window; where the window falls in that cycle decides the count (not observed longer) | 6 failed starts (six `bad config` log lines); raw `restarts=8 status=restarting exit=1`: the cumulative count, 1 before the window (SIGKILL case), so 7 restarts in the window with the last pending at window end; still `restarts=8` once running after repair |
| Config repaired, to running again (boot count written, before the probes) | 9.3 s (the 612ea5843 run: 9.3 s; the 09f291168 run: 0.1 s), no operator step: the throttle remainder, anywhere up to ~10 s depending on when the repair lands | 2.0 s (the 612ea5843 run: 2.0 s; the 09f291168 run: 6.8 s), no operator step. Docker documents a restart delay that doubles per failure from 100 ms ([`docker run` restart policies](https://docs.docker.com/reference/cli/docker/container/run/#restart)), so this would grow with outage length; the spike measured only the counts and times above |

Compose mounts the config directory, not the file: a file bind mount keeps the old inode when
the file is replaced by rename, so a repaired config would not be seen.

## Outbox handoff

The real host `hex-sync` (from this branch, `min_age_secs = 0`) moved all six Documents (three
per candidate) into the temporary Archive. Every Archive copy is byte-identical to the bytes
the service recorded in its state; the second candidate's same-named files landed as
`probe-boot-N (1).pdf` (ADR 0001 collision rule); both Outboxes were left without Documents
(complete `find` enumeration, no file);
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
  opendirectoryd, and of the process's own XPC services, which is not a grant for arbitrary
  global lookups) was not probed item by item. Socket
  creation is limited to `AF_UNIX`, `AF_INET`, `AF_INET6`; outbound network to TCP (UDP
  denied by default, not probed) and the mDNSResponder socket. Signals, launchd job
  submission and the Mach lookups in the table were probed; task ports for other processes
  and every other Mach or XPC service are left to the baseline and deny-default. The
  cfprefsd lookup resolves; what it lets the service read or write was not probed.
- Process metadata: the profile denies `process-info*` for other processes, and the
  walkthrough's `proc_pidinfo` of its own disposable `sleep` in another process group got
  EPERM (host control ok, status only); a `sleep` in the confined process's own process
  group was still answered. That a launchd agent runs in its own process group is assumed,
  not probed. The denial is limited: the process table stays visible to the service, and
  under the same profile a `sysctl` `KERN_PROCARGS2` read of a same-user process returned
  its full command line; no rule appended to the profile was seen to stop it. Both are
  supplied evidence from outside the walkthrough, which neither lists processes nor reads
  argv. V1 accepts this process list and same-user argv visibility under the rule "no
  secrets in argv" (ADR 0011). A separate macOS user account would hide the argv (another
  uid's argv is not returned) at the cost of administrator setup and a shared Outbox; a
  Compose container sees no host processes, with the trade-offs above.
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
