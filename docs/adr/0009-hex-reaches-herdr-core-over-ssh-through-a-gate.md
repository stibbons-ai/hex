# hex reaches herdr-core over SSH to the Mac, through a gate that allows only a fixed set of commands

hex is going to let Daniel follow and steer his coding agents from Slack. They run in terminals of herdr-core on the Mac, whose API is only a unix socket (`~/.local/state/herdr-core/default/default.sock`); OrbStack can't bind-mount a host unix socket into a container ([orbstack/orbstack#62](https://github.com/orbstack/orbstack/issues/62)). hex therefore runs `hc` on the Mac over SSH, from its container to `host.orb.internal`, with a key of its own. On the Mac, that key's `authorized_keys` entry carries `restrict`, a `from=` limited to OrbStack's container network and `command=` naming a gate script by absolute path. The gate reads `SSH_ORIGINAL_COMMAND`, accepts exactly one `hc` command per connection from a fixed set: `ls`, `get`, `read`, `events`, `wait`, `send`, `keys` and `interrupt`; it checks their arguments and runs `hc` with them, and refuses everything else (`run`, `exec`, `file`, `put`, `kill`, `rm`, `label`, `keep`, `machine`, `server`, `update`, `connect`) with a non-zero exit.

## Considered Options

- Bind-mounting herdr-core's socket into the container: not supported by OrbStack.
- `hc connect` as the forced command: the whole API over stdin/stdout, including starting any program and writing any file as Daniel; a gate would have to parse and filter the protocol stream.
- A TCP forwarder (`socat`) from the Mac's loopback to the socket: unauthenticated, and every container on the Mac reaches the host's loopback through `host.orb.internal`.

## Consequences

- Access to herdr-core is code execution on the Mac as Daniel: `send` and `keys` instruct a coding agent that can run anything. The gate keeps hex from starting programs or touching files itself; what hex may send to an agent is guarded by the chat allowlist, which admits only Daniel's sender IDs, and by hex's own choice of which commands its tools expose.
- The Mac needs Remote Login (SSH) on, for Daniel's account; the key is hex's alone, its private half reaches the container like hex's other secrets, and is never used for anything else.
- The distroless image has no `ssh` client: the image either gains one or hex speaks SSH through a library. The gate is the same either way.
- Controlling agents works only while the Mac is up, which is also where hex runs ([ADR 0008](0008-production-runs-under-compose-on-the-mac.md)).
- herdr-core's `hc` CLI is the contract: a renamed command or flag breaks the gate, not hex's container.
