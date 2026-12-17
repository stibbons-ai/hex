//! Engine-neutral Application layer of spike #81: typed, immutable Intake data and the
//! ports both engine adapters implement. Depends on no engine, runtime or async code.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Error decoding a prefixed ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdError {
    MissingPrefix,
    WrongPrefix,
    Malformed,
}

impl fmt::Display for IdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MissingPrefix => "ID has no prefix",
            Self::WrongPrefix => "ID has the wrong prefix",
            Self::Malformed => "ID is not a canonical UUID",
        })
    }
}

impl std::error::Error for IdError {}

macro_rules! uuid_id {
    ($(#[$doc:meta])* $name:ident, $prefix:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(Uuid);

        impl $name {
            /// The bare UUID: the form engine keys and UUIDv5 inputs use, never the prefixed one.
            pub fn uuid(self) -> Uuid {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}_{}", $prefix, self.0.hyphenated())
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({self})", stringify!($name))
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(s: &str) -> Result<Self, IdError> {
                let (prefix, uuid) = s.rsplit_once('_').ok_or(IdError::MissingPrefix)?;
                if prefix != $prefix {
                    return Err(IdError::WrongPrefix);
                }
                let parsed = Uuid::try_parse(uuid).map_err(|_| IdError::Malformed)?;
                // Only the canonical lowercase hyphenated form round-trips.
                if parsed.hyphenated().to_string() != uuid {
                    return Err(IdError::Malformed);
                }
                Ok(Self(parsed))
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

uuid_id!(
    /// One Intake, keyed by its Message-ID without angle brackets, case retained.
    IntakeId,
    "intake"
);
uuid_id!(
    /// One Document, keyed by Intake and original attachment position.
    DocumentId,
    "doc"
);
uuid_id!(
    /// One DocumentReceived handoff. The spike also uses it as the key of its single
    /// consumer's workflow; #76's independent Filing and Forwarding consumers would each need
    /// an event × consumer key, which the spike does not exercise.
    DocumentReceivedId,
    "docrcv"
);

const INTAKE_NAMESPACE: Uuid = Uuid::from_u128(0xc9f14564_46fa_498c_84ae_cc319f75e15c);
const DOCUMENT_NAMESPACE: Uuid = Uuid::from_u128(0x066b8697_7e74_4ebc_8408_9fea9f7129b9);
const DOCUMENT_RECEIVED_NAMESPACE: Uuid = Uuid::from_u128(0xe6ea55de_c837_436a_9769_c27ee1e16705);

/// An email Message-ID without its angle brackets, case retained. External, so not a UUID.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct MessageId(String);

impl MessageId {
    pub fn parse(raw: &str) -> Result<Self, IntakeError> {
        let inner = raw
            .trim()
            .strip_prefix('<')
            .and_then(|s| s.strip_suffix('>'))
            .ok_or(IntakeError::MessageId)?;
        let valid = (3..=995).contains(&inner.len())
            && inner.contains('@')
            && inner
                .bytes()
                .all(|b| b.is_ascii_graphic() && b != b'<' && b != b'>');
        if valid {
            Ok(Self(inner.to_owned()))
        } else {
            Err(IntakeError::MessageId)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for MessageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MessageId(<{}>)", self.0)
    }
}

impl Serialize for MessageId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(&format_args!("<{}>", self.0))
    }
}

impl<'de> Deserialize<'de> for MessageId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntakeError {
    MessageId,
    DocumentCount,
    Inconsistent,
}

impl fmt::Display for IntakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MessageId => "invalid Message-ID",
            Self::DocumentCount => "Document count outside 1..=MAX_DOCUMENTS",
            Self::Inconsistent => "derived IDs do not match their inputs",
        })
    }
}

impl std::error::Error for IntakeError {}

pub const MAX_DOCUMENTS: u16 = 32;

