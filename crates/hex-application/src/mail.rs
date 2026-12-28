//! Accepting mail durably before moving it out of INBOX.
//!
//! A delivery leaves INBOX only after its outcome is committed: exact raw bytes and pending
//! Intake work for a new Intake, a link to the existing Intake for a repeat
//! ([`Placement::Accepted`]), or a definitive refusal with its Run ID
//! ([`Placement::Failed`]). A crash or lost response after that commit can leave a MOVE
//! unconfirmed. If the delivery is still listed in INBOX, the next attempt finds the record
//! and only moves it. A failure before commit leaves the delivery untouched.

use std::error::Error;
use std::fmt;
use std::io;

use hex_domain::{
    AcceptanceFailed, Category, EventId, IntakeAccepted, IntakeId, MailDelivery, MailSource,
    Placement, Refusal, RunId,
};

use crate::{Clock, LedgerError};

/// A delivery in INBOX and the size the server reports for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listed {
    pub delivery: MailDelivery,
    pub size: u64,
}

/// Why the mailbox failed. Carries no server text, which may quote mail or credentials.
#[derive(Debug)]
pub enum MailError {
    /// The connection failed or ended while doing `during`; the session is unusable.
    Connection {
        during: &'static str,
        cause: ConnectionCause,
    },
    /// The server refused `during` (IMAP `NO` or `BAD`); the session stays usable.
    Refused { during: &'static str },
    /// The server refused the credentials.
    Authentication,
    /// The server lacks a capability hex requires, such as `MOVE`.
    Unsupported(&'static str),
    /// The email is larger than the limit; the session is unusable, as its bytes were not read.
    TooLarge { size: u64 },
    /// The server listed the email with a size out of range; the session stays usable.
    InvalidSize,
    /// The server sent an empty body for an email listed as nonempty; the session stays usable.
    EmptyBody,
    /// The service is shutting down.
    Stopped,
}

/// Why a connection failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionCause {
    /// No complete answer within the time bound.
    TimedOut,
    /// The server closed the connection.
    Closed,
    /// A socket operation failed.
    Io(io::ErrorKind),
    /// TLS failed, for example an untrusted certificate.
    Tls,
    /// The server's answer did not follow the protocol hex speaks.
    Protocol,
}

impl MailError {
    /// Whether the session can no longer be used.
    pub fn ends_session(&self) -> bool {
        !matches!(
            self,
            Self::Refused { .. } | Self::InvalidSize | Self::EmptyBody
        )
    }
}

impl fmt::Display for ConnectionCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => f.write_str("timed out"),
            Self::Closed => f.write_str("closed by the server"),
            Self::Io(kind) => write!(f, "{kind}"),
            Self::Tls => f.write_str("TLS failed"),
            Self::Protocol => f.write_str("unexpected server response"),
        }
    }
}

impl fmt::Display for MailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connection { during, cause } => write!(f, "cannot {during}: {cause}"),
            Self::Refused { during } => write!(f, "the server refused to {during}"),
            Self::Authentication => f.write_str("the server refused the credentials"),
            Self::Unsupported(capability) => {
                write!(
                    f,
                    "the server does not support {capability}; nothing is moved"
                )
            }
            Self::TooLarge { size } => write!(f, "the email has {size} bytes"),
            Self::InvalidSize => {
                f.write_str("cannot accept the email: the server listed an invalid size")
            }
            Self::EmptyBody => f.write_str(
                "cannot fetch the email: the server sent an empty body for an email listed as \
                 nonempty",
            ),
            Self::Stopped => f.write_str("stopped"),
        }
    }
}

impl Error for MailError {}

/// One authenticated session with the configured mailbox's INBOX selected.
pub trait InboxSession {
    /// Every delivery in INBOX, read or unread, under the selected UIDVALIDITY.
    fn list(&mut self) -> Result<Vec<Listed>, MailError>;

