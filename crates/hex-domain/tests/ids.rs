//! Identity contracts: wire form, strict decoding, stable derivation, distinct attempts.

use std::collections::HashSet;
use std::str::FromStr;

use hex_domain::{
    ChatAdapter, ChatId, Conversation, ConversationId, DocumentId, EventId, IdError, IntakeId,
    MessageId, MessageTs, OperationId, OperationName, PREFIXES, PartPosition, RunId, ToolCallId,
};

const RUN: &str = "run_01890a5d-ac96-774b-bcce-b302099a8057";
const EVENT: &str = "evt_01890a5d-ac96-774b-bcce-b302099a8057";
/// UUIDv5 of `alpha` in the operation namespace, computed with Python's `uuid.uuid5`.
const ALPHA: &str = "op_7e479047-84fc-5480-930c-4e12f87d4658";
const BRAVO: &str = "op_38be927e-152a-50ac-8e7d-023a761a7236";

const CONVERSATION: &str = "conv_60f12063-a0a4-5b63-805d-9f13430f5dcd";
const MESSAGE: &str = "msg_40b9019a-6217-5f58-ab58-e589a246d1a0";

#[test]
fn tool_call_identity_uses_message_and_both_positions() {
    let message = MESSAGE.parse().unwrap();
    let other = "msg_40b9019a-6217-5f58-ab58-e589a246d1a1".parse().unwrap();
    let call = ToolCallId::derive(message, 0, 0);
    for (id, expected) in [
        (call, "call_4818d95b-bbff-576c-af74-8c28c8bb61d3"),
        (
            ToolCallId::derive(message, 1, 0),
            "call_c484a6c7-ef5d-5f78-affc-349caa01c160",
        ),
        (
            ToolCallId::derive(message, 0, 1),
            "call_1b229dbd-e7ff-519c-8e2f-ab2bcc96d1fc",
        ),
        (
            ToolCallId::derive(message, 0, 256),
            "call_f16eb9ff-9a9e-5730-8a2b-fef360448c9c",
        ),
        (
            ToolCallId::derive(other, 0, 0),
            "call_6b33b3cb-1718-5933-b9a6-d6f668287870",
        ),
    ] {
        assert_eq!(id.to_string(), expected);
        assert_eq!(expected.parse(), Ok(id));
        assert_eq!(ToolCallId::from_bytes(id.to_bytes()), Ok(id));
    }
    assert!(matches!(
        MESSAGE.parse::<ToolCallId>(),
        Err(IdError::WrongPrefix { .. })
    ));
    assert!(matches!(
        "call_01890a5d-ac96-774b-bcce-b302099a8057".parse::<ToolCallId>(),
        Err(IdError::WrongVersion { expected: 5 })
    ));
}

fn conversation(adapter: ChatAdapter, workspace: &str, channel: &str, root: &str) -> Conversation {
    Conversation {
        adapter,
        workspace: ChatId::parse(workspace).unwrap(),
        channel: ChatId::parse(channel).unwrap(),
        root: MessageTs::parse(root).unwrap(),
    }
}

fn message_id(conversation: &Conversation, ts: &str) -> MessageId {
    MessageId::derive(conversation, &MessageTs::parse(ts).unwrap())
}

