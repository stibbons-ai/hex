# hex

Daniel's personal agentic assistant: reachable through messaging channels and running document workflows for his bookkeeping.

## Documents

**Intake**:
One accepted incoming email carrying zero or more eligible Documents; the unit the document workflow processes once. Not a batch result: Filing and Forwarding outcomes belong to each Document.
_Avoid_: Mail, job, batch

**Document**:
One file within an Intake that is a PDF, or an image that is not inline decoration (signatures, logos).
_Avoid_: Invoice (as umbrella term), attachment, scan, file

**Document date**:
The date printed on a Document, as opposed to the date it was received. A Document with no printed date is distinct from one whose date could not be extracted.
_Avoid_: Invoice date, received date

**Filing**:
Placing one Document under `YYYY-MM/<Category>/` by its Document date. Independent per Document: one Document's outcome never decides another's. Only a genuinely absent Document date allows falling back to the Intake's received date; a failed extraction is a failure, not a fallback. Filing records the fallback locally without sending an alert ([#93](https://github.com/stibbons-ai/hex/issues/93)).
_Avoid_: Saving, archiving

**Category**:
The bookkeeping bucket a Document is filed under.
_Avoid_: Type, folder

**ER** (Eingangsrechnung):
Category for incoming invoices and other received documents; currently the only Category. It comes from the mailbox the Intake arrived in, not from the Document's content.
_Avoid_: Incoming, inbound

**Forwarding**:
Handing one unchanged Document to an external bookkeeping system (SevDesk, paperless-ngx) in a separate email for each target. Independent of Filing: neither's outcome decides the other's. Success means the target accepted the handoff, not that it imported the Document.
_Avoid_: Sending, export

**Outbox**:
The folder where Filing places Documents, which are removed only after a byte-identical Archive copy is verified.
_Avoid_: Output folder, staging, export

**Archive**:
Daniel's bookkeeping folder in Proton Drive (`Buchhaltung`), the sole durable store for filed Documents.
_Avoid_: Buchhaltung, drive, destination

**Temporary copy**:
A copy of a Document kept for processing until it expires, distinct from copies in the Outbox or Archive, which this retention policy does not touch. See [#76](https://github.com/stibbons-ai/hex/issues/76).
_Avoid_: Backup, staging copy

**Run ID**:
Identifies one specific execution attempt, not the logical work. Use it to identify the failed run to retry.

**Failure report**:
A message to the Main channel about one actionable terminal failure, carrying its Run ID. Not sent for success, a transient failure that is retried, or a date fallback.
_Avoid_: Intake report, notification, alert

**Conversation**:
One direct-message root and its replies.
_Avoid_: Chat, session, thread (for the whole exchange)

**Main channel**:
The designated direct message (Slack or Signal) where hex reaches Daniel unprompted with proactive reports. Chat failures are not reported here; they stay in their own Conversation.
_Avoid_: Default channel, notification channel
