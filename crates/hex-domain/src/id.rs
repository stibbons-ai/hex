//! Internal identities: UUID newtypes that cannot be mixed up.
//!
//! Each type has an explicit, unique prefix that does not follow its Rust name, and a fixed
//! UUID version. Text and serde use `<prefix>_<canonical UUID>` (lowercase, hyphenated) and
//! reject anything else; storage uses the 16 UUID bytes, never the text. Logical work,
//! Conversations and messages get deterministic UUIDv5 identities from fixed namespaces
//! and canonical domain data; generated identities such as attempts and events use UUIDv7.
//!
//! Mixing types is a compile error:
//!
//! ```compile_fail,E0308
//! let run = hex_domain::RunId::generate();
//! let event: hex_domain::EventId = run;
//! ```
//!
//! ```
//! let event: hex_domain::EventId = hex_domain::EventId::generate();
//! # let _ = event;
//! ```

use std::fmt;
use std::marker::PhantomData;
use std::str::FromStr;

use uuid::{Uuid, Variant};

use crate::chat::{Conversation, MessageTs};
use crate::document::PartPosition;
use crate::operation::OperationName;

/// Why text or stored bytes are not a valid identity of the expected type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdError {
    /// Missing, malformed or another type's prefix.
    WrongPrefix { expected: &'static str },
    /// Not a canonical (lowercase, hyphenated) UUID after the prefix.
    NotCanonical,
    /// A UUID of another version or variant than this type uses.
    WrongVersion { expected: usize },
}

impl fmt::Display for IdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongPrefix { expected } => write!(f, "expected prefix `{expected}_`"),
            Self::NotCanonical => f.write_str("expected a lowercase hyphenated UUID"),
            Self::WrongVersion { expected } => write!(f, "expected an RFC 9562 UUIDv{expected}"),
        }
    }
}

impl std::error::Error for IdError {}

/// Prefixes are lowercase ASCII letters, so `<prefix>_` never starts another type's form.
pub(crate) const fn valid_prefix(prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_lowercase() {
            return false;
        }
        i += 1;
    }
    !bytes.is_empty()
}

fn checked(uuid: Uuid, version: usize) -> Result<Uuid, IdError> {
    if uuid.get_variant() == Variant::RFC4122 && uuid.get_version_num() == version {
        Ok(uuid)
    } else {
        Err(IdError::WrongVersion { expected: version })
    }
}

fn parse(text: &str, prefix: &'static str, version: usize) -> Result<Uuid, IdError> {
    let rest = text
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('_'))
        .ok_or(IdError::WrongPrefix { expected: prefix })?;
    let uuid = Uuid::try_parse(rest).map_err(|_| IdError::NotCanonical)?;
    // `try_parse` also accepts simple, braced, URN and uppercase forms.
    let mut canonical = [0; uuid::fmt::Hyphenated::LENGTH];
    if uuid.hyphenated().encode_lower(&mut canonical) != rest {
        return Err(IdError::NotCanonical);
    }
    checked(uuid, version)
}

struct TextVisitor<T>(PhantomData<T>);

impl<T: FromStr<Err = IdError>> serde::de::Visitor<'_> for TextVisitor<T> {
    type Value = T;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a prefixed identity string")
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<T, E> {
        text.parse().map_err(E::custom)
    }
}