#[test]
fn conversation_and_message_identities_match_independent_uuidv5_vectors() {
    // SHA-1 over namespace bytes and length-prefixed fields, using Bun's node:crypto.
    let conv = conversation(ChatAdapter::new("slack"), "T1", "D1", "1.000100");
    let id = ConversationId::derive(&conv);
    let msg = message_id(&conv, "2.000200");
    assert_eq!(id.to_string(), CONVERSATION);
    assert_eq!(msg.to_string(), MESSAGE);
    assert_ne!(id.to_bytes(), message_id(&conv, "1.000100").to_bytes());

    let conv_wire = toml::Value::try_from(id).unwrap();
    let msg_wire = toml::Value::try_from(msg).unwrap();
    assert_eq!(conv_wire, toml::Value::String(CONVERSATION.into()));
    assert_eq!(msg_wire, toml::Value::String(MESSAGE.into()));
    assert_eq!(conv_wire.clone().try_into::<ConversationId>().unwrap(), id);
    assert_eq!(msg_wire.clone().try_into::<MessageId>().unwrap(), msg);
    assert!(conv_wire.try_into::<MessageId>().is_err());
    assert!(msg_wire.try_into::<ConversationId>().is_err());
    assert_eq!(format!("{id:?}"), format!("ConversationId({CONVERSATION})"));
    assert_eq!(format!("{msg:?}"), format!("MessageId({MESSAGE})"));
    assert_eq!(ConversationId::from_bytes(id.to_bytes()), Ok(id));
    assert_eq!(MessageId::from_bytes(msg.to_bytes()), Ok(msg));
    for valid_prefix in ["conv", "msg"] {
        let v7 = format!("{valid_prefix}_{}", RUN.strip_prefix("run_").unwrap());
        assert_eq!(
            if valid_prefix == "conv" {
                v7.parse::<ConversationId>().unwrap_err()
            } else {
                v7.parse::<MessageId>().unwrap_err()
            },
            IdError::WrongVersion { expected: 5 }
        );
    }
    let v7 = RunId::from_str(RUN).unwrap().to_bytes();
    assert_eq!(
        ConversationId::from_bytes(v7),
        Err(IdError::WrongVersion { expected: 5 })
    );
    assert_eq!(
        MessageId::from_bytes(v7),
        Err(IdError::WrongVersion { expected: 5 })
    );
}

#[test]
fn conversation_and_message_identities_scope_all_fields_without_normalizing() {
    let slack = ChatAdapter::new("slack");
    let other = ChatAdapter::new("other");
    let conv = conversation(slack, "T1", "D1", "1.000100");
    let root = ConversationId::derive(&conv);
    let message = message_id(&conv, "2.000200");
    for changed in [
        conversation(other, "T1", "D1", "1.000100"),
        conversation(slack, "T2", "D1", "1.000100"),
        conversation(slack, "T1", "D2", "1.000100"),
    ] {
        assert_ne!(ConversationId::derive(&changed), root);
        assert_ne!(message_id(&changed, "2.000200"), message);
    }
    let moved = conversation(slack, "T1", "D1", "01.000100");
    assert_ne!(ConversationId::derive(&moved), root);
    assert_eq!(message_id(&moved, "2.000200"), message);
    assert_ne!(message_id(&conv, "02.000200"), message);
    let left = conversation(slack, "ABC", "DE", "1.000100");
    let right = conversation(slack, "AB", "CDE", "1.000100");
    assert_ne!(
        ConversationId::derive(&left),
        ConversationId::derive(&right)
    );
    assert_ne!(
        message_id(&left, "2.000200"),
        message_id(&right, "2.000200")
    );
}

fn name(text: &str) -> OperationName {
    OperationName::parse(text).unwrap()
}

#[test]
fn prefixes_are_fixed_and_unique() {
    assert_eq!(
        [
            OperationId::PREFIX,
            RunId::PREFIX,
            EventId::PREFIX,
            IntakeId::PREFIX,
            DocumentId::PREFIX,
            ConversationId::PREFIX,
            MessageId::PREFIX,
        ],
        ["op", "run", "evt", "intake", "doc", "conv", "msg"]
    );
    assert_eq!(
        PREFIXES.iter().collect::<HashSet<_>>().len(),
        PREFIXES.len()
    );
}

#[test]
fn text_round_trips_and_debug_shows_the_wire_form() {
    let run = RunId::from_str(RUN).unwrap();
    assert_eq!(run.to_string(), RUN);
    assert_eq!(format!("{run:?}"), format!("RunId({RUN})"));
    let event = EventId::from_str(EVENT).unwrap();
    assert_eq!(event.to_string(), EVENT);
    let op = OperationId::from_str(ALPHA).unwrap();
    assert_eq!(op.to_string(), ALPHA);
    assert_eq!(format!("{op:?}"), format!("OperationId({ALPHA})"));
}

#[test]
fn serde_round_trips_the_wire_form() {
    let run = RunId::from_str(RUN).unwrap();
    let value = toml::Value::try_from(run).unwrap();
    assert_eq!(value, toml::Value::String(RUN.into()));
    assert_eq!(value.try_into::<RunId>().unwrap(), run);
    let op = OperationId::from_str(ALPHA).unwrap();
    let value = toml::Value::try_from(op).unwrap();
    assert_eq!(value, toml::Value::String(ALPHA.into()));
    assert_eq!(value.try_into::<OperationId>().unwrap(), op);
}

