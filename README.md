# hex

Daniel's personal agentic assistant (see [GLOSSARY.md](GLOSSARY.md) and [docs/adr](docs/adr)).
What runs today is [hex-sync](crates/hex-sync/README.md): it moves filed Documents from the
Outbox into the Archive, one way and additively. The V1 service ([#76](https://github.com/stibbons-ai/hex/issues/76))
answers local status queries ([Run the service](#run-the-service)). When configured, it
durably accepts mail from INBOX and extracts eligible Documents ([Accept mail](#accept-mail)),
forwards unchanged Documents to SevDesk and paperless-ngx ([Forward Documents](#forward-documents)),
and answers Daniel's Slack direct messages with a language model
([Slack assistant](#slack-assistant)).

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

Filing, tools and Failure reports are planned in
[#76](https://github.com/stibbons-ai/hex/issues/76) and not available. Local recovery commands
are exercised in the verification service; the shipped server has no operations to recover, and
they do not cover accepted mail.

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

- The service validates settings before listening; the file must be no larger than 64 KiB.
  Diagnostics may name a setting or a TOML line number but do not print values or unknown
  setting names. `socket` is the only setting needed for status. Mail intake and the Slack
  assistant are independently optional. `[mailbox]` and `[slack]` each require `state`;
  `[slack]` and `[model]` must go together.
  The private `state` directory holds accepted mail, Intakes, Documents and Conversation history.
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
These commands are for the verification service. The production `hex-server` does not
expose mail failures through `failed`, `inspect`, or `retry`; check the service log for
an acceptance refusal, extraction failure or Forwarding failure's Run ID.

Exit codes: `0` stopped by signal (`hex-server`) or success (`hex-cli`), `1` failure or refusal,
`2` usage.

### Slack assistant

With `[slack]` and `[model]` set, the service handles direct messages from one allowed Slack
user and attempts one final, non-streamed reply in the originating thread. It connects out to
Slack over Socket Mode, so nothing listens on the network. Each DM root and its replies
form a separate Conversation, with history that survives restarts. Edits are ignored, as are
redeliveries of recorded questions. Tool use and message recovery are not available yet
([#98](https://github.com/stibbons-ai/hex/issues/98)).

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
3. Set `state` to an existing private directory (yours, mode 700; see the directory checks
   under [Accept mail](#accept-mail)). Fill in `[slack]` and `[model]` from
   [config/hex.example.toml](config/hex.example.toml). Set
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
- Questions taken for processing and model answers are stored in `<state>/conversations.sqlite`
  (mode 600) until deleted. The model gets the full history of the current Conversation only.
  If that history grows too long for the model, hex posts the apology; start a new Conversation
  ([#99](https://github.com/stibbons-ai/hex/issues/99)). Denied or dropped events are not stored.
  The log never holds message text, answers, tokens, the Socket Mode URL or provider error bodies.
  If any store was switched to SQLite's WAL mode, stop hex and back up the store with its `-wal`
  file, or use SQLite's `.backup` command.
- While answering, the service asks Slack to show "is thinking…" in the thread
  (`assistant.threads.setStatus`), at most 3 seconds. Refusal or timeout does not stop the
  model call or reply attempt. If storage or the model fails, hex attempts to post a fixed
  apology instead. A model answer is stored before posting; the apology is not part of history.
- At most one model call per message, at most 120 seconds, `max_tokens` output (default 1024); a cut-off
  answer counts as a failure. Requests are answered one at a time; at most 16 wait, and further
  ones are dropped (logged). Slack Web API calls are bounded to 10 seconds, and opening a Socket
  Mode connection (name lookup, TLS and handshake together) too; a silent connection is pinged
  after 30 seconds and replaced after 60, reconnecting with backoff up to 30 seconds.
- Messages that arrive while the service is down, and requests still waiting at shutdown,
  are not answered. If the service dies after recording a question but before answering,
  the question stays in history and a redelivery is ignored; ask again in a new message.
  A request already being answered can take about 133 seconds to finish
  (typing, model and post timeouts); a process supervisor may stop it sooner. A reply whose
  post timed out may still have been posted.
- Calls use the system's trusted root certificates, no proxy and no redirects. `api_base`
  overrides exist for local verification peers and accept plain `http` only to loopback.

### Accept mail

With a `[mailbox]` table (see [config/hex.example.toml](config/hex.example.toml)), the service
also accepts every email in that IMAP account's INBOX, read and unread alike, including ones
flagged `\Deleted` but not yet expunged, for the Category the table names (`ER`, the only
one). Use a dedicated mailbox, not one you read mail in.

```sh
mkdir -p -m 700 ~/.local/state/hex                                 # `state`: yours, mode 700
mkdir -p -m 700 ~/.config/hex
install -m 600 /dev/null ~/.config/hex/imap-password               # then write the password into it
```

Create the folders `hex/accepted` and `hex/failed` on the server first (or name others with
`accepted` and `failed`: printable ASCII, sent to the server as written, so without `&`,
which IMAP folder names use to encode other characters). The server must offer IMAP over
implicit TLS with a certificate the system trusts (or one from `ca_file`), and the `MOVE`
extension; without `MOVE` nothing is moved and the service keeps reporting why.

- **Accepted**: an email's exact bytes and its pending Intake are committed together to
  `<state>/intake.sqlite` before the email is moved to `hex/accepted`, logged as `accepted:
  Intake intake_… (run run_…), Category ER`: the Intake ID names the work, the Run ID its
  first attempt. The Intake ID comes from the normalized, case-sensitive Message-ID
  (ignoring comments around brackets) or, if that header is missing or unusable, from
  Date, From, Subject and the exact message body. A usable UTF-8 Message-ID keeps its
  original bytes, without Unicode normalization.
  A repeat keeps the first Intake and Run ID and does not replace or restore its raw bytes.
  Its delivery is recorded and moved to `hex/accepted`, logged as
  `repeat delivery for Intake intake_…`. Reusing a usable Message-ID
  counts as a repeat even when the content differs. An email is never marked read and its flags
  are kept: it is fetched with
  `BODY.PEEK[]` and moved with IMAP `MOVE`, never copied and deleted. On first acceptance,
  a complete, nonempty fetched body within the limit is kept byte for byte even if it is
  shorter or longer than listed ([#87](https://github.com/stibbons-ai/hex/issues/87#issuecomment-8144158668)).
- **Failed**: a listing above `max_message_bytes` (25 MiB by default), but within IMAP's
  size range, is refused without fetching the body, even if the listing overstates its size.
  If a fetch announces that the requested body exceeds the limit, hex records the refusal
  without downloading the body and moves the email after reconnecting. In both cases the
  failure is recorded before the move to `hex/failed` and logged as `INBOX <uidvalidity>/<uid>
  refused, failed run run_…`. Oversized mail has no Intake identity. An oversized reply that
  is not certainly that email's body only ends the connection.
- **Left in INBOX**: a failed delivery attempt (for example a fetch timeout, a full disk, a
  refused move, or an empty body listed as nonempty) is logged as `stays in INBOX, eligible again
  after …`. For a delivery without a recorded outcome, a listed size from 2^63 to 2^64 - 1
  bytes is logged as an invalid size and no fetch is attempted. A fetch announcing a body
  above IMAP's largest size, 2^63 - 1 bytes, ends the session as a protocol error, not a
  size refusal. Otherwise readable entries with a missing or invalid size number (for
  example negative or at least 2^64) are skipped without a per-delivery log. A FETCH response
  hex cannot read completely ends the session. So do conflicting UID or size items within
  one FETCH response, or different sizes for the same UID in one listing.
  A logged delivery failure is eligible again on the first scan after a growing delay
  (1 minute, doubling up to an hour) or after a restart; other mail can still proceed. With IDLE
  and a quiet INBOX, scans come only every 5 minutes, so a retry may wait that long past its
  delay. A connection that fails is reopened after 1 second, doubling up to 5 minutes, and
  back to 1 second once a session lists INBOX again.
- A flag named exactly `UIDVALIDITY` or an unsolicited `STATUS` response containing it also
  ends the session. If the server sends either on every connection, new mail stays in INBOX
  ([accepted limit in #88](https://github.com/stibbons-ai/hex/issues/88#issuecomment-8247553604)).
- New mail is noticed at once with IMAP IDLE (renewed every 5 minutes), including mail the
  server announces while hex is busy; without IDLE, INBOX is scanned every `poll_secs`. One
  email is handled at a time on a single connection.
- Time bounds: a connection step or command fails after `timeout_secs` without receiving a
  byte; resolving the host name is bounded by the system resolver instead. Stopping the
  service waits for a name resolution or a connection attempt already under way (at most
  `timeout_secs`), but starts no further one. Beyond its first `timeout_secs` a command
  must average 16 KiB/s: each 16 KiB received extends its deadline by a
  second, up to `timeout_secs` plus `max_message_bytes` at 16 KiB/s (about
  27 minutes for 25 MiB with the defaults). A slower link cannot accept the largest emails.
- **Uncertain MOVE**: a lost connection while moving a recorded delivery is logged as
  `MOVE outcome is uncertain`. The next session scans INBOX; only a delivery still listed
  there is eligible for retry, after the same delay or a restart. An already recorded delivery
  is only moved, not fetched or accepted again. Accepted mail put back in INBOX under new
  delivery coordinates is fetched to identify it, then moved without another Intake.
- Each state store initializes only a zero-byte file and requires its expected schema version,
  apart from the Document store upgrade below. Refusal writes no database or WAL bytes, except
  that SQLite may roll back an interrupted rollback-journal transaction while opening the file.
  Hex requires `intake.sqlite` version 5.
  To start over from versions 1 to 4, stop hex and remove `intake.sqlite` and
  `documents.sqlite` together.
  Removing them discards the stored mail and Documents. Before removing them, check that the
  emails are still on the server in INBOX or the configured accepted folder, or back up both
  files. To accept the emails again, move those in the accepted folder back to INBOX.
- INBOX size: each scan lists all of INBOX in one search and one size listing, each bounded
  (1 MiB per line, 16 MiB per reply). An INBOX of very many emails, roughly a hundred thousand,
  exceeds them: every scan then fails with `cannot list INBOX: unexpected server response` and
  no mail is accepted, though none is lost. Move part of INBOX into another folder on the
  server, and back in smaller batches once hex has accepted the rest.
- Diagnostics name deliveries by UIDVALIDITY and UID, never mail content, server text or the
  password. Only one service can hold each store file at a time.
- Trust: the password file is checked as opened (a regular file of yours, mode 600, not a
  symlink). `state` must be yours with mode 700, and every directory above it yours or root's
  and writable by no one else, unless sticky like `/tmp`, so no other account can redirect
  the store. A group-writable parent, such as a directory created under `umask 002`, can
  prevent startup even when `state` itself is private. Nothing protects against other
  processes of your own account.

### Extract Documents

After acceptance, a separate worker reads each pending Intake, including those left pending at
restart. It stores eligible PDFs and raster images in `<state>/documents.sqlite` under stable
Document IDs. A replay keeps the same IDs and original storage time, and never restores
expired bytes.

- Eligibility uses the declared media type, not the contents. A generic binary part named
  `*.pdf` counts as a PDF. PDFs are never decoration. Images below 10 KiB decoded or referenced
  by `cid:` URLs in the HTML body's attributes or CSS `url(...)` are decoration. An `inline` scan
  without such a reference can be a Document. Documents inside attached emails are not extracted.
  If an attached email is not transfer-encoded and is marked as multipart (common with “forward
  as attachment”), even if it contains only one part, hex records the whole Intake as unreadable
  and extracts none of its attachments.
- Bytes are stored after MIME transfer decoding, without conversion. For damaged transfer
  encoding, hex keeps what the decoder yields and still handles the other parts.
- A malformed header line in the email or one of its own parts makes the Intake unreadable.
  A possible attachment whose declared type or transfer encoding hex cannot interpret also makes
  the whole Intake unreadable, before any Documents are stored.
  An Intake with no eligible Documents, or unreadable MIME, is recorded as failed with its
  Run ID and cause in the service log. Extraction failures do not move mail to `hex/failed`.
  A storage failure instead leaves the Intake pending for another wake, a restart, or the
  worker's five-minute check. Neither outcome changes how other emails are accepted or moved.
- Each stored Document is registered durably for both Filing and Forwarding. The handoffs
  wait in `intake.sqlite`; Filing is not available yet. Once all eligible Documents
  are stored and registered, the Intake becomes `extracted` and its local raw email is
  released. Pending and failed Intakes keep their raw email. Successful extraction logs the
  Intake and Document IDs, not sender-supplied names, headers or content.
- Temporary Document bytes expire after 90 days from first storage by default. Set the top-level
  `document_retention_days` to an integer from 1 to 3650. Cleanup runs at startup and daily (UTC)
  while the service runs with `[mailbox]`, even for pending or failed work. Lowering retention
  removes older bytes irreversibly at the next cleanup; metadata and deduplication history stay.
  Corrupt records with invalid SQLite storage types or negative storage times can keep their bytes
  past the retention period.
  Expired input must arrive as a new email with its own Message-ID. Hex does not refetch it.
  The raw email of pending and failed Intakes, the Outbox and the Archive are not covered.
- A v1 Document store is upgraded in place. It reuses cleared space rather than shrinking;
  an older build refuses the upgraded store. Allow about twice the current size of
  `documents.sqlite` in free disk space for the first start after the upgrade, plus some headroom.

### Forward Documents

With `[mailbox]` configured, enable `[forwarding.sevdesk]`, `[forwarding.paperless-ngx]`,
or both (see [the example](config/hex.example.toml)). Each target needs its own SMTP settings,
one bare `local@domain` sender and recipient, and a private password file (mode 600). SMTP
requires implicit TLS (port 465 by default) and AUTH PLAIN over that verified connection;
STARTTLS is not supported. An absent or disabled target does not connect or open credential
files. A target whose files cannot be loaded stays unavailable until restart.

- Each target independently receives one email per Document with one unchanged attachment.
  A successful log entry confirms SMTP handoff, not delivery or bookkeeping import. Once
  recorded, that success is never sent again, even after restart or repeat delivery.
- A temporary refusal or uncertain handoff is retried up to eight total attempts: after
  5 seconds, 1 minute, 10 minutes, 1 hour, 6 hours, then 24 hours twice. If the SMTP server
  accepted the email but its reply or the success record was lost, a retry can deliver a
  duplicate. The Message-ID stays the same; recipient deduplication is not assumed.
- hex waits up to 10 minutes for the SMTP confirmation of a finished message, independently of
  `timeout_secs`. A permanent refusal of the finished message fails only that Document.
- A permanent refusal before the message is sent (for example, at greeting, sender, recipient
  or an unsupported login method) pauses that target for 10 minutes and leaves its Documents
  pending. The tried Document uses one of its eight attempts and fails if it runs out.
  Refused credentials instead stop that target until restart; the Document that met the
  refusal stays failed after restart. The log names the target, Document and Run ID.
  Manual retry and Failure reports are not available.
- Enabling a target later forwards its backlog, but Documents past the retention period are
  not forwarded even if cleanup failed; supply them again as a new email with a new Message-ID.

## Development

Design and testing rules for humans and agents. [#76](https://github.com/stibbons-ai/hex/issues/76) is the authority for V1. The Rust workspace (root `Cargo.toml`, edition 2024, one `Cargo.lock`) holds hex-sync, the V1 crates `hex-domain`, `hex-application`, `hex-adapters`, `hex-server` (service composition root and binary) and `hex-cli`, and `hex-eval` (manual Document detection measurement, not shipped with the service). `crates/hex-server/tests/boundaries.rs` enforces their dependency direction. [`spikes/`](spikes/composition/README.md) holds non-production experiments, including the standalone Rust 2024 binary [`spikes/rig-loop`](spikes/rig-loop/README.md) for [#82](https://github.com/stibbons-ai/hex/issues/82). Before designing, read the list in [docs/agents/domain.md](docs/agents/domain.md#before-designing-read-these).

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
  are not stored and leak nothing. Replies use only their own Conversation's history, including
  after SIGKILL and restart; redeliveries and edits have no effect, even when the interrupted
  question has no answer. The walkthrough also covers missing or non-private state, a failed
  answer write, refused or stalled typing, a failing model and Slack reconnects.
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

  The mail walkthrough (`crates/hex-server/tests/mail.rs`) runs the production `hex-server`
  against a controlled IMAP peer over TLS (test certificates in
  `crates/hex-server/tests/fixtures/tls`, valid until 2126) with isolated state. It observes
  placement and flags of read, unread and oversized mail, delivery by IDLE and by polling, a
  server without `MOVE`, a refused move, an untrusted certificate, a trusted certificate for
  another name, a stalled email beside
  another and a slow one, an email trickled within one TLS record, and mail announced during a
  move or before IDLE starts. It checks exact bytes and MOVE for complete bodies shorter and
  longer than listed, and no recorded outcome or MOVE for an empty body listed as nonempty
  or a cut transfer before restart. It also checks refusal for a fetched body over the limit,
  an out-of-range body announcement that instead ends the session, an oversized literal of
  another email, a body response exceeding the remaining reply limit, a line without end, other
  emails' bodies beside the fetched one, unsolicited literals during SELECT, a reply of too many
  lines, refused or `BAD` credentials with growing
  reconnect delays, `LOGINDISABLED`, shutdown during a long poll, unusable password and CA
  files at startup, a missing or changed UIDVALIDITY, and a
  kill while the peer holds the `MOVE`: the email's bytes and Intake are read back through the
  intake store, and the restart moves it without fetching it again or adding a second Intake.
  It also drops the connection before and after the MOVE takes effect, observes rescanning
  without restarting, then restarts to verify that only the outstanding MOVE is retried.
  Repeat deliveries with and without a Message-ID keep the first Intake, including accepted
  mail returned to a recreated INBOX with a new UIDVALIDITY.
  A file size limit on the service makes the store fail to write one large email: it stays in
  INBOX with the store's diagnostic while other mail is accepted and status answers, and a
  restart without the limit accepts it.
  The extraction walkthrough moves mail even when Document storage is unavailable, kills the
  service and restarts it against pending Intakes. It reads a replayed Document back by ID,
  checks durable failures and redacted diagnostics, and then delivers fresh mail by IDLE.
  A second walkthrough kills extraction after three of five handoffs, between storage and
  handoff, and before Intake completion. Each restart finishes without duplicate work and
  releases the raw email; another restart and a repeat delivery leave those handoffs unchanged.

  The same production walkthrough drives two controlled SMTP peers over TLS. It compares
  each decoded attachment with its original bytes, checks one recipient per email, proves
  that one stalled target does not block the other, and restarts after accepted and
  unconfirmed handoffs. It checks refusal, retry, disabled settings, backlog and redacted
  logs without sending any mail to real SMTP servers.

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

- [Eval](eval/README.md): measure Document detection manually with public synthetic or private Intakes.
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
