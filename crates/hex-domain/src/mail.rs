//! Mail accepted from the configured mailbox: where a delivery sits, and what accepting or
//! refusing it recorded.

use std::fmt;
use std::num::NonZeroU32;

use crate::id::{DocumentId, EventId, IntakeId, RunId};
use crate::operation::OccurredAt;

/// The bookkeeping bucket a Document is filed under. It comes from the mailbox an Intake
/// arrived in, never from the Document's content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Category {
    /// Eingangsrechnung: incoming invoices and other received documents.
    Er,
}

/// Why text is not a Category. Never carries the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownCategory;

impl fmt::Display for UnknownCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the only Category is `ER`")
    }
}

impl std::error::Error for UnknownCategory {}

impl Category {
    pub fn parse(text: &str) -> Result<Self, UnknownCategory> {
        match text {
            "ER" => Ok(Self::Er),
            _ => Err(UnknownCategory),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Er => "ER",
        }
    }
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The configured mailbox account a delivery was read from (`<user>@<host>:<port>`), so
/// delivery coordinates of another account are never mistaken for its own.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MailSource(String);

impl MailSource {
    /// The account `user` at `host:port`; both are validated settings.
    pub fn new(user: &str, host: &str, port: u16) -> Self {
        Self(format!("{user}@{host}:{port}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An IMAP UIDVALIDITY: identifies one generation of a mailbox's UIDs. Never zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UidValidity(NonZeroU32);

/// An IMAP UID, meaningful only within one [`UidValidity`]. Never zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Uid(NonZeroU32);

macro_rules! nonzero {
    ($name:ident) => {
        impl $name {
            /// `None` for zero, which IMAP never assigns.
            pub fn new(value: u32) -> Option<Self> {
                NonZeroU32::new(value).map(Self)
            }

            pub fn get(self) -> u32 {
                self.0.get()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

nonzero!(UidValidity);
nonzero!(Uid);

/// Where one delivery sits in the source's INBOX: its coordinates, not its logical identity.
/// The same email delivered twice has two deliveries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MailDelivery {
    pub validity: UidValidity,
    pub uid: Uid,
}

impl fmt::Display for MailDelivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "INBOX {}/{}", self.validity, self.uid)
    }
}

/// Where a delivery goes once its outcome is recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// The delivery is durably recorded for a new or already known Intake.
    Accepted,
    /// Definitively refused; its failure is recorded.
    Failed,
}

/// Why a delivery can never be accepted, whatever is retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The email is larger than the configured limit.
    TooLarge { size: u64, limit: u64 },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { size, limit } => {
                write!(f, "{size} bytes is larger than the {limit}-byte limit")
            }
        }
    }
}

/// The delivery's raw email was stored and its Intake registered as pending work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntakeAccepted {
    pub id: EventId,
    /// The Intake's logical work, distinct from the delivery that brought it.
    pub intake: IntakeId,
    /// The Intake work's first run.
    pub run: RunId,
    pub delivery: MailDelivery,
    pub category: Category,
    pub at: OccurredAt,
}

/// An eligible Document was stored and registered for independent processing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentReceived {
    pub id: EventId,
    pub document: DocumentId,
    pub intake: IntakeId,
    pub at: OccurredAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentConsumer {
    Filing,
    Forwarding,
}

impl DocumentConsumer {
    pub const ALL: [Self; 2] = [Self::Filing, Self::Forwarding];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Filing => "filing",
            Self::Forwarding => "forwarding",
        }
    }
}

/// The delivery was refused for good; `run` names the failed acceptance in reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcceptanceFailed {
    pub id: EventId,
    pub run: RunId,
    pub delivery: MailDelivery,
    pub refusal: Refusal,
    pub at: OccurredAt,
}
