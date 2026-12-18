# rig-loop: Rig as a model client in a checkpointed agent loop

Spike for [#82](https://github.com/stibbons-ai/hex/issues/82) under [#76](https://github.com/stibbons-ai/hex/issues/76).
Question: can [Rig](https://github.com/0xPlaygrounds/rig) (`rig-core` 0.47.2) serve as the model
client while hex owns the agent loop and its recovery? Not a service, not wired into anything, no
decision binding V1 to Rig. Tests talk only to scripted peers on loopback with synthetic data; no
live model, credential or paid traffic.

## Run

From `spikes/rig-loop`:

```sh
cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked
```

The binary runs one Conversation against an Anthropic-format peer and resumes from its state file:

```sh
cargo run --locked -- --state state.json --effects effects.log --base-url http://127.0.0.1:PORT --prompt "…"
```

`RIG_LOOP_HALT=assistant:N|result:N|effect:N` aborts the process (SIGABRT, no cleanup) right after
the Nth saved assistant turn, saved tool result, or tool effect of that run.

## Shape

- `agent.rs`: the application-owned loop. Synchronous; `LanguageModel` and `ToolRunner` ports;
  picks the next step only from persisted state: call the model, run the first unanswered tool
  call in order, or return the final answer. Model-call and tool-call limits count persisted
  steps, so a restart cannot reset them. Typed tool business failures become error results the
  model reads; tool infrastructure failures and exhausted limits end the run.
- `transcript.rs`: neutral persisted entries (user text, assistant text + ordered tool calls,
  tool results) plus an opaque per-turn `Continuation` the loop never reads. One JSON file,
  replaced atomically (write, fsync, rename, fsync dir) after every step.
- `model.rs`: `ModelError` (retryable/permanent + a redacted `Cause`), `DocumentDate`, and the
  separate `DateExtractor` port whose outcome is `Found(date)` or `Absent`; every failure is an
  error, never `Absent`.
- `rig_anthropic.rs`: owns model requests and replay through Rig, a current-thread Tokio runtime
  and a per-call deadline. The synchronous CLI in `main.rs` constructs Rig's `AnthropicConfig`.

## Observed (`cargo test --locked`)

Recovery (`tests/recovery.rs`, real process aborts, one scripted peer that answers by how many
assistant turns a request holds, so any regenerated turn would show as a duplicate request):

- Abort after the first assistant turn is saved: 1 peer request, no tool effects. Abort after two
  of three ordered tool results: still 1 request, effects `toolu_1`, `toolu_2`. Abort after the
  third tool's effect, before its result is saved: effect `toolu_3` once. Restart: `toolu_3` runs
  again with the same id, then `toolu_4`, then the final answer. Peer saw exactly 3 requests,
  with 0, 1 and 2 assistant turns.
- Request 2 carried the first turn back as sent: the `thinking` block with its signature
  `sig-turn-1`, the text, then `tool_use` `toolu_1..3` with their inputs in order, and one user
  message with `tool_result` blocks for `toolu_1..3` in order, `toolu_2` with `is_error: true`.
  Request 3 carried `sig-turn-2` and `toolu_4`'s result.
- Rerunning a completed Conversation prints the same answer with no traffic and no effects.
- Every request carries the tool definitions `lookup`, `record_note`, `explode` with their
  `input_schema`.
- A peer that always calls a tool stops at `--max-model-calls 3` after 3 requests; a restart
  fails at once without a request. A tool infrastructure failure ends the run with nothing
  recorded; a restart re-runs only that call and never reaches the model.
- A turn with an unknown `stop_reason` (`foo`) or a `refusal` → `Permanent(InvalidOutput)`; a
  `max_tokens` turn, with or without a tool call → `Permanent(Truncated)`; a turn with no answer
  and no call (empty, whitespace-only text, or signed thinking only) → `Permanent(InvalidOutput)`;
  a `tool_use` with an empty id or an id repeated in the turn → `Permanent(InvalidOutput)` (Rig
  would give it a local id that replay cannot pair with its result, sending a synthetic error in
  place of the real one). In each case only the prompt stays in the state file, no tool runs, and
  a rerun asks afresh from the prompt. A `tool_use` reusing a call id from an earlier turn →
  `Permanent(InvalidOutput)` before it is recorded or run (it would share that call's operation
  identity, and Rig renames it on the wire, so stored and sent ids would differ); the earlier
  turn and its results stay.
- A 500 after the first turn's three tool results: `Retryable(Unavailable { status: 500 })`,
  nothing appended; the restart sends the identical request, runs only `toolu_4`, finishes.
- Tampered state: a neutral tool name (another valid tool), arguments or text disagreeing with
  the stored continuation → `Permanent(InvalidState)` with no tool effect, no request and nothing
  appended. The loop asks the model port to `validate` the latest assistant turn before running
  any of its tools or returning its answer; the adapter compares the continuation's text and
  ordered `(id, name, arguments)` with the neutral fields. Guarantee: a tool runs, and an answer
  returns, only from a turn whose stored continuation agrees with the neutral fields on those
  values at that step. Ids compare as provider ids: a Rig-local continuation call id disagrees even
  when the neutral id equals its uuid, since Rig would send it as its own `tool-N` and drop the
  stored result. Replay sends text and `tool_use` blocks in their checked canonical form,
  never the stored provider item: Rig would send an edited `native.item` (other input, name or
  text) as written, since its fingerprint covers only the canonical fields. Observed: such edits
  replay as the neutral values. Reasoning and allowed opaque blocks replay their stored items
  when Rig considers them current and the origin matches. No neutral field duplicates a thinking
  block's signature. A reasoning part must hold a current native item by Rig's own test
  (present, not marked edited, fingerprint matching its canonical fields) of type `thinking`
  (`redacted_thinking` when redacted); otherwise Rig
  would send the stored text as an unsigned `text` block. Observed: edited reasoning text and a
  removed native item are each refused; a genuine `redacted_thinking` turn resumes with its block
  replayed byte for byte. This is a consistency guard, not authenticity or origin binding: the
  fingerprint is unkeyed, so an edit inside the item (its thinking or signature) still replays
  as stored, and edited text with a recomputed fingerprint would pass (read from Rig, not
  tested). A reasoning part failing the guard, or an opaque item of type
  `text`, `tool_use`, `thinking` or `redacted_thinking` (Rig never decodes those as opaque) →
  `Permanent(InvalidState)` before any effect or request, while hosted `server_tool_use` and
  `web_search_tool_result` blocks replay as stored. Not checked: whether an
  Anthropic text item carries data beyond Rig's canonical text and citations; it would not
  replay. The restart tests reject both reasoning type swaps: signed as redacted and redacted
  as signed. A stored `origin` model that differs from the adapter's passes the check and
  replays canonically. With a changed model id, the thinking text went out as an unsigned
  `text` block (`plan`). Use trusted checkpoints and keep the model fixed. A foreign
  continuation `format` is rebuilt from the neutral fields and resumes, but the thinking block
  is gone from the replayed turn. On both paths, before format selection, a stored turn with an empty
  tool name, an empty call id, a call id repeated in the turn (also when edited alike in both
  copies) or arguments that do not reach the wire unchanged (a JSON string or array; Rig would
  send a parsed object or `{}`) → `Permanent(InvalidState)` before any effect or request. A
  stored continuation whose `stop` is a failure (`error` or `aborted`) → `Permanent(InvalidState)`
  likewise: Rig's history adapt drops an `error` turn with its results and replays only the text
  of an `aborted` one. Not checked: call ids repeated across stored turns. Unparsable JSON or an
  unknown field → `store failure: invalid data` with no traffic.

Loop (`tests/agent_loop.rs`, library with an in-memory store and fake ports):

- One turn asking for five calls with `max_tool_calls: 3` runs three and stops with
  `ToolCallLimit(3)`; resuming from that state runs nothing more and calls no model. The model-call
  limit alone would not bound calls within one turn.
- Results beyond the calls, out of order, with an unknown id, or a non-result after the turn →
  `InconsistentState`, with nothing run, called or appended.

Extraction (`tests/extraction.rs`, library against the peer):

- A PDF goes out as a native `document` block (`source.type` `base64`, `application/pdf`); PNG
  and JPEG go out as native `image` blocks (`image/png` and `image/jpeg`). Each decodes to the
  exact input bytes, including non-UTF-8 bytes. The request carries `output_config.format`
  with the JSON schema.
- Model id changes the wire: with `claude-opus-5-5` the request body carries
  `thinking: {"type":"adaptive","block_binding":{"prefix_mismatch_behavior":"drop_block"}}`,
  which the adapter never set; with the synthetic `spike-model` (used by every other test and the
  binary) it carries no `thinking`. See Fit.
- `{"document_date":"2026-11-03"}` → `Found`; `{"document_date":null}` → `Absent`. An impossible
  date, a non-ISO date, a missing field, an extra field or prose → `Permanent(InvalidOutput)`.
  The valid `{"document_date":"2026-11-03"}` from a turn that stopped
  with `max_tokens` → `Permanent(Truncated)`, with `foo` or `refusal` → `Permanent(InvalidOutput)`.
- 429 → `Retryable(RateLimited)`; 500, 529 → `Retryable(Unavailable)`; 400 →
  `Permanent(Rejected)`; 401 → `Permanent(Authentication)`; HTML on 200 →
  `Permanent(InvalidResponse)`; a stalled peer → `Retryable(Timeout)`; a closed port →
  `Retryable(Transport)`. Each failure was one request (no hidden retry). A secret and personal
  data in the provider body appear in neither `Display` nor `Debug` of the error.

## Fit

Rig fits as a client, not as the loop owner. Used here: `Model::call` (one unary request), its
message types and `ProviderError`. Not used: Rig's agent runtime, tool executor, `effect` replay
log or conversation storage; the loop, persistence, limits and recovery are hex's.

- Continuation is handled well but is Rig-shaped. The persisted assistant `Message` holds each
  provider item (`native.item`, e.g. the thinking block with its signature, each `tool_use`) with
  a fingerprint, plus an `origin` (`api`, `provider`, `model`, `response_id`). Rig replays native
  items only when the origin's api, provider and model equal the target's, otherwise it sends the
  canonical form, turning reasoning into plain assistant text unless the request opts into
  foreign reasoning (the spike does not). So a changed model id replays the model's private
  thinking as visible text without its signature; hex would need to refuse or strip such turns.
  Persisting that needs Rig's serde format as stored data; the spike keeps it as
  an opaque, versioned blob next to neutral fields and checks that the blob's text and ordered
  call ids, names and arguments agree with them before acting on the turn, then replays text
  and calls canonically (Rig trusts a stored item whose canonical fingerprint matches, even if
  the item was edited). A Rig upgrade that changes the format means migrating or replaying
  canonically.
- The model id silently changes the request and the replay rule. Rig's catalog
  (`src/catalog/models.json`, 44 entries with `binds_context: true`, Claude models such as
  `claude-opus-5-5`) marks models whose thinking binds to the request context. For those, when
  the request sets no `thinking` (or sets adaptive), Rig injects adaptive thinking with
  `block_binding.prefix_mismatch_behavior: drop_block` (`providers/anthropic/completion.rs`
  `drops_unbound_thinking`/`drop_unbound_thinking`, `completion/options/merge.rs`
  `Rewrite::DropUnboundThinking`) and adds the beta header `thinking-binding-controls-2026-08-01`
  (`providers/anthropic/wire.rs`), so the server, not Rig, may drop a stored thinking block when
  tools or the system prompt changed. If hex sets non-adaptive thinking instead, Rig additionally
  requires the origin's tools/system context fingerprint to equal the request's before replaying
  native items (`operation/completion.rs`, `completion/history.rs` `Same::is`); otherwise the
  turn goes out canonically. Observed: the injected body field (extraction test with
  `claude-opus-5-5`). From source only, not observed: the beta header (the peer records bodies)
  and the fingerprint rule. The recovery tests use the uncatalogued `spike-model`, so they prove
  the replay wire for that id only, not the wire a catalogued Claude id gets.
- Rig records turns it will not replay. `CompletionResponse::message()` returns a turn whose
  stop Rig rates failed (`StopReason::Error`: a refusal, content filter, or any unknown
  `stop_reason`, since Anthropic's decoder maps it to `FinishReason::Other` and the request did
  not opt into `accept_unknown_finish_reasons`), and Rig's history replay omits that turn and its
  tool results. Persisting it would run its tools and then send a request without them, so the
  model regenerates the work. The adapter rejects `stop().is_failure()` before anything is saved;
  every Rig adapter needs that check.
- Truncation is not an error in Rig: `max_tokens` is a successful `StopReason::Length`, and
  `unfinished_calls` stays empty for a unary reply (only streaming marks calls unfinished). The
  adapter rejects `finish_reason().truncated_output()` as `Truncated`.
- Typed errors need an adapter, which the README requires anyway. `ProviderError::is_retryable`
  gives a usable verdict, but its `Display` includes the provider's raw body, so the adapter never
  formats it. A completion's 401 arrives as `ProviderResponse { status: 401 }`, not
  `InvalidAuthentication` (that variant comes only from `verify`). Rig has no uncertain outcome; a
  model call is read-only, so hex needs none here.
- Native Documents work for the Anthropic wire (`DocumentContent` with `DocumentMediaType::PDF`,
  `Image`). Coverage differs per wire and Rig converts what a wire cannot carry (its Anthropic
  encoder sends a non-PDF base64 document as text), so each provider hex enables needs its own
  wire test.
- Async: `Model::call` needs a Tokio runtime with time and I/O drivers. This adapter uses a
  current-thread runtime with `block_on`; call it from outside a Tokio runtime. Each call has a
  deadline. [#80](https://github.com/stibbons-ai/hex/issues/80) covers the separate V1 async-boundary spike.
- Weight: 140 locked packages with no TLS. A real provider needs `rig-core`'s `rustls` feature,
  which resolved to 235 packages (including CDLA-Permissive-2.0 roots), all MIT-compatible.

## Limits

- At-least-once tools only. A crash after a tool's effect and before its result is saved re-runs
  that call (`toolu_3` above). Recorded successes are never repeated; anything unrecorded may be.
  Mutating tools must deduplicate by the call id (the stable operation identity passed to the
  tool), as #76 requires for `retry_workflow`. Provider call ids carry no global uniqueness
  guarantee, so a production key should combine the Conversation and the call id; that key is
  unique only because the adapter refuses a new turn reusing a recorded call id (hand-edited state
  repeating an id across turns is not detected).
- Model calls are also at-least-once across the effect/save gap: a crash after the provider
  answered and before the turn is saved repeats the request (cost, not correctness, since a
  completion has no side effect).
- One provider wire (Anthropic Messages) and one model; no OpenAI Responses (`previous_response_id`,
  encrypted reasoning) or Gemini thought signatures exercised. Controlled peers prove wire
  behaviour, not provider acceptance or extraction quality.
- A truncated reply is a permanent failure at `max_tokens` 1024; nothing raises the budget or
  continues a cut turn. A real model will hit this on long answers, sooner with a catalogued
  Claude id, where Rig's injected adaptive thinking (also on date extraction) spends the same
  budget.
- Replay with thinking was proven only for the uncatalogued `spike-model`; a catalogued Claude
  id's injected thinking, beta header and server-side block dropping are unexercised beyond the
  request body.
- No retries in the loop: a retryable `ModelError` ends the run, and the workflow engine (#76)
  decides when to resume. No token-budget truncation, streaming, concurrency or SQLite storage.

## Alternatives if Rig is rejected

The ports would stay the same; only `rig_anthropic.rs` changes.

- A thin hand-written client per provider over `reqwest` + `serde_json`: full control of wire,
  continuation and error redaction, smaller dependency tree; costs writing and tracking each
  provider's format (Rig's value is exactly that tracking).
- Rig's wire types behind hex's own `driver::Transport`, to keep Rig's format knowledge but own
  transport and errors. Not tried here.
