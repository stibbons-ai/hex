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

use std::borrow::Cow;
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
    /// One Intake's logical work, stable across deliveries and attempts.
    IntakeId,
    prefix = "intake",
    version = 5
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

uuid_id!(
    /// One model-requested tool call, stable across attempts.
    ToolCallId,
    prefix = "call",
    version = 5
);

/// Every identity prefix; each must be unique.
pub const PREFIXES: [&str; 8] = [
    OperationId::PREFIX,
    RunId::PREFIX,
    EventId::PREFIX,
    IntakeId::PREFIX,
    DocumentId::PREFIX,
    ConversationId::PREFIX,
    MessageId::PREFIX,
    ToolCallId::PREFIX,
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

const TOOL_CALL_NAMESPACE: Uuid = Uuid::from_u128(0xd8a1f0a6_6f0e_4c43_9d0b_0b8b6a4d5e21);

impl ToolCallId {
    /// UUIDv5 over the message UUID bytes and two zero-based big-endian u32 positions.
    pub fn derive(message: MessageId, turn: u32, call: u32) -> Self {
        let mut name = [0; 24];
        name[..16].copy_from_slice(&message.to_bytes());
        name[16..20].copy_from_slice(&turn.to_be_bytes());
        name[20..].copy_from_slice(&call.to_be_bytes());
        Self(Uuid::new_v5(&TOOL_CALL_NAMESPACE, &name))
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

/// Fixed forever: changing this namespace renames every Intake.
const INTAKE_NAMESPACE: Uuid = Uuid::from_u128(0x4e3aaf0e_6a7b_480a_8634_759702e2eb15);

impl IntakeId {
    /// UUIDv5 of `01 || id` when exactly one Message-ID field exists and its value is
    /// usable. Strip one optional bracket pair and any surrounding SP/TAB and comments.
    /// Comments must balance, may nest, and a backslash quotes the next byte. Bare IDs
    /// allow no comments. The ID must be valid UTF-8; keep its exact bytes without
    /// case folding or Unicode normalization. An ID ending in a domain literal
    /// takes precedence: a nonempty left part of visible ASCII other than `<>()`
    /// or non-ASCII characters, the first `@`, then `[` and zero or more RFC 5322
    /// dtext ASCII bytes (0x21–0x5A or 0x5E–0x7E) or non-ASCII characters, then `]`.
    /// Otherwise require visible ASCII other than `<>()` or non-ASCII characters,
    /// with nonempty parts around the last `@`.
    ///
    /// Headers end at the first empty line. LF (with an optional preceding CR) ends a
    /// line; SP/TAB at the start continues a field by dropping only the line end.
    /// A field name before the first colon is ASCII case-insensitive, ignoring trailing
    /// SP/TAB; values are trimmed of SP/TAB. Without a separator the body is empty.
    ///
    /// Otherwise the name is `02`, then Date, From, Subject in that order: for each,
    /// a u32 big-endian field count followed by u32 big-endian length and trimmed value
    /// of each occurrence in wire order. Append UUIDv5 in this namespace of the exact
    /// body bytes. Hashing the body separately avoids copying it.
    pub fn derive(raw: &[u8]) -> Self {
        let mut rest = raw;
        let mut body = &[][..];
        let mut seen_id = false;
        let mut message_id = None;
        let mut fallback = [(0_u32, Vec::new()), (0, Vec::new()), (0, Vec::new())];
        while let Some(line) = take_line(&mut rest) {
            if line.is_empty() {
                body = rest;
                break;
            }
            if line.starts_with(b" ") || line.starts_with(b"\t") {
                continue;
            }
            let Some(colon) = line.iter().position(|&b| b == b':') else {
                continue;
            };
            let name = trim_blanks_end(&line[..colon]);
            let is_id = name.eq_ignore_ascii_case(b"Message-ID");
            let field = [b"Date".as_slice(), b"From", b"Subject"]
                .iter()
                .position(|candidate| name.eq_ignore_ascii_case(candidate));
            if !is_id && field.is_none() {
                continue;
            }
            let mut value = Cow::Borrowed(&line[colon + 1..]);
            while rest.first().is_some_and(|&b| is_blank(b))
                && let Some(line) = take_line(&mut rest)
            {
                value.to_mut().extend_from_slice(line);
            }
            if is_id {
                message_id = if seen_id { None } else { Some(value) };
                seen_id = true;
            } else if let Some(field) = field {
                let (count, fields) = &mut fallback[field];
                *count += 1;
                let value = trim_blanks(&value);
                let length = u32::try_from(value.len()).expect("mail fits in a u32");
                fields.extend_from_slice(&length.to_be_bytes());
                fields.extend_from_slice(value);
            }
        }

        let mut name = Vec::new();
        if let Some(id) = message_id.as_deref().and_then(usable_message_id) {
            name.push(1);
            name.extend_from_slice(id);
        } else {
            name.push(2);
            for (count, fields) in fallback {
                name.extend_from_slice(&count.to_be_bytes());
                name.extend_from_slice(&fields);
            }
            name.extend_from_slice(Uuid::new_v5(&INTAKE_NAMESPACE, body).as_bytes());
        }
        Self(Uuid::new_v5(&INTAKE_NAMESPACE, &name))
    }
}

fn take_line<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let line = rest.split_inclusive(|&b| b == b'\n').next()?;
    *rest = &rest[line.len()..];
    Some(
        line.strip_suffix(b"\n")
            .map_or(line, |line| line.strip_suffix(b"\r").unwrap_or(line)),
    )
}

fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

fn trim_blanks(value: &[u8]) -> &[u8] {
    let trimmed = value
        .iter()
        .position(|&b| !is_blank(b))
        .map_or(&[][..], |start| &value[start..]);
    trim_blanks_end(trimmed)
}

fn trim_blanks_end(value: &[u8]) -> &[u8] {
    value
        .iter()
        .rposition(|&b| !is_blank(b))
        .map_or(&[][..], |end| &value[..=end])
}

fn skip_id_comments(mut value: &[u8]) -> Option<&[u8]> {
    let mut depth = 0_usize;
    while let Some((&byte, rest)) = value.split_first() {
        value = match byte {
            b'(' => {
                depth += 1;
                rest
            }
            b')' if depth > 0 => {
                depth -= 1;
                rest
            }
            b'\\' if depth > 0 => rest.split_first()?.1,
            _ if depth > 0 || is_blank(byte) => rest,
            _ => return Some(value),
        };
    }
    (depth == 0).then_some(value)
}

fn plain_id_byte(b: &u8) -> bool {
    matches!(b, 0x21..=0x7e | 0x80..=0xff) && !b"<>()".contains(b)
}

fn domain_literal_end(id: &[u8]) -> Option<usize> {
    let at = id.iter().position(|&b| b == b'@')?;
    let literal = id[at + 1..].strip_prefix(b"[")?;
    let close = literal
        .iter()
        .position(|b| !matches!(b, 0x21..=0x5a | 0x5e..=0x7e | 0x80..=0xff))?;
    let end = at + close + 3;
    (literal[close] == b']'
        && at != 0
        && id[..at].iter().all(plain_id_byte)
        && std::str::from_utf8(&id[..end]).is_ok())
    .then_some(end)
}

fn usable_message_id(value: &[u8]) -> Option<&[u8]> {
    let value = trim_blanks(value);
    let id = if value.starts_with(b"<") || value.starts_with(b"(") {
        let bracketed = skip_id_comments(value)?.strip_prefix(b"<")?;
        if let Some(end) = domain_literal_end(bracketed) {
            if let Some(trailing) = bracketed[end..].strip_prefix(b">") {
                return skip_id_comments(trailing)?
                    .is_empty()
                    .then_some(&bracketed[..end]);
            }
            // Never interpret a `>` inside a complete literal as the closing bracket.
            if bracketed[..end].contains(&b'>') {
                return None;
            }
        }
        let end = bracketed.iter().position(|&b| b == b'>')?;
        if !skip_id_comments(&bracketed[end + 1..])?.is_empty() {
            return None;
        }
        &bracketed[..end]
    } else {
        if domain_literal_end(value) == Some(value.len()) {
            return Some(value);
        }
        value
    };
    let at = id.iter().rposition(|&b| b == b'@')?;
    (at > 0 && at + 1 < id.len() && id.iter().all(plain_id_byte) && std::str::from_utf8(id).is_ok())
        .then_some(id)
}

impl EventId {
    /// A new event identity.
    pub fn generate() -> Self {
        Self(Uuid::now_v7())
    }
}
