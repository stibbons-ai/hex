# V1 runs on the Mac as a launchd agent confined by a Seatbelt profile

Supersedes [ADR 0005](0005-container-binds-all-interfaces-publish-on-loopback.md) and [ADR 0008](0008-production-runs-under-compose-on-the-mac.md). The V1 Rust service ([#76](https://github.com/stibbons-ai/hex/issues/76)) has no network API: its only inbound interface is the restricted local Unix socket the CLI uses ([#123](https://github.com/stibbons-ai/hex/pull/123)), and it needs outbound connections for mail, Slack and models. It still must not run with Daniel's full user rights ([ADR 0008](0008-production-runs-under-compose-on-the-mac.md)'s reason against a plain launchd agent). Spike [#104](https://github.com/stibbons-ai/hex/issues/104) ([`spikes/104-mac-boundary`](../../spikes/104-mac-boundary/FINDINGS.md)) ran one synthetic workload under both a Seatbelt-confined launchd agent and the Compose service on OrbStack, with real SIGKILL restarts, a bad config and the real hex-sync.

hex therefore runs on Daniel's Mac as a per-user launchd agent (`gui/<uid>`, `KeepAlive`) whose only program is `/usr/bin/sandbox-exec` with a Seatbelt profile kept in the repository, which then executes the service binary. The profile denies by default. Beyond Apple's `system.sb` baseline, which it imports (reads of system libraries and a few `/private/etc` files, the syslog socket and lookups of a set of system Mach services such as cfprefsd, logd and trustd), it allows only: executing and reading the service binary, reading the config directory, reading and writing inside the service's private state directory and the local Outbox but never writing either root directory itself (so the service cannot remove, rename or replace a root, for example with a symlink the unconfined hex-sync would follow), creating Unix and IP sockets, binding the control socket inside the state directory, outbound TCP except to loopback, and connecting to mDNSResponder for name resolution. It has no `file-link` grant (no hard links to files outside those trees) and no UDP. The service binary, its config, the profile and the parents of the state directory and Outbox lie outside the two writable trees. Every extra permission a later V1 dependency needs is added to that profile by name, never by widening it to the home folder.

## Evidence

From the spike's walkthrough (macOS 27.2.1, OrbStack 2.2.5, Docker 29.8.2; same probes for both, positive host controls first):

| | Native (launchd + Seatbelt) | Compose on OrbStack |
| --- | --- | --- |
| Config read / write | ok / EPERM | ok / EROFS |
| State, Outbox | written | written |
| Archive, home canary, fake Herdr socket | EPERM (OS denial of existing paths) | ENOENT (not mounted) |
| Remove, rename or replace the state or Outbox root; hard link a home file into the Outbox | EPERM (empty roots; host control ok) | not probed |
| Loopback-only host services: `127.0.0.1`, `::1`, `::ffff:127.0.0.1`, `0.0.0.0`, `::`, `localhost` | EPERM | `127.0.0.1` reachable via `host.orb.internal` |
| Host CLI over the service's Unix socket | works with the peer-uid check; the unchanged `hex-server` answers `hex-cli status` under the profile | refused; only `docker compose exec` reaches it |
| SIGKILL to answering again | 10.3 s (launchd throttle) | 0.6 s |
| Bad config, then repaired | retries every ~10 s; running 9.2 s after repair | exponential back-off; running 1.8 s after repair |
| Broken or missing profile | `sandbox-exec` exits 65; the service never runs | not applicable |

Both persisted state across restarts, kept identical isolation after each restart (SIGKILL and bad-config recovery), and handed their Outbox Documents to the host hex-sync, which copied them byte-identically into a temporary Archive and removed them from the Outbox.

## Considered Options

- Compose on OrbStack (ADR 0008): mounts keep the Archive and home folder out, but the container reaches every loopback-only service on the Mac through `host.orb.internal`, and blocking that with an internal network also cuts the egress V1 needs. The host cannot connect to the service's Unix socket across the VM boundary, so the CLI would need Docker access, and Docker access can mount any folder. It also adds a Linux image build and a dependency on OrbStack running.
- A plain launchd agent without a profile: Daniel's full user rights, rejected as in ADR 0008.
- A separate macOS user account: real user separation, but needs administrator setup and sudo, and hex-sync would need a shared Outbox between accounts. Not tested; open if Seatbelt is withdrawn.

## Consequences

- Supersedes ADR 0005: there is no HTTP server or published port to bind. The V1 control surface is the restricted local Unix socket, admitted by owner and peer uid, inside the profile's state directory.
- Supersedes ADR 0008: Compose is no longer the production path, and the closed [#72](https://github.com/stibbons-ai/hex/issues/72) (restart policy and config mount for `compose.yaml`) is obsolete. Its intent moves to a future installation issue: write the agent's plist into `~/Library/LaunchAgents`, pin the profile and config paths (canonical, no symlinks) and prove the agent comes back after logout, login and reboot, which the spike did not test.
- [ADR 0001](0001-sync-moves-documents-out-of-the-server.md) holds unamended: hex-sync stays a separate, unconfined launchd agent that reads the local Outbox and is the only component that writes the Archive. The profile gives the service no Archive access.
- [ADR 0009](0009-hex-reaches-herdr-core-over-ssh-through-a-gate.md)'s fixed command set stays binding, and V1 has no Herdr capability: the profile denies Herdr's socket, `hc`, `ssh` and every other program, and loopback TCP. Its SSH transport followed from the container; enabling Herdr later needs a new decision that keeps the gate's fixed command set and adds no SSH key, socket bridge or other control channel to the profile.
- Like ADR 0008, hex runs only while Daniel is logged in; a restart after a crash or bad config waits for launchd's throttle (about 10 seconds).
- `sandbox-exec` and SBPL are deprecated and undocumented. A macOS update can change or remove them; the profile has to be re-proved on each macOS major version by rerunning the spike's walkthrough or its successor. If Seatbelt stops working, the agent fails to start rather than running unconfined; the fallback is a new decision, not an unconfined agent.
- Seatbelt confines hex, not Daniel's account: other processes of the same user can still read hex's state and replace its binary or profile.
- Clients must try every resolved address: under the profile the resolver lists IPv6 first even without an IPv6 route.
- The loopback denial covers what the spike probed: `127.0.0.1`, `::1`, `::ffff:127.0.0.1`, `0.0.0.0`, `::` and `localhost`. The rest of `127.0.0.0/8` is not covered: a confined connect to `127.0.0.2` timed out, as in the host control, instead of being denied. That address is not configured on this Mac and assigning it needs an administrator; if one ever is, the profile does not keep hex away from it. The Mac's own non-loopback addresses (LAN, VPN, OrbStack bridge) are reachable like any other host, so a service listening on all interfaces, such as sshd under Remote Login, is not shielded by the profile and must authenticate. The `system.sb` Mach services, launchd job creation and signals to other processes are denied or allowed by Apple's baseline and deny-default, not by observation.
