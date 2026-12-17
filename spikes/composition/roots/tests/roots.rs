//! Both composition roots drive the same use case with the same inputs.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use composition_spike_inner::application::Document;
use composition_spike_inner::domain::{DocumentDate, ReceivedAt};
use composition_spike_roots::startup::block_on;
use composition_spike_roots::{explicit, shaku_root};

/// 2026-11-30T23:30:00Z: still November in UTC, already December at UTC+1.
const RECEIVED: i64 = 1_796_081_400;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fixtures")
        .join(name)
}

fn documents() -> Vec<Document> {
    [
        "invoice.txt",
        "undated.txt",
        "impossible-date.txt",
        "scan.bin",
    ]
    .map(|name| Document {
        name: name.into(),
        bytes: fs::read(fixture(name)).unwrap(),
        received_at: ReceivedAt::from_unix_seconds(RECEIVED).unwrap(),
    })
    .into()
}

fn fresh_path(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_file(&path);
    path
}

fn date(text: &str) -> Option<DocumentDate> {
    Some(text.parse().unwrap())
}

fn join(workers: Vec<JoinHandle<String>>) -> Vec<String> {
    workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect()
}

#[test]
fn production_adapters_file_the_same_way_under_both_roots() {
    let expected = [
        "invoice.txt -> 2026-11 (document date)",
        "undated.txt -> 2026-12 (received date)",
        "impossible-date.txt failed: date extraction failed",
        "scan.bin failed: date extraction failed",
    ];
    let explicit_log = fresh_path("explicit-production.log");
    let shaku_log = fresh_path("shaku-production.log");

    // Each root returns once startup is awaited and its workers are started; the workers own
    // their shares and are joined here, after the composing future has completed.
    let explicit = block_on(explicit::production(
        &fixture("utc-plus-1.toml"),
        &explicit_log,
        documents(),
    ))
    .unwrap();
    let shaku = block_on(shaku_root::production(
        &fixture("utc-plus-1.toml"),
        &shaku_log,
        documents(),
    ))
    .unwrap();

    assert_eq!(join(explicit), expected);
    assert_eq!(join(shaku), expected);
    assert_eq!(
        fs::read_to_string(explicit_log).unwrap(),
        "undated.txt 2026-12\n"
    );
    assert_eq!(
        fs::read_to_string(shaku_log).unwrap(),
        "undated.txt 2026-12\n"
    );
}

#[test]
fn replacement_adapters_change_the_outcome_under_both_roots() {
    let expected = [
        "invoice.txt -> 2025-01 (document date)",
        "undated.txt -> 2026-12 (received date)",
        "impossible-date.txt failed: date extraction failed",
        "scan.bin -> 2026-03 (document date)",
    ];
    let dates = [
        ("invoice.txt", date("2025-01-15")),
        ("undated.txt", None),
        ("scan.bin", date("2026-03-02")),
    ];

    // Explicit: the fixture table and the recorded lines stay on this stack frame, borrowed.
    let mut explicit_recorded = Vec::new();
    let explicit = block_on(explicit::with_replacements(
        &fixture("utc-plus-1.toml"),
        &dates,
        &mut explicit_recorded,
        &documents(),
    ));

    // Shaku: the container needs an owned table and shared, locked lines.
    let shaku_recorded = Arc::new(Mutex::new(Vec::new()));
    let shaku = block_on(shaku_root::with_replacements(
        &fixture("utc-plus-1.toml"),
        dates
            .iter()
            .map(|(name, date)| ((*name).to_owned(), *date))
            .collect(),
        Arc::clone(&shaku_recorded),
        &documents(),
    ));

    assert_eq!(explicit.unwrap(), expected);
    assert_eq!(shaku.unwrap(), expected);
    assert_eq!(explicit_recorded, ["undated.txt 2026-12"]);
    assert_eq!(*shaku_recorded.lock().unwrap(), ["undated.txt 2026-12"]);
}

/// Stock shaku_derive: a required parameter the root omits panics at `build()`, at runtime.
#[test]
#[should_panic(expected = "no default value")]
fn shaku_root_without_startup_parameters_panics_at_build() {
    let _ = shaku_root::FilingModule::builder().build();
}
