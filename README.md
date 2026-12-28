# hex

Daniel's personal agentic assistant (see [GLOSSARY.md](GLOSSARY.md) and [docs/adr](docs/adr)).
What runs today is [hex-sync](crates/hex-sync/README.md): it moves filed Documents from the
Outbox into the Archive, one way and additively. The V1 service ([#76](https://github.com/stibbons-ai/hex/issues/76))
starts, answers local status queries and, when configured, answers Daniel's Slack direct
messages with a language model ([Run the service](#run-the-service),
[Slack assistant](#slack-assistant)); it does no bookkeeping work yet.

## What it does

With the Outbox `~/hex/Outbox` and the Archive `~/Archive`, an eligible
`~/hex/Outbox/2026-11/ER/invoice.pdf` goes to the same relative path,
`~/Archive/2026-11/ER/invoice.pdf`. The source is removed only after the Archive copy is
verified to match it byte for byte. If the Archive already holds an identical file there, that
copy is reused and the source removed. If it holds a different file, that file is left as it
is and the Document is copied next to it as `invoice (1).pdf` if that name is free (else the
lowest free `invoice (n).pdf`). Nothing in the Archive is ever deleted or overwritten.

- Both roots are local folders that already exist, are not the same folder and don't contain
  each other; otherwise the run stops before touching anything.
- A file is eligible once it was last modified at least `min_age_secs` ago (default 60
  seconds). `*.partial` files and symlinks are skipped.

Mail intake, Filing, Forwarding, Conversation history and tools are planned in
[#76](https://github.com/stibbons-ai/hex/issues/76) and not available. Local recovery commands
are exercised in the verification service; the shipped server has no operations to recover.

## Setup

Requires Rust 1.100.1 or later. Write a config, for example `~/.config/hex/sync.toml` (paths
absolute or starting with `~/`):

```toml
outbox = "~/hex/Outbox"                 # required
archive = "~/Archive"                   # required
log = "~/Library/Logs/hex/sync.log"     # required, appended to; outside both roots
min_age_secs = 60                       # optional, default 60
```

Then, from `crates/hex-sync`, look at the plan first, and sync once it looks right:

```sh
cd crates/hex-sync
cargo run --locked -- --config ~/.config/hex/sync.toml --dry-run   # prints the plan; changes nothing
cargo run --locked -- --config ~/.config/hex/sync.toml             # syncs once
```

Scheduling, the log format, exit codes and limits: [crates/hex-sync/README.md](crates/hex-sync/README.md).

## Run the service

`hex-server` runs in the foreground and answers status queries from `hex-cli` over a local
Unix socket; there is no network API, and the CLI never opens service state. Local development
only: this is not a deployment. Production is to run as a launchd agent confined by a Seatbelt
profile ([ADR 0011](docs/adr/0011-v1-runs-as-a-seatbelt-confined-launchd-agent.md)); no installation exists yet.

For first-time setup, create a private socket directory and copy the example:

```sh
mkdir -p -m 700 ~/.local/state/hex               # the socket directory: yours, mode 700
cp config/hex.example.toml config/hex.toml       # ignored by Git; set `socket` to an absolute path in that directory
cargo run --locked -p hex-server -- --config config/hex.toml
cargo run --locked -p hex-cli -- --socket ~/.local/state/hex/hex.sock status   # in another terminal
```

`hex-cli` prints `hex is running (uptime 12s)` and exits 0; otherwise it reports a failure
(not running, permission denied, no answer) and exits 1. Ctrl-C or SIGTERM stops the service
gracefully: it stops accepting, waits for in-flight connections and removes its socket and
`.bound` marker. The `.lock` file stays; do not remove or replace it while the service is running.

- The service validates settings before listening. `socket` is required; `[slack]` and
  `[model]` ([Slack assistant](#slack-assistant)) are optional but go together. The file must
  be no larger than 64 KiB. Diagnostics may name a setting or a TOML line number but do not
  print values or unknown setting names.
- Only the account running the service can query it: the socket's directory must be a real
  directory owned by that account with no group or other access, the socket is created mode
  0600, and the service rejects connections from any other account. This keeps out other
  users, not root or other processes of the same account.
- One service per socket: a second start on the same path fails while the first runs
  (`<socket>.lock`). While serving, the service keeps `<socket>.bound`, a hard link to its
  socket; it never checks a socket by connecting to it. A socket left by a crash, still
  matching its `<socket>.bound`, is replaced. Anything else at the path is never replaced or
  removed, even on shutdown: a file, another program's socket, or a socket without its
  `<socket>.bound` (a crash right after binding leaves one). Startup then fails and names the
  path; remove the leftover yourself once nothing uses it. The same holds for a
  `<socket>.bound` without its socket.
- At most 8 requests are handled at once. The request line may be up to 64 bytes before its
  newline. The service allows 2 seconds to read the request and a separate 2 seconds to send a reply.

### Recover a failed run

A Run ID names one attempt at some work. A transient failure leaves the work pending under a
new Run ID until the dispatcher's next wake-up or a service restart; `retry` of that failed
run allocates no further attempt. A terminal failure (credentials refused, request rejected)
stays failed until you fix its cause and retry it:

```sh
hex-cli --socket <path> failed [--after <run>]   # failed runs with their cause, 16 at a time
hex-cli --socket <path> inspect <run>            # a run's operation, state and cause
hex-cli --socket <path> retry <run>              # a new attempt at the failed run's work
```

`failed` lists current failures in Run ID order, not failure time. If it prints a continuation,
use that Run ID with `--after`. Start again without `--after` to see failures that appeared
behind the cursor.

`retry` refuses unknown, pending and succeeded runs. If a reply is lost or the CLI says the
retry may have been accepted, repeat the same command with the original Run ID. A run is
replaced at most once; a repeat returns its existing successor, even after restart. If
repeats stay unavailable, check the service log for restart guidance. Inspect the returned
Run ID before another retry: if that attempt failed, it has its own Run ID to retry.
Recovery replies contain only safe Run and operation context, never raw dependency messages.
The production `hex-server` runs no operations yet, so these commands say there is nothing
to recover.

Exit codes: `0` stopped by signal (`hex-server`) or success (`hex-cli`), `1` failure or refusal,
`2` usage.

### Slack assistant

With `[slack]` and `[model]` set, the service handles direct messages from one allowed Slack
user and attempts one final, non-streamed reply in the originating thread. It connects out to
Slack over Socket Mode, so nothing listens on the network. There is no Conversation history,
tool use, message retry or deduplication yet ([#97](https://github.com/stibbons-ai/hex/issues/97),
[#98](https://github.com/stibbons-ai/hex/issues/98)).

1. Create a Slack app in the one workspace hex serves ([Using Socket Mode](https://docs.slack.dev/apis/events-api/using-socket-mode)),
   from this manifest:

   ```yaml
   display_information:
     name: hex
   features:
     bot_user:
       display_name: hex
     app_home:
       messages_tab_enabled: true
       messages_tab_read_only_enabled: false
   oauth_config:
     scopes:
       bot: [chat:write, im:history]
   settings:
     event_subscriptions:
       bot_events: [message.im]
     socket_mode_enabled: true
   ```

2. Install it to the workspace (this gives the bot token, `xoxb-…`) and create an app-level
   token with the `connections:write` scope (`xapp-…`). Send the app one direct message to
   find its DM's ID (`D…`).
3. Fill in `[slack]` and `[model]` from [config/hex.example.toml](config/hex.example.toml). Set
   `[model] name` to an active model ID available to your API key (see Anthropic's
   [model deprecations](https://platform.claude.com/docs/en/about-claude/model-deprecations));
   a retired ID is rejected by the API and every message gets an apology instead of an answer.
   Models that think before answering, such as `claude-sonnet-5-6`, spend the same
   `max_tokens` budget on thinking and answer text; a budget used up before the answer ends
   gets the apology. The example sets the maximum, 4096; omitted, it defaults to 1024. Even
   4096 may not be enough for every message.
   Start the service with its credentials in the environment, never in the settings file:

   ```sh
   export HEX_SLACK_APP_TOKEN=xapp-…  HEX_SLACK_BOT_TOKEN=xoxb-…  HEX_ANTHROPIC_API_KEY=sk-ant-…
   cargo run --locked -p hex-server -- --config config/hex.toml
   ```

- Fail closed: missing or malformed settings or credentials stop the service at startup.
  Startup checks credential format, not whether the provider accepts the credentials.
  `allowed_users` must list exactly one user, and `main_channel` must be a direct message.
- Slack envelopes with a readable ID are acknowledged before event handling. Only a plain
  message from that user, in the `main_channel` DM in the configured workspace, can reach
  the model. Other events (other users, channels, bots, edits and other workspaces) are neither
  queued nor sent to the model. Denials log the reason, not the content. The model gets `&`,
  `<` and `>` as typed (Slack's `&amp;`, `&lt;` and `&gt;` decoded); mentions and links stay in
  Slack's `<…>` form. Text over 40,000 bytes after decoding is also dropped without a reply,
  even if it fits Slack's character limit.
- Answers are posted with `&`, `<` and `>` escaped, so Slack shows them literally and an
  answer cannot use `<…>` markup to mention anyone or broadcast (`<!here>`). Escaping
  lengthens text; an answer that then exceeds Slack's 40,000-character limit (counted as
  UTF-16 code units, so an emoji counts two) is cut at a whole character and ends with
  "[Answer truncated: too long for Slack.]", still in one message.
- The log never holds message text, answers, tokens, the Socket Mode URL or provider error
  bodies.
- While answering, the service asks Slack to show "is thinking…" in the thread
  (`assistant.threads.setStatus`), at most 3 seconds. Refusal or timeout does not stop the
  model call or reply attempt. If the model fails, hex attempts to post a fixed apology instead.
- One model call per message, at most 120 seconds, `max_tokens` output (default 1024); a cut-off
  answer counts as a failure. Requests are answered one at a time; at most 16 wait, and further
  ones are dropped (logged). Slack Web API calls are bounded to 10 seconds, and opening a Socket
  Mode connection (name lookup, TLS and handshake together) too; a silent connection is pinged
  after 30 seconds and replaced after 60, reconnecting with backoff up to 30 seconds.
- Messages that arrive while the service is down, and requests still waiting at shutdown,
  are not answered. A request already being answered can take about 133 seconds to finish
  (typing, model and post timeouts); a process supervisor may stop it sooner. A reply whose
  post timed out may still have been posted.
- Calls use the system's trusted root certificates, no proxy and no redirects. `api_base`
  overrides exist for local verification peers and accept plain `http` only to loopback.

## Development

Design and testing rules for humans and agents. [#76](https://github.com/stibbons-ai/hex/issues/76) is the authority for V1. The Rust workspace (root `Cargo.toml`, edition 2024, one `Cargo.lock`) holds hex-sync and the V1 crates `hex-domain`, `hex-application`, `hex-adapters`, `hex-server` (composition root and service binary) and `hex-cli`; `crates/hex-server/tests/boundaries.rs` enforces their dependency direction. [`spikes/`](spikes/composition/README.md) holds non-production experiments, including the standalone Rust 2024 binary [`spikes/rig-loop`](spikes/rig-loop/README.md) for [#82](https://github.com/stibbons-ai/hex/issues/82). Before designing, read the list in [docs/agents/domain.md](docs/agents/domain.md#before-designing-read-these).

### Design

- Smallest design justified by a concrete risk. Domain owns rules and values, Application owns use cases and ports, Adapters implement ports, Server alone binds services.
- Every service dependency, including service to service inside Application, is a trait; data stays concrete.
- Borrow first, `Box` for exclusive ownership, `Arc` only for necessary sharing; dependency injection never imposes `'static`, `Send` or `Sync`.
- Business logic is synchronous. Isolate justified async, and bound every external operation and retry.
- The Server crate wires services with plain constructors, no DI container ([ADR 0010](docs/adr/0010-v1-composes-services-explicitly-without-shaku.md)). Runtime, engine and model-client choices are left to spikes.
- IDs, dates, addresses and paths are validated, distinct newtypes, also on decode and persistence reads. Share repeated ID behaviour with a small declarative macro; no aliases, no raw UUIDs.
- Give each internal UUID type an explicit, unique prefix that survives Rust renames. The macro uses `<prefix>_<canonical UUID>` (e.g. `doc_550e8400-e29b-51d4-a716-446655440000`) for `Display` and serialization, and includes it in `Debug`. `FromStr` and deserialization must round-trip that form and reject missing or wrong prefixes.
- Bind UUIDs directly to native UUID columns or 16-byte SQLite BLOBs. Keep prefixes out of database keys and UUIDv5 inputs; never derive either from formatted or serialized IDs.
- Keep external IDs, generated UUIDv7 and deterministic UUIDv5 apart. UUIDv5 uses fixed namespaces and unambiguous canonical inputs, with stable vectors across rename and restart. Logical work is distinct from its attempts: Forwarding is keyed by Document and stable target; a retry creates another attempt for that same work.
- Model states as variants carrying only valid data.
- Adapters map dependency failures into typed port errors that keep decision fields and safe causes, not library types or string matching. Retryable, permanent and uncertain outcomes stay separate.
- One public error covering several actionable causes: distinguish each privately, using only already-known safe context (operation, configured limit). Never probe payloads, keys or source hooks for diagnostics. Never expose secrets, mail, sensitive tool data or raw provider errors.

### Testing

- Drive public behaviour against controlled peers and isolated state; for recovery, really terminate and restart.
- Use narrower contract tests for mixed IDs, stable vectors, validation and error mapping. No wiring assertions.
- Multi-cause public errors: a source test per cause, plus tests over the real transport proving the same redacted public result and exactly one correct private attribution per failure.
- From the repository root, run the check chain:

  ```sh
  cargo fmt --all --check && cargo clippy --workspace --all-targets --locked -- -D warnings && cargo test --workspace --locked
  ```

  `cargo test --workspace` builds both binaries for the service walkthrough (`crates/hex-server/tests/walkthrough.rs`).
  It also runs the assistant walkthrough (`crates/hex-server/tests/assistant.rs`): the service
  against loopback peers playing Socket Mode, the Slack Web API and the model provider. Denied events
  have no effect and leak nothing, each allowed message gets one answer in its thread, also with
  a refused or stalled typing indication and a failing model, and the service reconnects when
  Slack asks.
  It also runs the kill-and-recover walkthrough (`crates/hex-server/tests/recovery.rs`): its test
  binary runs itself as a verification-only service, composed by `hex_server::run` with the SQLite
  operation ledger, and as a verification-only CLI that sends every start over the control socket.
  The walkthrough records one success, accepts another operation, then kills the service after
  that acceptance commits and before dispatch. Restarting on the same state without a new request
  runs only the pending attempt. Repeating either start does not rerun recorded successes.
  This tests process restart, not power-loss survival. The production binaries cannot start
  operations; [#85](https://github.com/stibbons-ai/hex/issues/85) calls for verification only.

  In the verification service, a recorded transient effect failure leaves a fresh attempt
  pending until the next dispatcher wake-up (such as a `start` or `retry` request) or
  service restart; a terminal one leaves the run failed. The walkthrough lists, inspects
  and retries failed runs through the real `hex-cli`, including a
  retry repeated after a lost reply and across restarts, and a committed retry recovered after
  a kill. An outcome that cannot be recorded, or a crash before
  recording it, leaves the original attempt pending: the next start request or restart replays
  it, including an effect that completed before its success was recorded. The walkthrough
  checks that the worker logs a failed pending scan, an effect failure with a committed retry,
  and a failed success write, then continues on later wakes. The ledger tests also check that
  a failed retry write leaves the original attempt pending.

  The verification ledger uses schema v2 and does not migrate v1 state. Use a fresh state
  file for v2; keep a v1 file separately if you still need it with the older code.

  The service walkthrough's distinct-user test needs passwordless `sudo`:
  `cargo build --locked -p hex-cli && cargo test --locked -p hex-server --test walkthrough -- --ignored`.
  [CI](.github/workflows/hex-sync.yml) checks stable Rust on macOS and Linux, plus Linux on the
  minimum supported Rust version ([`rust-version`](Cargo.toml)). Main pushes and same-repository
  PRs use the runner selected by the platform switch; fork and Renovate PRs stay hosted. See
  [Self-hosted CI](.github/self-hosted/README.md#what-runs-where) for which workflow version
  runs on a PR. The distinct-user tests and licence gate always run on hosted runners.

### Licences

hex is MIT ([LICENSE](LICENSE)); dependency licences are in [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES). When dependencies change, check licence compatibility and refresh the notices from locked metadata, including transitive, target-specific and dev dependencies, as its header describes. The licence gate (`node --test tools/licences/gate.test.mjs && node tools/licences/gate.mjs`, in CI) fails on a disallowed licence or a notices list that does not match the root `Cargo.lock`.

## More

- [eval/README.md](eval/README.md): the public synthetic eval fixtures (data only, no runnable eval).
- [spikes/async-boundary](spikes/async-boundary/README.md): the #80 spike on isolating async I/O
  from synchronous Rust (experiment and findings, not part of V1).
- [spikes/81-intake-recovery](spikes/81-intake-recovery/FINDINGS.md): spike #81, recovering a partial Intake fan-out with Durare and Restate (an experiment, not part of V1).
- [spikes/rig-loop/README.md](spikes/rig-loop/README.md): the Rig model-client spike (#82): commands, observations, fit and limits.
- [spikes/83-durable-tool-replay](spikes/83-durable-tool-replay/FINDINGS.md): spike #83, crashing an assistant Conversation around a mutating tool call on Restate with Rig (an experiment, not part of V1).
- [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES): dependency licences.
- The retired TypeScript workspace (server, Intake, chat channels, evals) is kept in the signed
  tag [`archive/typescript-v1`](https://github.com/stibbons-ai/hex/tree/archive/typescript-v1)
  (commit `ccdb6f2`). Consult it only for a named historical behaviour, fixture or regression,
  never for architecture, tooling or current requirements.
