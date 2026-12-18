//! The DateExtractor port over Rig against a controlled Anthropic-format peer:
//! native Document blocks, typed outcomes and redacted typed failures.

mod support;

use base64::Engine as _;
use rig_core::providers::anthropic::AnthropicConfig;
use rig_loop::model::{
    Cause, DateExtractor, DateOutcome, DocumentDate, DocumentInput, MediaKind, ModelError,
};
use rig_loop::rig_anthropic::RigAnthropic;
use serde_json::{Value, json};
use std::time::Duration;
use support::{Peer, message};

const PDF: &[u8] = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n1 0 obj <<>> endobj\n\x00\xff\x80 Rechnungsdatum 03.11.2026\n%%EOF\n";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89";
const JPEG: &[u8] = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xd9";
const SECRET: &str = "sk-ant-LEAKED-SECRET Rechnung an Daniel, IBAN DE00";

fn extractor(url: &str, timeout: Duration) -> RigAnthropic {
    let config = AnthropicConfig::new("synthetic-not-a-key").with_base_url(url);
    RigAnthropic::new(config, "spike-model", timeout).unwrap()
}

fn reply_text(text: &str) -> (u16, String) {
    message(json!([{"type": "text", "text": text}]), "end_turn")
}

fn extract_with(
    reply: (u16, String),
    kind: MediaKind,
    bytes: &[u8],
) -> (Result<DateOutcome, ModelError>, Vec<Value>) {
    let peer = Peer::start(move |_| reply.clone());
    let outcome =
        extractor(&peer.url, Duration::from_secs(5)).extract(&DocumentInput { kind, bytes });
    (outcome, peer.requests())
}

fn decoded(block: &Value) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(block["source"]["data"].as_str().unwrap())
        .unwrap()
}

