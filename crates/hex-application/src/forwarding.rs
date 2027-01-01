//! One Document, one target, one durably counted attempt before any external effect.

use std::fmt;
use std::time::Duration;

use hex_domain::{DocumentId, ForwardingFailure, ForwardingTarget, OccurredAt, RunId};

use crate::extraction::retention_cutoff;
use crate::{Clock, Document, DocumentReadError, DocumentStore, LedgerError, MailError};

const WAIT_MILLIS: [u64; 7] = [
    5_000, 60_000, 600_000, 3_600_000, 21_600_000, 86_400_000, 86_400_000,
];
pub const MAX_FORWARDING_ATTEMPTS: u8 = WAIT_MILLIS.len() as u8 + 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForwardingAttempt {
    pub run: RunId,
    pub count: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingForwarding {
    pub document: DocumentId,
    pub attempt: Option<ForwardingAttempt>,
    pub due: OccurredAt,
}

#[derive(Debug)]
pub enum PendingForwardingError {
    Document(DocumentId, LedgerError),
    Handoff(i64, LedgerError),
}

impl fmt::Display for PendingForwardingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Document(id, error) => write!(f, "{id}: {error}"),
            Self::Handoff(rowid, error) => write!(f, "(handoff rowid {rowid}): {error}"),
        }
    }
}

pub trait ForwardingStore {
    /// A snapshot ordered by due time. A corrupt row must not hide its siblings.
    fn pending_forwarding(
        &self,
        target: ForwardingTarget,
    ) -> Result<Vec<Result<PendingForwarding, PendingForwardingError>>, LedgerError>;

    /// Commits the count, new Run ID and crash-recovery due time before sending. Only the
    /// pending version from the snapshot may be replaced; a stale claim is `NotPending`.
    fn begin_forwarding(
        &self,
        target: ForwardingTarget,
        pending: PendingForwarding,
        run: RunId,
        now: OccurredAt,
        due: OccurredAt,
    ) -> Result<(), LedgerError>;

    /// Sets the next due time once an attempt ends retryably, including a storage read failure
    /// or a send ended by Stop. If no outcome is recorded, the due time from `begin_forwarding` applies.
    fn defer_forwarding(
        &self,
        target: ForwardingTarget,
        document: DocumentId,
        run: RunId,
        due: OccurredAt,
    ) -> Result<(), LedgerError>;

    /// Completes only the current pending run. `None` is confirmed SMTP handoff.
    fn finish_forwarding(
        &self,
        target: ForwardingTarget,
        document: DocumentId,
        run: RunId,
        failure: Option<ForwardingFailure>,
    ) -> Result<(), LedgerError>;
}

pub trait SendDocument {
    /// Success means a verified positive reply to the end of DATA, not delivery or import.
    fn send(
        &self,
        id: DocumentId,
        document: &Document<'_>,
        at: OccurredAt,
    ) -> Result<(), SendError>;
}

#[derive(Debug)]
pub enum SendCause {
    Connection(MailError),
    Reply { stage: &'static str, code: u16 },
}

impl fmt::Display for SendCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connection(error) => error.fmt(f),
            Self::Reply { stage, code } => write!(f, "{stage}: reply {code}"),
        }
    }
}

#[derive(Debug)]
pub enum SendError {
    Transient(SendCause),
    Uncertain(SendCause),
    Unauthorized { stage: &'static str, code: u16 },
    Rejected { stage: &'static str, code: u16 },
    TargetRefused { stage: &'static str, code: u16 },
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transient(cause) => cause.fmt(f),
            Self::Uncertain(cause) => write!(f, "{cause} (acceptance uncertain)"),
            Self::Unauthorized { stage, code }
            | Self::Rejected { stage, code }
            | Self::TargetRefused { stage, code } => SendCause::Reply { stage, code: *code }.fmt(f),
        }
    }
}

#[derive(Debug)]
pub enum ForwardingError {
    Read(LedgerError),
    Send(SendError),
}

impl fmt::Display for ForwardingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => error.fmt(f),
            Self::Send(error) => error.fmt(f),
        }
    }
}