#[test]
fn both_decoders_reject_bare_malformed_foreign_and_invalid_forms() {
    let uuid = &RUN["run_".len()..];
    let wrong_prefix = IdError::WrongPrefix { expected: "run" };
    let cases = [
        (uuid.to_owned(), wrong_prefix),
        (format!("_{uuid}"), wrong_prefix),
        (format!("run{uuid}"), wrong_prefix),
        (format!("run-{uuid}"), wrong_prefix),
        (format!("RUN_{uuid}"), wrong_prefix),
        (format!("runx_{uuid}"), wrong_prefix),
        (format!(" run_{uuid}"), wrong_prefix),
        // Another type's prefix around a valid UUID of this type's version.
        (EVENT.to_owned(), wrong_prefix),
        (format!("op_{uuid}"), wrong_prefix),
        (
            format!("run_{}", uuid.to_uppercase()),
            IdError::NotCanonical,
        ),
        (
            format!("run_{}", uuid.replace('-', "")),
            IdError::NotCanonical,
        ),
        (format!("run_{{{uuid}}}"), IdError::NotCanonical),
        (format!("run_urn:uuid:{uuid}"), IdError::NotCanonical),
        (format!("{RUN} "), IdError::NotCanonical),
        (format!("{RUN}0"), IdError::NotCanonical),
        (
            "run_01890a5d-ac96-774b-bcce-b302099a805g".into(),
            IdError::NotCanonical,
        ),
        ("run_".into(), IdError::NotCanonical),
        // Valid UUIDs of the wrong version or variant.
        (
            "run_00000000-0000-0000-0000-000000000000".into(),
            IdError::WrongVersion { expected: 7 },
        ),
        (
            "run_01890a5d-ac96-474b-bcce-b302099a8057".into(),
            IdError::WrongVersion { expected: 7 },
        ),
        (
            "run_01890a5d-ac96-774b-7cce-b302099a8057".into(),
            IdError::WrongVersion { expected: 7 },
        ),
    ];
    for (text, want) in cases {
        assert_eq!(RunId::from_str(&text), Err(want), "{text:?}");
        let decoded = toml::Value::String(text.clone()).try_into::<RunId>();
        let message = decoded.unwrap_err().to_string();
        assert!(message.contains(&want.to_string()), "{text:?}: {message}");
    }
    // A run's UUID under the operation prefix: right prefix, wrong version.
    assert_eq!(
        OperationId::from_str(&format!("op_{uuid}")),
        Err(IdError::WrongVersion { expected: 5 })
    );
    assert_eq!(
        OperationId::from_str(RUN),
        Err(IdError::WrongPrefix { expected: "op" })
    );
    assert!(toml::Value::Integer(7).try_into::<RunId>().is_err());
}

#[test]
fn stored_bytes_round_trip_and_are_version_checked() {
    let run = RunId::from_str(RUN).unwrap();
    let bytes = run.to_bytes();
    assert_eq!(bytes[..4], [0x01, 0x89, 0x0a, 0x5d]);
    assert_eq!(RunId::from_bytes(bytes), Ok(run));
    assert_eq!(
        EventId::from_bytes(bytes).unwrap().to_string(),
        EVENT,
        "storage context, not the bytes, decides the type"
    );
    assert_eq!(
        OperationId::from_bytes(bytes),
        Err(IdError::WrongVersion { expected: 5 })
    );
    assert_eq!(
        RunId::from_bytes([0; 16]),
        Err(IdError::WrongVersion { expected: 7 })
    );
}

#[test]
fn operation_identity_is_a_fixed_vector_of_its_canonical_name() {
    assert_eq!(OperationId::derive(&name("alpha")).to_string(), ALPHA);
    assert_eq!(OperationId::derive(&name("bravo")).to_string(), BRAVO);
    // Neither the wire prefix nor another spelling feeds the derivation: other spellings are
    // not names at all.
    for text in [
        "",
        "Alpha",
        " alpha",
        "alpha ",
        "op_alpha",
        "al_pha",
        &"a".repeat(33),
    ] {
        assert!(OperationName::parse(text).is_err(), "{text:?}");
    }
    assert!(OperationName::parse(&"a".repeat(32)).is_ok());
}

// Independently computed with Bun node:crypto SHA-1 over namespace || name, then UUID bits.
const MESSAGE_ID: &str = "intake_68d3a565-bc53-513a-9ad7-2be876b73168";
const FALLBACK: &str = "intake_97d9b99b-ae03-5798-a38e-635b6568fa72";
const RAW_FALLBACK: &[u8] = b"Date: D\nFrom: F\nSubject: One\nSubject: Two\n\nBody\r\n";