    /// The delivery's exact raw bytes, without changing its flags. [`MailError::TooLarge`] if
    /// it has more than `limit` bytes.
    fn fetch(&mut self, delivery: MailDelivery, limit: u64) -> Result<Vec<u8>, MailError>;

    /// Moves the delivery, flags unchanged, to `placement`'s folder with IMAP MOVE; refuses a
    /// delivery from another UIDVALIDITY than the selected one.
    fn move_to(&mut self, delivery: MailDelivery, placement: Placement) -> Result<(), MailError>;

    /// Blocks until new mail may have arrived or a rescan is due.
    fn wait(&mut self) -> Result<(), MailError>;
}

/// A delivery's recorded outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    /// The delivery belongs to the stored Intake `intake`, whose current attempt is `run`.
    Accepted {
        intake: IntakeId,
        run: RunId,
        category: Category,
        repeat: bool,
    },
    /// Refused for good; `run` names the failure.
    Failed { run: RunId, refusal: Refusal },
}

impl Recorded {
    pub fn placement(self) -> Placement {
        match self {
            Self::Accepted { .. } => Placement::Accepted,
            Self::Failed { .. } => Placement::Failed,
        }
    }
}

/// Durable outcomes of deliveries, at most one per source and delivery.
pub trait IntakeStore {
    /// The delivery's recorded outcome, if any.
    fn recorded(
        &self,
        source: &MailSource,
        delivery: MailDelivery,
    ) -> Result<Option<Recorded>, LedgerError>;

    /// Atomically returns the delivery's recorded outcome, records a repeat against its
    /// existing Intake, or stores `raw` with a new pending Intake and appends `accepted`.
    fn accept(
        &self,
        source: &MailSource,
        accepted: &IntakeAccepted,
        raw: &[u8],
    ) -> Result<Recorded, LedgerError>;

    /// Atomically: unless the delivery already has an outcome, records the refusal and appends
    /// `failed`. Returns the delivery's outcome, new or earlier.
    fn refuse(
        &self,
        source: &MailSource,
        failed: &AcceptanceFailed,
    ) -> Result<Recorded, LedgerError>;
}

/// Why accepting and moving a delivery did not complete.
#[derive(Debug)]
pub enum AcceptFailed {
    /// Nothing was recorded: the mailbox failed first.
    Mail(MailError),
    /// Nothing was recorded: the store failed.
    Store(LedgerError),
    /// Nothing was recorded: the store failed to record a refusal after `cause`, here
    /// [`MailError::TooLarge`], spent the session.
    Spent {
        store: LedgerError,
        cause: MailError,
    },
    /// The outcome is recorded, but movement was refused, unconfirmed, or not attempted
    /// because [`MailError::TooLarge`] spent the session.
    MoveUnconfirmed {
        recorded: Recorded,
        cause: MailError,
    },
}

impl From<LedgerError> for AcceptFailed {
    fn from(e: LedgerError) -> Self {
        Self::Store(e)
    }
}

impl AcceptFailed {
    /// Whether a lost connection means the MOVE may already have taken effect.
    pub fn move_uncertain(&self) -> bool {
        matches!(
            self,
            Self::MoveUnconfirmed {
                cause: MailError::Connection { .. },
                ..
            }
        )
    }

    /// Whether the session can no longer be used.
    pub fn ends_session(&self) -> bool {
        match self {
            Self::Mail(e) | Self::MoveUnconfirmed { cause: e, .. } => e.ends_session(),
            Self::Store(_) => false,
            Self::Spent { .. } => true,
        }
    }
}

impl fmt::Display for AcceptFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mail(e) => e.fmt(f),
            Self::Store(e) => e.fmt(f),
            Self::Spent { store, cause } => write!(f, "{store} (session spent: {cause})"),
            Self::MoveUnconfirmed { recorded, cause } => {
                match recorded {
                    Recorded::Accepted {
                        intake,
                        repeat: true,
                        ..
                    } => write!(f, "repeat delivery for Intake {intake}")?,
                    Recorded::Accepted { intake, .. } => write!(f, "Intake {intake}")?,
                    Recorded::Failed { run, .. } => write!(f, "failed run {run}")?,
                }
                let movement = if self.move_uncertain() {
                    "MOVE outcome is uncertain"
                } else {
                    "not moved"
                };
                write!(f, " is recorded, but {movement}: {cause}")
            }
        }
    }
}

