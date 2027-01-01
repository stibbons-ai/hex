# Checkpoint assistant work in SQLite

## Context

[#76](https://github.com/stibbons-ai/hex/issues/76) calls for durable assistant work without a broker. [#98](https://github.com/stibbons-ai/hex/issues/98) needs each accepted question to resume at its first unrecorded step. The [durable tool replay experiment](../../spikes/83-durable-tool-replay/FINDINGS.md) found that a journal reuses recorded results but cannot prevent an external effect from repeating between execution and the checkpoint.

## Decision

Use the existing private Conversation database for questions, turns, ordered calls and outcomes, the reply state, and attempt counts. The application owns the loop. Workers take the oldest pending message of each idle Conversation, with up to four active Conversations. A tool gets an application-owned identity derived from message, turn and call position; an effect owner uses it to deduplicate a repeated attempt.

## Options

- **Restate:** durable execution and deployment pinning, but another supervised service and store. It still needs effect-owner deduplication.
- **Durare:** embedded SQLite journal, but adds a workflow dependency and does not remove the need for Conversation history or effect-owner deduplication.
- **Hex-owned rows (chosen):** one store and explicit step boundaries for this loop. Hex owns the schema and upgrade and must test recovery itself.

## Consequences

Restart reuses recorded turns and outcomes. Checkpoint writes can be retried after an uncertain commit without replacing their content or charging another attempt. Posting attempts are bounded: a lost response or a termination before closing can repeat a reply, and terminations between every reservation and its send can deliver none. While storage cannot record a terminal failure, no apology is posted; after recovery, posting still requires a counted attempt.

If hex cannot check whether it already has a Slack message, it neither acknowledges nor apologises. By default, Slack redelivers up to three times within a few minutes. If the check keeps failing, a new question is lost without a reply; only the log shows the failure.

Slack acceptance is checked again after a commit error; if that read also fails, a user can get an apology and eventually an answer. One worker attempts acceptance-failure apologies after acknowledgement, with up to 1024 waiting. It drops and logs overflow and work not started within 10 seconds of observing shutdown. Only if the worker is unavailable does the receiver post directly, delaying later acknowledgements by up to one API deadline per apology.

The existing v1 history is upgraded without reopening legacy questions. The private file retains provider continuation data, including thinking blocks; changing the configured model rebuilds history from the neutral fields. No production tool is enabled by this decision.
