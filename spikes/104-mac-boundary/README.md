# Spike #104: least-privilege deployment boundary on the Mac

Compares two ways to confine one hex service on Daniel's Mac for
[#104](https://github.com/stibbons-ai/hex/issues/104) under [#76](https://github.com/stibbons-ai/hex/issues/76):
a launchd agent that starts the service through `sandbox-exec` with a Seatbelt profile
(native), and a Compose service on OrbStack (container). Findings and the comparison are in
[FINDINGS.md](FINDINGS.md); the decision is [ADR 0011](../../docs/adr/0011-v1-runs-as-a-seatbelt-confined-launchd-agent.md).
An experiment: nothing here installs or runs a hex deployment.

## Layout

| Path | Role |
| --- | --- |
| `src/main.rs` | `probe`, a synthetic workload (std only). `serve` behaves like the service: validates its config (an unknown key fails startup), bumps a persistent boot count in its state, writes one Document into the Outbox through a `.partial` rename, runs its configured access probes, then answers on a control socket that admits only its own uid. `check` runs only the probes. |
| `native/probe.sb` | The Seatbelt profile: deny by default on top of Apple's `system.sb`; read the program and the config directory; read and write inside state and Outbox but never their root directories; below them only regular files and directories, plus the control socket (and its `.bound` marker) at the `SOCKET` path; no hard link or swap of a file from outside those trees (it needs write access to the source); no `clonefile`; no metadata of other processes (argv stays readable, see FINDINGS); Unix and IP sockets only; bind the control socket in state; outbound TCP except to loopback; name resolution through mDNSResponder. |
| `compose/Dockerfile`, `compose/compose.yaml` | The same probe source for linux/arm64 on distroless (nonroot), digests pinned; `read_only`, `cap_drop: [ALL]`, `no-new-privileges`, `init`, `restart: unless-stopped`; config mounted read-only, state and Outbox read-write. |
| `scripts/walkthrough.sh` | The runnable comparison. Writes its observations to `evidence/walkthrough.log` (home folder shown as `~`). |
| `scripts/listener.py` | Harmless stand-ins: a Unix socket playing Herdr and a TCP listener on 127.0.0.1 playing any loopback-only host service. They count connections and read nothing. |

## Run

Requires macOS on Apple silicon, Rust 1.100.1, Python 3, and OrbStack running (Docker 29 and
Compose 5 were used). From the repository root:

```sh
spikes/104-mac-boundary/scripts/walkthrough.sh   # about 2 minutes; exit code = failed checks
(cd spikes/104-mac-boundary && cargo test --locked --offline)   # socket-client regression tests
```

It creates `~/.hex-spike-104-<id>/` (fixtures, a synthetic Archive, a fake Herdr socket) and a
canary file `~/.hex-spike-104-<id>-canary`, loads the launchd job `ai.stibbons.hex-spike-104.<id>`
into `gui/<uid>` from a plist inside the fixture (never `~/Library/LaunchAgents`), and starts the
Compose project `hex-spike-104-<id>`. On exit, also on failure, it boots the job out, removes the
project and its network, and deletes the fixtures. The image `hex-spike-104-probe:local` stays
for reruns (`docker image rm hex-spike-104-probe:local`). No sudo, no new accounts, no host or
OrbStack restart, no real data, Herdr or credentials.

Each step prints `PASS`/`FAIL` lines and the raw probe reports; a probe line reads
`<name> <op>:<target> -> ok | ERR errno=N (Kind) | ERR <message>`; the last is an error without
an errno, such as a timeout or a failed cleanup. `errno=1` (EPERM) is an OS denial, `errno=2`
(ENOENT) is a path absent from the context (not mounted), `errno=30` (EROFS) a read-only mount.