/// One accepted Intake with its Documents in original attachment order. Every ID is derived,
/// so a decoded Intake is re-derived from its inputs and cannot carry foreign IDs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "IntakeWire", into = "IntakeWire")]
pub struct Intake {
    id: IntakeId,
    message_id: MessageId,
    documents: Vec<DocumentId>,
}

#[derive(Serialize, Deserialize)]
struct IntakeWire {
    id: IntakeId,
    message_id: MessageId,
    document_count: u16,
}

impl Intake {
    pub fn new(message_id: MessageId, document_count: u16) -> Result<Self, IntakeError> {
        if !(1..=MAX_DOCUMENTS).contains(&document_count) {
            return Err(IntakeError::DocumentCount);
        }
        let id = IntakeId(Uuid::new_v5(&INTAKE_NAMESPACE, message_id.0.as_bytes()));
        let documents = (0..document_count)
            .map(|position| document_id(id, position))
            .collect();
        Ok(Self {
            id,
            message_id,
            documents,
        })
    }

    pub fn id(&self) -> IntakeId {
        self.id
    }

    pub fn message_id(&self) -> &MessageId {
        &self.message_id
    }

    /// The handoffs this Intake must publish, one per Document, in attachment order.
    pub fn document_received(&self) -> impl Iterator<Item = DocumentReceived> + '_ {
        self.documents
            .iter()
            .zip(0u16..)
            .map(|(&document, position)| DocumentReceived {
                id: document_received_id(document),
                intake: self.id,
                document,
                position,
            })
    }
}

impl TryFrom<IntakeWire> for Intake {
    type Error = IntakeError;

    fn try_from(wire: IntakeWire) -> Result<Self, IntakeError> {
        let intake = Intake::new(wire.message_id, wire.document_count)?;
        if intake.id == wire.id {
            Ok(intake)
        } else {
            Err(IntakeError::Inconsistent)
        }
    }
}

impl From<Intake> for IntakeWire {
    fn from(intake: Intake) -> Self {
        Self {
            id: intake.id,
            document_count: intake.documents.len() as u16,
            message_id: intake.message_id,
        }
    }
}

fn document_id(intake: IntakeId, position: u16) -> DocumentId {
    let mut input = [0u8; 18];
    input[..16].copy_from_slice(intake.0.as_bytes());
    input[16..].copy_from_slice(&position.to_be_bytes());
    DocumentId(Uuid::new_v5(&DOCUMENT_NAMESPACE, &input))
}

fn document_received_id(document: DocumentId) -> DocumentReceivedId {
    DocumentReceivedId(Uuid::new_v5(
        &DOCUMENT_RECEIVED_NAMESPACE,
        document.0.as_bytes(),
    ))
}

/// Immutable handoff of one Document to its independent consumer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "DocumentReceivedWire", into = "DocumentReceivedWire")]
pub struct DocumentReceived {
    pub id: DocumentReceivedId,
    pub intake: IntakeId,
    pub document: DocumentId,
    pub position: u16,
}

#[derive(Serialize, Deserialize)]
struct DocumentReceivedWire {
    id: DocumentReceivedId,
    intake: IntakeId,
    document: DocumentId,
    position: u16,
}

impl TryFrom<DocumentReceivedWire> for DocumentReceived {
    type Error = IntakeError;

    fn try_from(w: DocumentReceivedWire) -> Result<Self, IntakeError> {
        let document = document_id(w.intake, w.position);
        if document == w.document && document_received_id(document) == w.id {
            Ok(Self {
                id: w.id,
                intake: w.intake,
                document,
                position: w.position,
            })
        } else {
            Err(IntakeError::Inconsistent)
        }
    }
}

impl From<DocumentReceived> for DocumentReceivedWire {
    fn from(e: DocumentReceived) -> Self {
        Self {
            id: e.id,
            intake: e.intake,
            document: e.document,
            position: e.position,
        }
    }
}

