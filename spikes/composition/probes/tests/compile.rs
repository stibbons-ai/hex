//! Builds each probe's rejected variant and checks it fails for the expected reason only.

use std::path::Path;
use std::process::Command;

use composition_spike_inner::application::Document;
use composition_spike_inner::domain::{ReceivedAt, UtcOffset, filing_month};
use composition_spike_probes::{LogModule, mutable_component};

/// Every `error[...]` line of `cargo check` with `feature` enabled.
fn errors(feature: &str) -> Vec<String> {
    let output = Command::new(env!("CARGO"))
        .args(["check", "--frozen", "--quiet", "--message-format=short"])
        .args([
            "--package",
            "composition-spike-probes",
            "--features",
            feature,
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env(
            "CARGO_TARGET_DIR",
            Path::new(env!("CARGO_TARGET_TMPDIR")).join("probes"),
        )
        .output()
        .unwrap();
    assert!(!output.status.success(), "{feature} compiled");
    String::from_utf8(output.stderr)
        .unwrap()
        .lines()
        .filter(|line| line.contains(": error"))
        .map(str::to_owned)
        .collect()
}

fn assert_rejected(feature: &str, code: &str, messages: &[&str]) {
    let errors = errors(feature);
    assert!(!errors.is_empty(), "{feature}: no error");
    for error in &errors {
        assert!(
            error.starts_with("probes/src/lib.rs:"),
            "{feature}: {error}"
        );
        assert!(
            error.contains(&format!("error[{code}]")),
            "{feature}: {error}"
        );
        assert!(
            messages.iter().any(|message| error.contains(message)),
            "{feature}: {error}"
        );
    }
}

#[test]
fn container_rejects_a_borrowed_component() {
    assert_rejected(
        "borrowed_component",
        "E0597",
        &["`table` does not live long enough"],
    );
}

#[test]
fn container_rejects_a_provider_of_a_borrowed_log() {
    assert_rejected(
        "borrowed_provider",
        "E0597",
        &["`sink` does not live long enough"],
    );
}

#[test]
fn container_hands_out_components_only_by_shared_reference() {
    assert_rejected(
        "mutable_component",
        "E0596",
        &["cannot borrow `*log` as mutable, as it is behind a `&` reference"],
    );
}

#[test]
fn container_rejects_a_single_threaded_component() {
    assert_rejected(
        "single_thread_component",
        "E0277",
        &[
            "`Rc<str>` cannot be sent between threads safely",
            "`Rc<str>` cannot be shared between threads safely",
        ],
    );
}

#[test]
fn container_rejects_the_application_port_as_interface() {
    assert_rejected(
        "framework_free_port_component",
        "E0277",
        &[
            "the trait bound `(dyn DateExtractor + Send + Sync + 'static): Interface` is not satisfied",
        ],
    );
}

#[test]
fn a_component_is_never_exclusively_owned() {
    let document = Document {
        name: "undated.txt".into(),
        bytes: Vec::new(),
        received_at: ReceivedAt::from_unix_seconds(0).unwrap(),
    };
    let (month, _) = filing_month(
        None,
        document.received_at,
        UtcOffset::from_minutes(0).unwrap(),
    );

    assert!(!mutable_component(
        &LogModule::builder().build(),
        &document,
        month
    ));
}