#[derive(Debug)]
pub enum ForwardingOutcome {
    Succeeded,
    Retry {
        due: OccurredAt,
        error: ForwardingError,
    },
    Failed {
        failure: ForwardingFailure,
        error: Option<ForwardingError>,
    },
}

/// The store refused a write; `NotPending` means the Document may already be finished.
#[derive(Debug)]
pub struct UnrecordedForwarding {
    pub run: RunId,
    /// What could not be recorded; `None` if the attempt could not be counted and never ran.
    pub outcome: Option<ForwardingOutcome>,
    pub error: LedgerError,
}

impl fmt::Display for UnrecordedForwarding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.outcome {
            None => f.write_str("not attempted")?,
            Some(ForwardingOutcome::Succeeded) => {
                f.write_str("SMTP handoff confirmed but not recorded, may be sent again")?;
            }
            Some(ForwardingOutcome::Retry { error, .. }) => {
                write!(f, "{error}; retry not recorded")?;
            }
            Some(ForwardingOutcome::Failed { failure, error }) => {
                write!(f, "{failure}")?;
                if let Some(error) = error {
                    write!(f, "; {error}")?;
                }
                f.write_str("; failure not recorded")?;
            }
        }
        write!(f, ": {}", self.error)
    }
}

pub struct ForwardDocument<'a> {
    pub store: &'a dyn ForwardingStore,
    pub documents: &'a dyn DocumentStore,
    pub sender: &'a dyn SendDocument,
    pub clock: &'a dyn Clock,
    pub target: ForwardingTarget,
    pub retention: Duration,
}

impl ForwardDocument<'_> {
    pub fn forward(
        &self,
        pending: PendingForwarding,
    ) -> Result<(RunId, ForwardingOutcome), UnrecordedForwarding> {
        use ForwardingFailure as Failure;
        let count = pending.attempt.map_or(0, |attempt| attempt.count);
        let failed = |failure, error| ForwardingOutcome::Failed { failure, error };
        let document = pending.document;
        let (run, outcome) = if let Some(attempt) =
            pending.attempt.filter(|_| count >= MAX_FORWARDING_ATTEMPTS)
        {
            (attempt.run, failed(Failure::Exhausted, None))
        } else {
            let run = RunId::generate();
            let now = self.clock.now();
            let delay = WAIT_MILLIS.get(usize::from(count)).copied();
            self.store
                .begin_forwarding(
                    self.target,
                    pending,
                    run,
                    now,
                    after(now, delay.unwrap_or(0)),
                )
                .map_err(|error| UnrecordedForwarding {
                    run,
                    outcome: None,
                    error,
                })?;
            let retry = |error| match delay {
                Some(delay) => ForwardingOutcome::Retry {
                    due: after(self.clock.now(), delay),
                    error,
                },
                None => failed(Failure::Exhausted, Some(error)),
            };
            let outcome = match self.documents.get(document) {
                Err(DocumentReadError::Expired(_)) => failed(Failure::Expired, None),
                Err(DocumentReadError::Storage(error)) => retry(ForwardingError::Read(error)),
                Ok(None) => failed(Failure::Missing, None),
                Ok(Some(stored))
                    if retention_cutoff(now, self.retention)
                        .is_some_and(|cutoff| stored.stored_at <= cutoff) =>
                {
                    failed(Failure::Expired, None)
                }
                Ok(Some(stored)) => match self.sender.send(document, &stored.document, now) {
                    Ok(()) => ForwardingOutcome::Succeeded,
                    Err(error) => match error {
                        SendError::Unauthorized { .. } => {
                            failed(Failure::Unauthorized, Some(ForwardingError::Send(error)))
                        }
                        SendError::Rejected { .. } => {
                            failed(Failure::Rejected, Some(ForwardingError::Send(error)))
                        }
                        SendError::Transient(_)
                        | SendError::Uncertain(_)
                        | SendError::TargetRefused { .. } => retry(ForwardingError::Send(error)),
                    },
                },
            };
            (run, outcome)
        };
        let write = match &outcome {
            ForwardingOutcome::Succeeded => {
                self.store
                    .finish_forwarding(self.target, document, run, None)
            }
            ForwardingOutcome::Failed { failure, .. } => {
                self.store
                    .finish_forwarding(self.target, document, run, Some(*failure))
            }
            ForwardingOutcome::Retry { due, .. } => {
                self.store
                    .defer_forwarding(self.target, document, run, *due)
            }
        };
        match write {
            Ok(()) => Ok((run, outcome)),
            Err(error) => Err(UnrecordedForwarding {
                run,
                outcome: Some(outcome),
                error,
            }),
        }
    }
}