/// Port: durably accept an Intake and publish its handoffs. Idempotent per [`IntakeId`] only
/// while the engine retains the Intake's history: Restate forgets a completed key after its
/// retention (1 day by default) and then accepts and runs the same Intake again.
pub trait IntakeWorkflow {
    fn accept(&self, intake: &Intake) -> Result<Acceptance, AcceptError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Acceptance {
    Accepted,
    AlreadyAccepted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptError {
    /// Nothing was accepted; retrying is safe.
    Unavailable,
    /// Acceptance may or may not have happened; retrying is safe within the engine's retention,
    /// where acceptance is idempotent (see [`IntakeWorkflow`]).
    Uncertain,
}

impl fmt::Display for AcceptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "workflow engine unavailable",
            Self::Uncertain => "Intake acceptance uncertain",
        })
    }
}

impl std::error::Error for AcceptError {}

/// Port: one independent consumer of a [`DocumentReceived`] handoff (Filing or Forwarding).
/// Synchronous business logic; the engine adapter owns retries and recovery.
pub trait DocumentReceivedConsumer {
    fn consume(&self, event: &DocumentReceived) -> Result<(), ConsumeError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumeError {
    /// The peer did not take the handoff; retrying is safe.
    Retryable(ConsumeCause),
    /// The peer may have taken the handoff; retrying may duplicate the external effect.
    Uncertain(ConsumeCause),
    /// The peer refused the handoff; retrying cannot help.
    Permanent(ConsumeCause),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumeCause {
    Unavailable,
    Timeout,
    Refused,
    Protocol,
}

impl ConsumeError {
    /// Retryable and uncertain outcomes are both retried: a possible duplicate beats a miss.
    pub fn is_retried(self) -> bool {
        !matches!(self, Self::Permanent(_))
    }
}

impl fmt::Display for ConsumeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (kind, cause) = match self {
            Self::Retryable(c) => ("retryable", c),
            Self::Uncertain(c) => ("uncertain", c),
            Self::Permanent(c) => ("permanent", c),
        };
        write!(f, "{kind} consumer failure: {cause:?}")
    }
}

impl std::error::Error for ConsumeError {}

/// Port: read-only progress of one Intake's fan-out, for operators and the harness.
pub trait FanOutProgress {
    fn progress(&self, intake: &Intake) -> Result<Progress, AcceptError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub intake: RunState,
    /// Handoffs the engine durably holds, in attachment order; absent ones are not listed.
    pub handoffs: Vec<HandoffProgress>,
}