#[test]
fn intake_identity_normalizes_message_id_without_folding_case_or_using_other_content() {
    for raw in [
        &b"Message-ID: <AbC@example.test>\r\n\r\nbody"[..],
        b"mESSAGE-id \t: \r\n\t<AbC@example.test>\t \n\nother body",
        b"Message-ID: AbC@example.test",
        b"Received: x\n Message-ID: <a@b>\nMessage-ID: <AbC@example.test>",
        b"Date: D\nFrom: F\nSubject: One\nMessage-ID: <AbC@example.test>\n\nbody",
        b"Date: E\nFrom: G\nSubject: Two\nMessage-ID: <AbC@example.test>\n\nbody",
    ] {
        let id = IntakeId::derive(raw);
        assert_eq!(id.to_string(), MESSAGE_ID, "{raw:?}");
        assert_eq!(IntakeId::from_bytes(id.to_bytes()), Ok(id));
        assert_eq!(MESSAGE_ID.parse(), Ok(id));
    }
    for raw in [
        b"Message-ID: <abc@example.test>",
        b"Message-ID: <AbC@Example.test>",
    ] {
        assert_ne!(IntakeId::derive(raw).to_string(), MESSAGE_ID);
    }
    assert_eq!(
        IntakeId::from_bytes(RUN.parse::<RunId>().unwrap().to_bytes()),
        Err(IdError::WrongVersion { expected: 5 })
    );
}

#[test]
fn intake_identity_ignores_comments_only_around_bracketed_message_ids() {
    for value in [
        &b"<AbC@example.test> (original)"[..],
        b"(original) <AbC@example.test>",
        b"(first) <AbC@example.test> (last)",
        b"(first)<AbC@example.test>(last)",
        b"(first)(second) \t<AbC@example.test> (third)(fourth)",
        b"(outer (inner) outer) <AbC@example.test>",
        b"(escaped \\) and \\() <AbC@example.test>",
        b"(<x@y>) <AbC@example.test> (<y@x>)",
        b"(folded\r\n\tcomment) <AbC@example.test>\r\n (also folded)",
        b"(\xff\x01) <AbC@example.test> (\xc3\xa9)",
    ] {
        let raw = [b"Message-ID: ", value, b"\n", RAW_FALLBACK].concat();
        assert_eq!(IntakeId::derive(&raw).to_string(), MESSAGE_ID, "{value:?}");
    }
    let original = IntakeId::derive(
        &[
            &b"Message-ID: (original) <AbC@example.test>\n"[..],
            RAW_FALLBACK,
        ]
        .concat(),
    );
    for value in [
        &b"(original) <other@example.test>"[..],
        b"(original) <abc@example.test>",
    ] {
        let raw = [b"Message-ID: ", value, b"\n", RAW_FALLBACK].concat();
        let id = IntakeId::derive(&raw);
        assert_ne!(id, original);
        assert_ne!(id.to_string(), FALLBACK);
    }
}

#[test]
fn intake_identity_preserves_message_id_domain_literals() {
    let derive = |value: &str| {
        let header = format!("Message-ID: {value}\n");
        IntakeId::derive(&[header.as_bytes(), RAW_FALLBACK].concat()).to_string()
    };
    // These UUIDv5 vectors were computed with Bun node:crypto, as above.
    let literal = "intake_c03bbda0-dc38-55a3-942a-f1189b33dab0";
    for value in [
        "<AbC@[(x)<y>]>",
        "AbC@[(x)<y>]",
        "(first) <AbC@[(x)<y>]> (last)",
    ] {
        assert_eq!(derive(value), literal, "{value}");
    }
    let mut ids = HashSet::from([literal.to_owned(), FALLBACK.to_owned()]);
    for value in [
        "<One@[(x)<y>]>",
        "<abc@[(x)<y>]>",
        "<AbC@[(z)<y>]>",
        "<a@[(x)@y]>",
        "<b@[(x)@y]>",
    ] {
        assert!(ids.insert(derive(value)), "{value}");
    }
    assert_eq!(
        derive("<a@[]>"),
        "intake_ebbdadb5-1c63-5800-86f5-2067263e896b"
    );
    for value in ["<a@[b]>", "a@[b]"] {
        assert_eq!(derive(value), "intake_092d06eb-4311-5006-990f-5a3ccb14a8b9");
    }
}