impl Error for AcceptFailed {}

/// Accepts one delivery of the configured mailbox, whose mail is always `category`.
pub struct AcceptMail<'a> {
    store: &'a dyn IntakeStore,
    clock: &'a dyn Clock,
    source: &'a MailSource,
    category: Category,
    limit: u64,
}

impl<'a> AcceptMail<'a> {
    /// `limit`: the largest email accepted, in bytes.
    pub fn new(
        store: &'a dyn IntakeStore,
        clock: &'a dyn Clock,
        source: &'a MailSource,
        category: Category,
        limit: u64,
    ) -> Self {
        Self {
            store,
            clock,
            source,
            category,
            limit,
        }
    }

    /// Records the delivery's outcome, unless recorded earlier, then moves it accordingly.
    pub fn accept(
        &self,
        inbox: &mut dyn InboxSession,
        listed: Listed,
    ) -> Result<Recorded, AcceptFailed> {
        let delivery = listed.delivery;
        let recorded = match self.store.recorded(self.source, delivery)? {
            Some(recorded) => recorded,
            // No mailbox reports such a size (IMAP's number64 ends at i64::MAX): it is invalid
            // data, which leaves the email in INBOX, not an email too large.
            None if i64::try_from(listed.size).is_err() => {
                return Err(AcceptFailed::Mail(MailError::InvalidSize));
            }
            None if listed.size > self.limit => self.refuse(delivery, listed.size)?,
            None => match inbox.fetch(delivery, self.limit) {
                // The literal is self-delimiting, so its bytes are the email even when some
                // servers (Exchange) list another RFC822.SIZE; an empty one for a nonempty
                // listing is not certainly the email.
                Ok(raw) if raw.is_empty() && listed.size > 0 => {
                    return Err(AcceptFailed::Mail(MailError::EmptyBody));
                }
                Ok(raw) => {
                    let accepted = IntakeAccepted {
                        id: EventId::generate(),
                        intake: IntakeId::derive(&raw),
                        run: RunId::generate(),
                        delivery,
                        category: self.category,
                        at: self.clock.now(),
                    };
                    self.store.accept(self.source, &accepted, &raw)?
                }
                Err(MailError::TooLarge { size }) => {
                    let cause = MailError::TooLarge { size };
                    return Err(match self.refuse(delivery, size) {
                        Ok(recorded) => AcceptFailed::MoveUnconfirmed { recorded, cause },
                        Err(store) => AcceptFailed::Spent { store, cause },
                    });
                }
                Err(e) => return Err(AcceptFailed::Mail(e)),
            },
        };
        inbox
            .move_to(delivery, recorded.placement())
            .map_err(|cause| AcceptFailed::MoveUnconfirmed { recorded, cause })?;
        Ok(recorded)
    }