fn after(now: OccurredAt, millis: u64) -> OccurredAt {
    OccurredAt::from_unix_millis(now.unix_millis().saturating_add(millis))
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use hex_domain::{DocumentType, IntakeId, PartPosition};

    use super::*;
    use crate::{ConnectionCause, DocumentExpired, DocumentStoreError, StoredDocument};

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Count(RunId, u64),
        Read,
        Send,
        Defer(u64),
        Finish(Option<ForwardingFailure>),
    }

    #[derive(Default)]
    struct Fixture {
        events: RefCell<Vec<Event>>,
        time: Cell<u64>,
        stored_at: Option<u64>,
        send: Option<fn() -> SendError>,
        read: Read,
        refuse_count: bool,
        refuse_write: bool,
    }

    #[derive(Default)]
    enum Read {
        #[default]
        Present,
        Missing,
        Expired,
        Unreadable,
    }

    impl Fixture {
        fn forward(&self, count: u8) -> Result<(RunId, ForwardingOutcome), UnrecordedForwarding> {
            let clock = self;
            ForwardDocument {
                store: self,
                documents: self,
                sender: self,
                clock,
                target: ForwardingTarget::SevDesk,
                retention: Duration::from_secs(1),
            }
            .forward(PendingForwarding {
                document: DocumentId::derive(IntakeId::derive(b"fixture"), PartPosition::new(1)),
                attempt: (count != 0).then(|| ForwardingAttempt {
                    run: RunId::generate(),
                    count,
                }),
                due: clock.now(),
            })
        }
    }

    impl Clock for Fixture {
        fn now(&self) -> OccurredAt {
            OccurredAt::from_unix_millis(self.time.get())
        }
    }

    impl ForwardingStore for Fixture {
        fn pending_forwarding(
            &self,
            _: ForwardingTarget,
        ) -> Result<Vec<Result<PendingForwarding, PendingForwardingError>>, LedgerError> {
            unreachable!("worker, not use case, lists pending Documents")
        }
        fn begin_forwarding(
            &self,
            _: ForwardingTarget,
            _: PendingForwarding,
            run: RunId,
            _: OccurredAt,
            due: OccurredAt,
        ) -> Result<(), LedgerError> {
            if self.refuse_count {
                return Err(LedgerError::InUse);
            }
            self.events
                .borrow_mut()
                .push(Event::Count(run, due.unix_millis()));
            Ok(())
        }
        fn defer_forwarding(
            &self,
            _: ForwardingTarget,
            _: DocumentId,
            _: RunId,
            due: OccurredAt,
        ) -> Result<(), LedgerError> {
            if self.refuse_write {
                return Err(LedgerError::InUse);
            }
            self.events
                .borrow_mut()
                .push(Event::Defer(due.unix_millis()));
            Ok(())
        }
        fn finish_forwarding(
            &self,
            _: ForwardingTarget,
            _: DocumentId,
            _: RunId,
            failure: Option<ForwardingFailure>,
        ) -> Result<(), LedgerError> {
            if self.refuse_write {
                return Err(LedgerError::InUse);
            }
            self.events.borrow_mut().push(Event::Finish(failure));
            Ok(())
        }
    }

    impl DocumentStore for Fixture {
        fn get(&self, document: DocumentId) -> Result<Option<StoredDocument>, DocumentReadError> {
            self.events.borrow_mut().push(Event::Read);
            let stored_at = self
                .stored_at
                .map_or_else(|| self.now(), OccurredAt::from_unix_millis);
            match self.read {
                Read::Present => Ok(Some(StoredDocument {
                    stored_at,
                    document: Document {
                        kind: DocumentType::Pdf,
                        name: None,
                        bytes: b"unchanged".as_slice().into(),
                    },
                })),
                Read::Missing => Ok(None),
                Read::Expired => Err(DocumentReadError::Expired(DocumentExpired {
                    document,
                    stored_at,
                })),
                Read::Unreadable => Err(DocumentReadError::Storage(LedgerError::InUse)),
            }
        }
        fn put(
            &self,
            _: DocumentId,
            _: &Document<'_>,
            _: OccurredAt,
        ) -> Result<(), DocumentStoreError> {
            unreachable!("Forwarding does not write Documents")
        }
        fn purge_through(&self, _: OccurredAt) -> Result<usize, LedgerError> {
            unreachable!("Forwarding does not purge Documents")
        }
    }

    impl SendDocument for Fixture {
        fn send(
            &self,
            _: DocumentId,
            document: &Document<'_>,
            _: OccurredAt,
        ) -> Result<(), SendError> {
            assert_eq!(document.bytes.as_ref(), b"unchanged");
            self.events.borrow_mut().push(Event::Send);
            self.time.set(self.time.get() + 42);
            self.send.map_or(Ok(()), |error| Err(error()))
        }
    }

    fn closed() -> SendCause {
        SendCause::Connection(MailError::Connection {
            during: "test send",
            cause: ConnectionCause::Closed,
        })
    }

    fn uncertain() -> SendError {
        SendError::Uncertain(closed())
    }

    #[test]
    fn counts_before_reading_and_sending_and_records_success_last() {
        let fake = Fixture::default();
        let (run, outcome) = fake.forward(0).unwrap();
        assert!(matches!(outcome, ForwardingOutcome::Succeeded));
        assert_eq!(
            *fake.events.borrow(),
            [
                Event::Count(run, 5_000),
                Event::Read,
                Event::Send,
                Event::Finish(None)
            ]
        );
    }

    #[test]
    fn forwarding_expires_readable_documents_at_the_inclusive_cutoff() {
        for (now, stored_at, expired) in [(1500, 500, true), (1500, 501, false), (999, 0, false)] {
            let fake = Fixture {
                time: Cell::new(now),
                stored_at: Some(stored_at),
                ..Fixture::default()
            };
            let (run, outcome) = fake.forward(0).unwrap();
            let mut events = vec![Event::Count(run, now + 5_000), Event::Read];
            if expired {
                assert!(matches!(
                    outcome,
                    ForwardingOutcome::Failed {
                        failure: ForwardingFailure::Expired,
                        error: None,
                    }
                ));
                events.push(Event::Finish(Some(ForwardingFailure::Expired)));
            } else {
                assert!(matches!(outcome, ForwardingOutcome::Succeeded));
                events.extend([Event::Send, Event::Finish(None)]);
            }
            assert_eq!(*fake.events.borrow(), events);
        }
    }

    #[test]
    fn a_refused_count_neither_reads_nor_sends() {
        let fake = Fixture {
            refuse_count: true,
            ..Fixture::default()
        };
        let error = fake.forward(0).unwrap_err();
        assert!(error.outcome.is_none());
        assert_eq!(
            error.to_string(),
            "not attempted: the state is in use by another process"
        );
        assert!(fake.events.borrow().is_empty());
    }

    #[test]
    fn an_unrecorded_outcome_is_returned_with_the_store_error() {
        for (send, expected) in [
            (
                None,
                "SMTP handoff confirmed but not recorded, may be sent again",
            ),
            (
                Some(uncertain as fn() -> SendError),
                "cannot test send: closed by the server (acceptance uncertain); retry not recorded",
            ),
            (
                Some(|| SendError::Unauthorized {
                    stage: "SMTP AUTH",
                    code: 535,
                }),
                "credentials refused; SMTP AUTH: reply 535; failure not recorded",
            ),
        ] {
            let fake = Fixture {
                send,
                refuse_write: true,
                ..Fixture::default()
            };
            let error = fake.forward(0).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("{expected}: the state is in use by another process")
            );
            assert!(matches!(
                (send.map(|error| error()), &error.outcome),
                (None, Some(ForwardingOutcome::Succeeded))
                    | (
                        Some(SendError::Uncertain(_)),
                        Some(ForwardingOutcome::Retry { .. })
                    )
                    | (
                        Some(SendError::Unauthorized { .. }),
                        Some(ForwardingOutcome::Failed {
                            failure: ForwardingFailure::Unauthorized,
                            ..
                        })
                    )
            ));
            assert_eq!(
                *fake.events.borrow(),
                [Event::Count(error.run, 5_000), Event::Read, Event::Send]
            );
        }
    }

    #[test]
    fn smtp_reply_diagnostics_name_the_protocol_once() {
        let error = SendError::Unauthorized {
            stage: "SMTP AUTH",
            code: 535,
        };
        assert_eq!(error.to_string(), "SMTP AUTH: reply 535");
    }

    #[test]
    fn retry_schedule_and_final_attempt_survive_slow_sends() {
        let expected = [
            5_000, 60_000, 600_000, 3_600_000, 21_600_000, 86_400_000, 86_400_000,
        ];
        for (used, delay) in (0..).zip(expected) {
            let fake = Fixture {
                send: Some(uncertain),
                ..Fixture::default()
            };
            let (run, result) = fake.forward(used).unwrap();
            assert!(
                matches!(result, ForwardingOutcome::Retry { due, .. } if due.unix_millis() == delay + 42)
            );
            assert_eq!(
                *fake.events.borrow(),
                [
                    Event::Count(run, delay),
                    Event::Read,
                    Event::Send,
                    Event::Defer(delay + 42)
                ]
            );
        }
        let exhausted = Some(ForwardingFailure::Exhausted);
        for count in [7, 8] {
            let fake = Fixture {
                send: Some(|| SendError::Transient(closed())),
                ..Fixture::default()
            };
            let (run, result) = fake.forward(count).unwrap();
            assert!(matches!(
                result,
                ForwardingOutcome::Failed {
                    failure: ForwardingFailure::Exhausted,
                    ..
                }
            ));
            if count == 7 {
                assert_eq!(
                    *fake.events.borrow(),
                    [
                        Event::Count(run, 0),
                        Event::Read,
                        Event::Send,
                        Event::Finish(exhausted)
                    ]
                );
            } else {
                assert_eq!(*fake.events.borrow(), [Event::Finish(exhausted)]);
            }
        }
    }

    #[test]
    fn missing_or_expired_bytes_fail_and_storage_errors_defer_without_smtp() {
        for (read, expected) in [
            (
                Read::Missing,
                Event::Finish(Some(ForwardingFailure::Missing)),
            ),
            (
                Read::Expired,
                Event::Finish(Some(ForwardingFailure::Expired)),
            ),
            (Read::Unreadable, Event::Defer(5_000)),
        ] {
            let fake = Fixture {
                read,
                ..Fixture::default()
            };
            let (run, _) = fake.forward(0).unwrap();
            assert_eq!(
                *fake.events.borrow(),
                [Event::Count(run, 5_000), Event::Read, expected]
            );
        }
    }
}