#[test]
fn intake_identity_preserves_utf8_message_id_bytes() {
    let derive = |value: &str| {
        let header = format!("Message-ID: {value}\n");
        IntakeId::derive(&[header.as_bytes(), RAW_FALLBACK].concat()).to_string()
    };
    // These UUIDv5 vectors were computed with Bun node:crypto, as above.
    let cafe = "intake_5e4243da-e5d9-57c1-9488-8537f602206d";
    for (value, expected) in [
        ("<caf\u{e9}@example.org>", cafe),
        ("caf\u{e9}@example.org", cafe),
        ("(before) <caf\u{e9}@example.org> (after)", cafe),
        (
            "<th\u{e9}@example.org>",
            "intake_72b95572-feb1-565e-b477-57820491af97",
        ),
        (
            "<cafe\u{301}@example.org>",
            "intake_3e444c9e-fb65-5326-aed7-8f68c5a3a790",
        ),
        (
            "<a@ex\u{e4}mple.org>",
            "intake_ca7b98a4-36aa-5b69-a116-97ef270534ac",
        ),
        (
            "<a@[caf\u{e9}]>",
            "intake_1d149bec-2d9f-5fe6-a67f-30a3b1d86d80",
        ),
    ] {
        assert_eq!(derive(value), expected, "{value}");
    }
    assert_ne!(derive("<CAF\u{c9}@example.org>"), cafe);

    let mut ids = HashSet::from([FALLBACK.to_owned()]);
    for value in ["<a@[(\u{e9})]>", "<b@[(\u{e9})]>"] {
        assert!(ids.insert(derive(value)), "{value}");
    }

    assert_eq!(
        IntakeId::derive(b"Message-ID: <a@[b>(\xff]>)"),
        IntakeId::derive(b"Message-ID: <a@[b>")
    );
}

#[test]
fn absent_or_unusable_message_id_uses_the_stable_fallback() {
    assert_eq!(IntakeId::derive(RAW_FALLBACK).to_string(), FALLBACK);
    let mut mismatches = Vec::new();
    for header in [
        &b"Message-ID: \t\n"[..],
        b"Message-ID: <a@b>\nMessage-ID: <a@b>\n",
        b"Message-ID: <a@b>\nMessage-ID: malformed\n",
        b"Message-ID: malformed\nMessage-ID: <a@b>\n",
        b"Received: x\n Message-ID: <a@b>\n",
        b" Message-ID: <a@b>\n",
        b"Message-ID: <a@b> (open\n",
        b"Message-ID: <a@b> x)\n",
        b"Message-ID: <a@b> (x\\)\n",
        b"Message-ID: <a@b> (x\\\n",
        b"Message-ID: (c) a@b\n",
        b"Message-ID: a@b (c)\n",
        b"Message-ID: (<a@b>)\n",
        b"Message-ID: <a@b> x\n",
        b"Message-ID: <a@b> (c) <c@d>\n",
        b"Message-ID: <a@b(c)>\n",
        b"Message-ID: <<a@b>>\n",
        b"Message-ID: <a@b\n",
        b"Message-ID: <a<b@c>\n",
        b"Message-ID: a<b@c\n",
        b"Message-ID: a>b@c\n",
        b"Message-ID: a(b@c\n",
        b"Message-ID: a)b@c\n",
        b"Message-ID: <a@[(x)>\n",
        b"Message-ID: <a@[(x) >\n",
        b"Message-ID: <a@[(x)]\n",
        b"Message-ID: <a@[(x)]c>\n",
        b"Message-ID: a@[(x)]c\n",
        b"Message-ID: <a@[(x) ]>\n",
        b"Message-ID: <a@[(x)\x7f]>\n",
        b"Message-ID: <a@[(\\x)]>\n",
        b"Message-ID: <a@[([)]>\n",
        b"Message-ID: <a(b@[c]>\n",
        b"Message-ID: <@[(x)]>\n",
        b"Message-ID: <a@[(x)]> x\n",
        b"Message-ID: <a@[b>(]>)\n",
        b"Message-ID: <a@[b>(])\n",
        b"Message-ID: <a @b>\n",
        b"Message-ID: <a@\xff>\n",
        b"Message-ID: <\xc3@\xa9>\n",
        b"Message-ID: <\xff@b>\n",
        b"Message-ID: <a@[\xff]>\n",
        b"Message-ID: <a@[(\xff)]>\n",
        b"Message-ID: a@\xff\n",
        b"Message-ID: <a@\x7f>\n",
        b"Message-ID: <ab>\n",
        b"Message-ID: <@b>\n",
        b"Message-ID: <a@b@>\n",
        b"Message-ID <a@b>\n",
    ] {
        let raw = [header, RAW_FALLBACK].concat();
        let actual = IntakeId::derive(&raw).to_string();
        if actual != FALLBACK {
            mismatches.push((String::from_utf8_lossy(header), actual));
        }
    }
    assert!(mismatches.is_empty(), "expected {FALLBACK}: {mismatches:?}");
    assert_eq!(
        IntakeId::derive(b"Message-ID: a@b@c"),
        IntakeId::derive(b"Message-ID: <a@b@c>")
    );
    assert_ne!(
        IntakeId::derive(b"Message-ID: a@b@c"),
        IntakeId::derive(b"")
    );
}