    fn refuse(&self, delivery: MailDelivery, size: u64) -> Result<Recorded, LedgerError> {
        let failed = AcceptanceFailed {
            id: EventId::generate(),
            run: RunId::generate(),
            delivery,
            refusal: Refusal::TooLarge {
                size,
                limit: self.limit,
            },
            at: self.clock.now(),
        };
        self.store.refuse(self.source, &failed)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use hex_domain::{OccurredAt, Uid, UidValidity};

    use super::*;
    use crate::StorageCause;

    const LIMIT: u64 = 100;

    fn delivery(uid: u32) -> MailDelivery {
        MailDelivery {
            validity: UidValidity::new(7).unwrap(),
            uid: Uid::new(uid).unwrap(),
        }
    }

    #[derive(Debug, PartialEq)]
    enum Call {
        Fetch(MailDelivery),
        Move(MailDelivery, Placement),
    }

    /// An inbox whose fetches return `raw` (or fail) and whose moves succeed unless refused.
    #[derive(Default)]
    struct FakeInbox {
        calls: Vec<Call>,
        fetch_fails: bool,
        move_refused: bool,
        empty_body: bool,
    }

    impl InboxSession for FakeInbox {
        fn list(&mut self) -> Result<Vec<Listed>, MailError> {
            unreachable!()
        }

        fn fetch(&mut self, delivery: MailDelivery, limit: u64) -> Result<Vec<u8>, MailError> {
            self.calls.push(Call::Fetch(delivery));
            if self.fetch_fails {
                return Err(MailError::Connection {
                    during: "fetch the email",
                    cause: ConnectionCause::TimedOut,
                });
            }
            let len = if self.empty_body {
                0
            } else {
                delivery.uid.get()
            };
            let raw = vec![b'x'; len as usize];
            if raw.len() as u64 > limit {
                return Err(MailError::TooLarge {
                    size: raw.len() as u64,
                });
            }
            Ok(raw)
        }

        fn move_to(&mut self, delivery: MailDelivery, to: Placement) -> Result<(), MailError> {
            self.calls.push(Call::Move(delivery, to));
            if self.move_refused {
                return Err(MailError::Refused {
                    during: "move the email",
                });
            }
            Ok(())
        }

        fn wait(&mut self) -> Result<(), MailError> {
            unreachable!()
        }
    }

    /// A store in memory that can refuse every write.
    #[derive(Default)]
    struct FakeStore {
        outcomes: RefCell<Vec<(MailDelivery, Recorded, Vec<u8>)>>,
        broken: bool,
    }

    impl FakeStore {
        fn write(
            &self,
            delivery: MailDelivery,
            new: Recorded,
            raw: &[u8],
        ) -> Result<Recorded, LedgerError> {
            if self.broken {
                return Err(LedgerError::Storage {
                    during: "accept the email",
                    cause: StorageCause::Full,
                });
            }
            if let Some(earlier) = self.recorded(&source(), delivery)? {
                return Ok(earlier);
            }
            self.outcomes
                .borrow_mut()
                .push((delivery, new, raw.to_vec()));
            Ok(new)
        }
    }

    impl IntakeStore for FakeStore {
        fn recorded(
            &self,
            _: &MailSource,
            delivery: MailDelivery,
        ) -> Result<Option<Recorded>, LedgerError> {
            Ok(self
                .outcomes
                .borrow()
                .iter()
                .find(|(d, ..)| *d == delivery)
                .map(|(_, recorded, _)| *recorded))
        }

        fn accept(
            &self,
            _: &MailSource,
            accepted: &IntakeAccepted,
            raw: &[u8],
        ) -> Result<Recorded, LedgerError> {
            let new = Recorded::Accepted {
                intake: accepted.intake,
                run: accepted.run,
                category: accepted.category,
                repeat: false,
            };
            self.write(accepted.delivery, new, raw)
        }

        fn refuse(
            &self,
            _: &MailSource,
            failed: &AcceptanceFailed,
        ) -> Result<Recorded, LedgerError> {
            let new = Recorded::Failed {
                run: failed.run,
                refusal: failed.refusal,
            };
            self.write(failed.delivery, new, &[])
        }
    }

    struct Epoch;

    impl Clock for Epoch {
        fn now(&self) -> OccurredAt {
            OccurredAt::from_unix_millis(0)
        }
    }

    fn source() -> MailSource {
        MailSource::new("hex", "imap.example.com", 993)
    }

    fn accept(
        store: &FakeStore,
        inbox: &mut FakeInbox,
        uid: u32,
        size: u64,
    ) -> Result<Recorded, AcceptFailed> {
        let source = source();
        AcceptMail::new(store, &Epoch, &source, Category::Er, LIMIT).accept(
            inbox,
            Listed {
                delivery: delivery(uid),
                size,
            },
        )
    }

    #[test]
    fn mail_moves_to_accepted_only_after_its_bytes_and_intake_are_stored() {
        let store = FakeStore::default();
        let mut inbox = FakeInbox::default();
        let recorded = accept(&store, &mut inbox, 5, 5).unwrap();
        assert!(matches!(
            recorded,
            Recorded::Accepted {
                category: Category::Er,
                ..
            }
        ));
        assert_eq!(store.outcomes.borrow()[0].2, b"xxxxx");
        assert_eq!(
            inbox.calls,
            [
                Call::Fetch(delivery(5)),
                Call::Move(delivery(5), Placement::Accepted)
            ]
        );
    }

    #[test]
    fn a_failed_commit_or_fetch_moves_nothing() {
        let broken = FakeStore {
            broken: true,
            ..FakeStore::default()
        };
        let mut inbox = FakeInbox::default();
        let failed = accept(&broken, &mut inbox, 5, 5).unwrap_err();
        assert!(matches!(failed, AcceptFailed::Store(_)), "{failed:?}");
        assert!(!failed.ends_session());
        // Too large, but the refusal cannot be recorded either: nothing moves.
        assert!(matches!(
            accept(&broken, &mut inbox, 500, 500),
            Err(AcceptFailed::Store(_))
        ));
        // Listed small but fetched too large, which spent the session: it must end too.
        let spent = accept(&broken, &mut inbox, 150, 10).unwrap_err();
        assert!(
            matches!(
                spent,
                AcceptFailed::Spent {
                    store: LedgerError::Storage { .. },
                    cause: MailError::TooLarge { size: 150 }
                }
            ) && spent.ends_session(),
            "{spent:?}"
        );
        assert_eq!(
            inbox.calls,
            [Call::Fetch(delivery(5)), Call::Fetch(delivery(150))]
        );

        let store = FakeStore::default();
        let mut stalled = FakeInbox {
            fetch_fails: true,
            ..FakeInbox::default()
        };
        let failed = accept(&store, &mut stalled, 5, 5).unwrap_err();
        assert!(matches!(failed, AcceptFailed::Mail(_)) && failed.ends_session());
        assert!(store.outcomes.borrow().is_empty());
        assert_eq!(stalled.calls, [Call::Fetch(delivery(5))]);
    }

    #[test]
    fn oversized_mail_is_refused_durably_then_moved_to_failed() {
        let store = FakeStore::default();
        let mut inbox = FakeInbox::default();
        // Over the limit by its listed size: never fetched.
        let listed = accept(&store, &mut inbox, 7, LIMIT + 1).unwrap();
        // Listed small, but its body is over the limit: refused, then moved by the next
        // attempt, as the session is spent.
        let failed = accept(&store, &mut inbox, 150, 10).unwrap_err();
        assert!(failed.ends_session());
        let AcceptFailed::MoveUnconfirmed {
            recorded: fetched,
            cause: MailError::TooLarge { size: 150 },
        } = failed
        else {
            panic!("{failed:?}");
        };
        assert_eq!(accept(&store, &mut inbox, 150, 10).unwrap(), fetched);
        assert!(matches!(
            listed,
            Recorded::Failed {
                refusal: Refusal::TooLarge {
                    size: 101,
                    limit: LIMIT
                },
                ..
            }
        ));
        assert!(matches!(
            fetched,
            Recorded::Failed {
                refusal: Refusal::TooLarge {
                    size: 150,
                    limit: LIMIT
                },
                ..
            }
        ));
        assert_eq!(
            inbox.calls,
            [
                Call::Move(delivery(7), Placement::Failed),
                Call::Fetch(delivery(150)),
                Call::Move(delivery(150), Placement::Failed),
            ]
        );
        assert_eq!(store.outcomes.borrow().len(), 2);
    }

    #[test]
    fn an_email_of_exactly_the_limit_is_accepted_and_one_byte_more_refused() {
        let store = FakeStore::default();
        let mut inbox = FakeInbox::default();
        let exact = u32::try_from(LIMIT).unwrap();
        let recorded = accept(&store, &mut inbox, exact, LIMIT).unwrap();
        assert!(
            matches!(recorded, Recorded::Accepted { .. }),
            "{recorded:?}"
        );
        assert_eq!(store.outcomes.borrow()[0].2.len() as u64, LIMIT);
        let over = accept(&store, &mut inbox, exact + 1, LIMIT + 1).unwrap();
        assert!(
            matches!(
                over,
                Recorded::Failed {
                    refusal: Refusal::TooLarge {
                        size: 101,
                        limit: LIMIT
                    },
                    ..
                }
            ),
            "{over:?}"
        );
        assert_eq!(
            inbox.calls,
            [
                Call::Fetch(delivery(exact)),
                Call::Move(delivery(exact), Placement::Accepted),
                Call::Move(delivery(exact + 1), Placement::Failed),
            ]
        );
    }

    #[test]
    fn a_recorded_delivery_is_only_moved_again_never_accepted_twice() {
        let store = FakeStore::default();
        let mut refused = FakeInbox {
            move_refused: true,
            ..FakeInbox::default()
        };
        let failed = accept(&store, &mut refused, 5, 5).unwrap_err();
        assert!(!failed.ends_session());
        let AcceptFailed::MoveUnconfirmed { recorded, .. } = failed else {
            panic!("{failed:?}");
        };

        let mut inbox = FakeInbox::default();
        assert_eq!(accept(&store, &mut inbox, 5, 5).unwrap(), recorded);
        assert_eq!(inbox.calls, [Call::Move(delivery(5), Placement::Accepted)]);
        assert_eq!(store.outcomes.borrow().len(), 1);
    }

    #[test]
    fn a_nonempty_body_of_another_size_than_listed_is_accepted_with_its_exact_bytes() {
        let store = FakeStore::default();
        let mut inbox = FakeInbox::default();
        // UIDs 4 and 6 send 4 and 6 bytes, listed as 5: longer and shorter than listed.
        for uid in [4, 6] {
            let recorded = accept(&store, &mut inbox, uid, 5).unwrap();
            assert!(
                matches!(recorded, Recorded::Accepted { .. }),
                "{recorded:?}"
            );
        }
        let outcomes = store.outcomes.borrow();
        assert_eq!(outcomes[0].2, b"xxxx");
        assert_eq!(outcomes[1].2, b"xxxxxx");
    }

    #[test]
    fn an_empty_body_for_a_nonempty_listing_or_an_invalid_size_records_and_moves_nothing() {
        let store = FakeStore::default();
        let mut inbox = FakeInbox {
            empty_body: true,
            ..FakeInbox::default()
        };
        let failed = accept(&store, &mut inbox, 5, 5).unwrap_err();
        assert!(
            matches!(failed, AcceptFailed::Mail(MailError::EmptyBody)) && !failed.ends_session(),
            "{failed:?}"
        );
        // Beyond any size a mailbox reports: never fetched, never refused as too large.
        let invalid = accept(&store, &mut inbox, 6, 9_223_372_036_854_775_808).unwrap_err();
        assert_eq!(
            invalid.to_string(),
            "cannot accept the email: the server listed an invalid size"
        );
        assert!(!invalid.ends_session(), "{invalid:?}");
        assert!(store.outcomes.borrow().is_empty());
        assert_eq!(inbox.calls, [Call::Fetch(delivery(5))]);
        // The same session then accepts an empty email listed as empty.
        let recorded = accept(&store, &mut inbox, 7, 0).unwrap();
        assert!(
            matches!(recorded, Recorded::Accepted { .. }),
            "{recorded:?}"
        );
        assert_eq!(store.outcomes.borrow()[0].2, b"");
    }
}