macro_rules! uuid_id {
    ($(#[$doc:meta])* $name:ident, prefix = $prefix:literal, version = $version:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        pub struct $name(Uuid);

        const _: () = assert!(valid_prefix($prefix), "prefixes are lowercase ASCII letters");

        impl $name {
            /// The type's wire prefix, fixed independently of its Rust name.
            pub const PREFIX: &'static str = $prefix;

            /// From stored UUID bytes; rejects a UUID of another version.
            pub fn from_bytes(bytes: [u8; 16]) -> Result<Self, IdError> {
                checked(Uuid::from_bytes(bytes), $version).map(Self)
            }

            /// The UUID's 16 bytes, for storage.
            pub fn to_bytes(self) -> [u8; 16] {
                self.0.into_bytes()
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

            fn from_str(text: &str) -> Result<Self, IdError> {
                parse(text, $prefix, $version).map(Self)
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                deserializer.deserialize_str(TextVisitor(PhantomData))
            }
        }
    };
}

uuid_id!(
    /// Logical operation: the same canonical input always names the same operation.
    OperationId,
    prefix = "op",
    version = 5
);
uuid_id!(
    /// One execution attempt of an operation, never the operation itself.
    RunId,
    prefix = "run",
    version = 7
);
uuid_id!(
    /// One Intake's logical work, stable across its attempts.
    // shortcut: generated per delivery; #88 derives it from the email's identity instead.
    IntakeId,
    prefix = "intake",
    version = 7
);
uuid_id!(
    /// One immutable recorded event.
    EventId,
    prefix = "evt",
    version = 7
);

uuid_id!(
    /// One Document, identified by its Intake and original MIME part position.
    DocumentId,
    prefix = "doc",
    version = 5
);
uuid_id!(
    /// One direct-message root and all its replies.
    ConversationId,
    prefix = "conv",
    version = 5
);
uuid_id!(
    /// One incoming message, independent of which root it refers to.
    MessageId,
    prefix = "msg",
    version = 5
);

/// Every identity prefix; each must be unique.
pub const PREFIXES: [&str; 7] = [
    OperationId::PREFIX,
    RunId::PREFIX,
    EventId::PREFIX,
    IntakeId::PREFIX,
    DocumentId::PREFIX,
    ConversationId::PREFIX,
    MessageId::PREFIX,
];

// Fixed namespaces and encoding: changing them would orphan persisted history.
const CONVERSATION_NAMESPACE: Uuid = Uuid::from_u128(0x9df86521_be6a_485f_adab_3fc6f8d1c4b6);
const MESSAGE_NAMESPACE: Uuid = Uuid::from_u128(0x18310dbd_6af3_4313_889c_7ecffa7871d7);

fn chat_uuid(namespace: &Uuid, conversation: &Conversation, ts: &MessageTs) -> Uuid {
    let fields = [
        conversation.adapter.as_str(),
        conversation.workspace.as_str(),
        conversation.channel.as_str(),
        ts.as_str(),
    ];
    let mut name = Vec::with_capacity(fields.iter().map(|field| 4 + field.len()).sum());
    for field in fields {
        let length = u32::try_from(field.len()).expect("validated chat reference length");
        name.extend_from_slice(&length.to_be_bytes());
        name.extend_from_slice(field.as_bytes());
    }
    Uuid::new_v5(namespace, &name)
}

impl ConversationId {
    pub fn derive(conversation: &Conversation) -> Self {
        Self(chat_uuid(
            &CONVERSATION_NAMESPACE,
            conversation,
            &conversation.root,
        ))
    }
}

impl MessageId {
    pub fn derive(conversation: &Conversation, ts: &MessageTs) -> Self {
        Self(chat_uuid(&MESSAGE_NAMESPACE, conversation, ts))
    }
}

/// UUIDv5 namespace of operations. Fixed forever: changing it renames every operation.
const OPERATION_NAMESPACE: Uuid = Uuid::from_u128(0x845ba1e2_0dcb_4854_884e_b782d160560c);

impl OperationId {
    /// The operation's stable identity. The name is the only input and has exactly one valid
    /// spelling, so the encoding is unambiguous; a derivation over several fields would have
    /// to length-prefix each.
    pub fn derive(name: &OperationName) -> Self {
        Self(Uuid::new_v5(&OPERATION_NAMESPACE, name.as_str().as_bytes()))
    }
}

/// Fixed forever: changing this namespace renames every Document.
const DOCUMENT_NAMESPACE: Uuid = Uuid::from_u128(0xc77138e3_3c24_45ff_86a7_16ea57635f34);

impl DocumentId {
    /// UUIDv5 over the Intake's UUID bytes followed by a big-endian u32 position.
    pub fn derive(intake: IntakeId, position: PartPosition) -> Self {
        let mut name = [0; 20];
        name[..16].copy_from_slice(&intake.to_bytes());
        name[16..].copy_from_slice(&position.get().to_be_bytes());
        Self(Uuid::new_v5(&DOCUMENT_NAMESPACE, &name))
    }
}

impl RunId {
    /// A new attempt identity.
    pub fn generate() -> Self {
        Self(Uuid::now_v7())
    }
}

impl IntakeId {
    /// A new Intake identity.
    pub fn generate() -> Self {
        Self(Uuid::now_v7())
    }
}

impl EventId {
    /// A new event identity.
    pub fn generate() -> Self {
        Self(Uuid::now_v7())
    }
}