#[test]
fn pdf_travels_as_a_native_document_block_and_yields_its_date() {
    let (outcome, requests) = extract_with(
        reply_text(r#"{"document_date":"2026-11-03"}"#),
        MediaKind::Pdf,
        PDF,
    );
    assert_eq!(
        outcome,
        Ok(DateOutcome::Found(
            DocumentDate::parse("2026-11-03").unwrap()
        ))
    );
    let [request] = requests.as_slice() else {
        panic!("one request")
    };
    let block = &request["messages"][0]["content"][0];
    assert_eq!(block["type"], "document");
    assert_eq!(block["source"]["type"], "base64");
    assert_eq!(block["source"]["media_type"], "application/pdf");
    assert_eq!(decoded(block), PDF);
    let schema = &request["output_config"]["format"];
    assert_eq!(schema["type"], "json_schema");
    assert_eq!(schema["schema"]["required"], json!(["document_date"]));
}

#[test]
fn images_travel_as_native_image_blocks_and_null_means_absent() {
    for (kind, bytes, media_type) in [
        (MediaKind::Png, PNG, "image/png"),
        (MediaKind::Jpeg, JPEG, "image/jpeg"),
    ] {
        let (outcome, requests) =
            extract_with(reply_text(r#"{"document_date":null}"#), kind, bytes);
        assert_eq!(outcome, Ok(DateOutcome::Absent), "{media_type}");
        let block = &requests[0]["messages"][0]["content"][0];
        assert_eq!(block["type"], "image", "{media_type}");
        assert_eq!(block["source"]["media_type"], media_type);
        assert_eq!(decoded(block), bytes, "{media_type}");
    }
}

/// Rig injects adaptive thinking for a catalogued context-binding Claude id;
/// the synthetic id the other tests use gets none. Observed wire, not
/// provider acceptance.
#[test]
fn catalogued_claude_model_gets_injected_adaptive_thinking() {
    for (model, thinking) in [
        (
            "claude-opus-5-5",
            json!({"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "drop_block"}}),
        ),
        ("spike-model", Value::Null),
    ] {
        let peer = Peer::start(|_| reply_text(r#"{"document_date":null}"#));
        let config = AnthropicConfig::new("synthetic-not-a-key").with_base_url(&peer.url);
        let outcome = RigAnthropic::new(config, model, Duration::from_secs(5))
            .unwrap()
            .extract(&DocumentInput {
                kind: MediaKind::Pdf,
                bytes: PDF,
            });
        assert_eq!(outcome, Ok(DateOutcome::Absent), "{model}");
        assert_eq!(peer.requests()[0]["thinking"], thinking, "{model}");
    }
}

#[test]
fn malformed_structured_output_is_a_failure_not_an_absent_date() {
    for text in [
        r#"{"document_date":"2026-02-30"}"#,
        r#"{"document_date":"03.11.2026"}"#,
        r#"{"document_date":"2026/11/03"}"#,
        r#"{"document_date":"2026/11-03"}"#,
        r#"{"document_date":"2026-11/03"}"#,
        r#"{}"#,
        r#"{"document_date":null,"extra":1}"#,
        "The date is 2026-11-03.",
    ] {
        let (outcome, _) = extract_with(reply_text(text), MediaKind::Pdf, PDF);
        assert_eq!(
            outcome,
            Err(ModelError::Permanent(Cause::InvalidOutput)),
            "{text}"
        );
    }
}

#[test]
fn date_parser_requires_hyphen_separators_in_both_positions() {
    assert!(DocumentDate::parse("2026-11-03").is_some());
    for text in ["2026/11/03", "2026/11-03", "2026-11/03", "2026.11.03"] {
        assert_eq!(DocumentDate::parse(text), None, "{text}");
    }
}

#[test]
fn valid_output_from_a_failed_or_truncated_turn_is_not_a_date() {
    let valid = json!([{"type": "text", "text": r#"{"document_date":"2026-11-03"}"#}]);
    for (stop_reason, expected) in [
        ("max_tokens", Cause::Truncated),
        ("foo", Cause::InvalidOutput),
        ("refusal", Cause::InvalidOutput),
    ] {
        let (outcome, _) = extract_with(message(valid.clone(), stop_reason), MediaKind::Pdf, PDF);
        assert_eq!(
            outcome,
            Err(ModelError::Permanent(expected)),
            "{stop_reason}"
        );
    }
}

#[test]
fn provider_failures_map_to_typed_redacted_errors() {
    let hostile = |status: u16| {
        (
            status,
            json!({"type": "error", "error": {"type": "x", "message": SECRET}}).to_string(),
        )
    };
    let cases = [
        (hostile(429), ModelError::Retryable(Cause::RateLimited)),
        (
            hostile(529),
            ModelError::Retryable(Cause::Unavailable { status: 529 }),
        ),
        (
            hostile(500),
            ModelError::Retryable(Cause::Unavailable { status: 500 }),
        ),
        (
            hostile(400),
            ModelError::Permanent(Cause::Rejected { status: 400 }),
        ),
        (hostile(401), ModelError::Permanent(Cause::Authentication)),
        (
            (200, format!("<html>{SECRET}</html>")),
            ModelError::Permanent(Cause::InvalidResponse),
        ),
    ];
    for (reply, expected) in cases {
        let (outcome, requests) = extract_with(reply.clone(), MediaKind::Pdf, PDF);
        let error = outcome.unwrap_err();
        assert_eq!(error, expected, "{}", reply.0);
        assert_eq!(requests.len(), 1, "adapter does not retry by itself");
        let shown = format!("{error} {error:?}");
        assert!(
            !shown.contains("LEAKED") && !shown.contains("IBAN"),
            "{shown}"
        );
    }
}

#[test]
fn stalled_and_unreachable_peers_are_retryable() {
    let peer = Peer::start(|_| {
        std::thread::sleep(Duration::from_secs(2));
        reply_text(r#"{"document_date":null}"#)
    });
    let outcome = extractor(&peer.url, Duration::from_millis(200)).extract(&DocumentInput {
        kind: MediaKind::Pdf,
        bytes: PDF,
    });
    assert_eq!(outcome, Err(ModelError::Retryable(Cause::Timeout)));

    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let outcome = extractor(&url, Duration::from_secs(5)).extract(&DocumentInput {
        kind: MediaKind::Pdf,
        bytes: PDF,
    });
    assert_eq!(outcome, Err(ModelError::Retryable(Cause::Transport)));
}