#[test]
fn fallback_ignores_trace_headers_and_line_endings_but_not_selected_fields_or_body() {
    assert_eq!(
        IntakeId::derive(
            b"Received: trace\r\ndATE: \r\n D \r\nDelivered-To: x\r\nFrom:\tF\r\n\
              Subject: One\r\nX-Filter: pass\r\nSubject:\r\n\tTwo\r\n\r\nBody\r\n"
        )
        .to_string(),
        FALLBACK
    );
    for raw in [
        &b"Date: E\nFrom: F\nSubject: One\nSubject: Two\n\nBody\r\n"[..],
        b"Date: D\nFrom: G\nSubject: One\nSubject: Two\n\nBody\r\n",
        b"Date: D\nFrom: F\nSubject: Two\nSubject: One\n\nBody\r\n",
        b"Date: D\nFrom: F\nSubject: One\nSubject: Two\n\nBody\n",
        b"Date: D\nFrom: F\nSubject: One\nSubject: Two\n\n",
    ] {
        assert_ne!(IntakeId::derive(raw).to_string(), FALLBACK);
    }
    assert_ne!(IntakeId::derive(b"Subject:\n"), IntakeId::derive(b""));
    assert_eq!(
        IntakeId::derive(b"Subject: one two"),
        IntakeId::derive(b"Subject: one\r\n two\n\n")
    );
    assert_ne!(
        IntakeId::derive(b"Subject: one\r"),
        IntakeId::derive(b"Subject: one\r\n")
    );
    assert_ne!(
        IntakeId::derive(b"\nMessage-ID: <AbC@example.test>").to_string(),
        MESSAGE_ID
    );
}

#[test]
fn document_identity_uses_the_intake_bytes_and_big_endian_position() {
    let intake = MESSAGE_ID.parse().unwrap();
    // Node crypto: SHA-1 over namespace, UUID bytes, and packed u32; set v5 and RFC variant bits.
    for (position, wire) in [
        (0, "doc_d826f94f-698a-5537-a5d0-956ef8bd1962"),
        (1, "doc_2ed2fb35-7102-5b4c-bab8-c4947047f56e"),
        (256, "doc_90c069ee-6761-5948-a6bb-6277cff64355"),
    ] {
        let doc = DocumentId::derive(intake, PartPosition::new(position));
        assert_eq!(doc.to_string(), wire);
        assert_eq!(format!("{doc:?}"), format!("DocumentId({wire})"));
        assert_eq!(wire.parse(), Ok(doc));
        assert_eq!(DocumentId::from_bytes(doc.to_bytes()), Ok(doc));
        let value = toml::Value::try_from(doc).unwrap();
        assert_eq!(value, toml::Value::String(wire.into()));
        assert_eq!(value.try_into::<DocumentId>().unwrap(), doc);
    }
    assert!(RUN.parse::<DocumentId>().is_err());
}

#[test]
fn each_attempt_is_a_fresh_version_7_identity_of_the_same_operation() {
    let op = OperationId::derive(&name("alpha"));
    let (first, second) = (RunId::generate(), RunId::generate());
    assert_ne!(first, second);
    for run in [first, second] {
        assert_eq!(RunId::from_str(&run.to_string()), Ok(run));
    }
    assert_eq!(OperationId::derive(&name("alpha")), op);
    assert_ne!(EventId::generate(), EventId::generate());
}