impl Progress {
    /// Builds progress from an engine's state per bare UUID (Intake and handoff keys).
    pub fn new(intake: &Intake, state: impl Fn(Uuid) -> RunState) -> Self {
        Self {
            intake: state(intake.id.0),
            handoffs: intake
                .document_received()
                .map(|e| HandoffProgress {
                    event: e.id,
                    position: e.position,
                    state: state(e.id.0),
                })
                .filter(|h| h.state != RunState::Absent)
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffProgress {
    pub event: DocumentReceivedId,
    pub position: u16,
    pub state: RunState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Absent,
    /// Accepted durably, not finished (queued, running, retrying or parked by the engine).
    Unfinished,
    Succeeded,
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intake() -> Intake {
        Intake::new(MessageId::parse("<Spike-81@example.test>").unwrap(), 5).unwrap()
    }

    #[test]
    fn identities_are_stable_vectors() {
        let intake = intake();
        let events: Vec<_> = intake.document_received().collect();
        assert_eq!(
            intake.id().to_string(),
            "intake_94b7963b-c4a8-52e0-90f0-03817b691ea8"
        );
        assert_eq!(
            events[0].document.to_string(),
            "doc_6867af11-10f1-5da8-b93d-a570a47467ac"
        );
        assert_eq!(
            events[4].id.to_string(),
            "docrcv_41358d22-ef4c-5263-bd29-03654d78ee92"
        );
    }

    #[test]
    fn message_id_case_is_identity() {
        let upper = Intake::new(MessageId::parse("<A@example.test>").unwrap(), 1).unwrap();
        let lower = Intake::new(MessageId::parse("<a@example.test>").unwrap(), 1).unwrap();
        assert_ne!(upper.id(), lower.id());
    }

    #[test]
    fn prefixed_ids_round_trip_and_reject_foreign_forms() {
        let id = intake().id();
        assert_eq!(id.to_string().parse::<IntakeId>(), Ok(id));
        let bare = id.uuid().to_string();
        assert_eq!(bare.parse::<IntakeId>(), Err(IdError::MissingPrefix));
        assert_eq!(
            format!("doc_{bare}").parse::<IntakeId>(),
            Err(IdError::WrongPrefix)
        );
        assert_eq!(
            format!("intake_{}", bare.to_uppercase()).parse::<IntakeId>(),
            Err(IdError::Malformed)
        );
        assert_eq!(
            format!("intake_{}", id.uuid().simple()).parse::<IntakeId>(),
            Err(IdError::Malformed)
        );
        assert_eq!(
            "intake_not-a-uuid".parse::<IntakeId>(),
            Err(IdError::Malformed)
        );
    }

    #[test]
    fn decoding_rederives_and_rejects_forged_ids() {
        let intake = intake();
        let json = serde_json::to_string(&intake).unwrap();
        assert_eq!(serde_json::from_str::<Intake>(&json).unwrap(), intake);
        let event = intake.document_received().nth(2).unwrap();
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(
            serde_json::from_str::<DocumentReceived>(&json).unwrap(),
            event
        );
        let forged = json.replace("\"position\":2", "\"position\":3");
        assert!(serde_json::from_str::<DocumentReceived>(&forged).is_err());
        // Correct document, another valid event's id: the id is the engine's workflow key.
        let sibling = intake.document_received().nth(3).unwrap();
        let forged = json.replace(&event.id.to_string(), &sibling.id.to_string());
        assert_ne!(forged, json);
        assert!(serde_json::from_str::<DocumentReceived>(&forged).is_err());
        let other = Intake::new(MessageId::parse("<other@example.test>").unwrap(), 5).unwrap();
        let forged = serde_json::to_string(&intake)
            .unwrap()
            .replace(&intake.id().to_string(), &other.id().to_string());
        assert!(serde_json::from_str::<Intake>(&forged).is_err());
    }

    #[test]
    fn rejects_invalid_inputs() {
        assert_eq!(
            MessageId::parse("no-brackets@x").unwrap_err(),
            IntakeError::MessageId
        );
        assert_eq!(
            MessageId::parse("<no-at>").unwrap_err(),
            IntakeError::MessageId
        );
        let at_length = |n: usize| format!("<{}@b>", "a".repeat(n - 2));
        assert!(MessageId::parse(&at_length(995)).is_ok());
        assert_eq!(
            MessageId::parse(&at_length(996)).unwrap_err(),
            IntakeError::MessageId
        );
        assert_eq!(
            MessageId::parse("<@b>").unwrap_err(),
            IntakeError::MessageId
        );
        for raw in [
            "<a b@c>",
            "<a\u{7f}@c>",
            "<a\u{e9}@c>",
            "<a<b@c>",
            "<a>b@c>",
        ] {
            assert_eq!(
                MessageId::parse(raw).unwrap_err(),
                IntakeError::MessageId,
                "{raw:?}"
            );
        }
        let id = MessageId::parse("<a@b>").unwrap();
        assert_eq!(id.as_str().len(), 3, "shortest valid Message-ID");
        let zero = serde_json::to_string(&Intake::new(id.clone(), 1).unwrap())
            .unwrap()
            .replace("\"document_count\":1", "\"document_count\":0");
        assert!(zero.contains("\"document_count\":0"));
        assert!(serde_json::from_str::<Intake>(&zero).is_err());
        assert_eq!(
            Intake::new(id.clone(), 0).unwrap_err(),
            IntakeError::DocumentCount
        );
        assert_eq!(
            Intake::new(id, MAX_DOCUMENTS + 1).unwrap_err(),
            IntakeError::DocumentCount
        );
    }
}
