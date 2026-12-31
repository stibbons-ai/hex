mod labels;
mod report;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::{env, fs};

use hex_adapters::{clock::SystemClock, diagnose, mime::MimeEmail};
use hex_application::{
    CandidatePart, Document, DocumentReadError, DocumentStore, DocumentStoreError,
    ExtractDocuments, Extraction, IntakeWork, LedgerError, PendingIntakeRow, ReadEmail,
    StoredDocument, UnreadableEmail,
};
use hex_domain::{
    DocumentId, DocumentReceived, IntakeFailure, IntakeId, IntakeState, OccurredAt, PartPosition,
    RunId,
};

use labels::ExpectedIntake;
use report::{Outcome, Report, Row};

fn main() -> ExitCode {
    if env::var_os("CI").is_some_and(|value| !value.is_empty()) {
        diagnose!("hex-eval: manual only; CI is set");
        return ExitCode::FAILURE;
    }
    let mut args = env::args_os().skip(1);
    let (folder, private) = match (args.next(), args.next()) {
        (None, None) => (
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/fixtures/synthetic"),
            false,
        ),
        (Some(folder), None) if !folder.as_encoded_bytes().starts_with(b"-") => {
            (PathBuf::from(folder), true)
        }
        _ => {
            diagnose!("Usage: hex-eval [folder]");
            return ExitCode::from(2);
        }
    };
    match measure(&folder, private) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            diagnose!("hex-eval: {error}");
            ExitCode::FAILURE
        }
    }
}

fn measure(folder: &Path, private: bool) -> Result<(), String> {
    let labels = labels::load(folder)?;
    let mime = MimeEmail::default();
    let rows = labels
        .into_iter()
        .map(|expected| {
            let path = folder.join(&expected.file);
            let raw = fs::read(&path).map_err(|error| format!("{path:?}: {error}"))?;
            score(&mime, raw, expected).map_err(|error| format!("{path:?}: {error}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Report::new(rows, private)
        .write()
        .map_err(|error| format!("eval-results: {error}"))
}

fn score(mime: &MimeEmail, raw: Vec<u8>, expected: ExpectedIntake) -> Result<Row, String> {
    let intake = Intake {
        id: IntakeId::derive(&raw),
        run: RunId::generate(),
        raw: Cell::new(Some(raw)),
        state: Cell::new(IntakeState::Pending),
    };
    let email = NamedParts {
        mime,
        names: RefCell::default(),
    };
    let documents = MemoryDocuments::default();
    let extraction = ExtractDocuments::new(&intake, &email, &documents, &SystemClock)
        .extract(intake.id)
        .map_err(|error| error.to_string())?
        .ok_or("Intake not pending")?;
    let (outcome, detected): (_, HashSet<_>) = match extraction {
        Extraction::Extracted(ids) => (Outcome::Extracted, ids.into_iter().collect()),
        Extraction::Failed {
            cause: IntakeFailure::NoDocuments,
            ..
        } => (Outcome::NoDocuments, HashSet::new()),
        Extraction::Failed {
            cause: IntakeFailure::UnreadableEmail,
            ..
        } => (Outcome::UnreadableEmail, HashSet::new()),
    };
    let mut labels: HashMap<_, _> = expected
        .documents
        .iter()
        .enumerate()
        .map(|(index, doc)| (doc.file_name.as_str(), (index, None)))
        .collect();
    let mut true_positives = 0;
    let mut false_positives = Vec::new();
    for (position, name) in email.names.into_inner() {
        let hit = detected.contains(&DocumentId::derive(intake.id, position));
        if let Some((index, label)) = labels.get_mut(name.as_str()) {
            if label.replace(hit).is_some() {
                return Err(format!(
                    "Document {}: ambiguous label: multiple MIME candidates",
                    *index + 1
                ));
            }
            true_positives += usize::from(hit);
        } else if hit {
            false_positives.push(name);
        }
    }
    let misses = expected
        .documents
        .iter()
        .filter(|doc| labels[doc.file_name.as_str()].1 != Some(true))
        .map(|doc| doc.file_name.clone())
        .collect();
    Ok(Row {
        file: expected.file,
        outcome,
        true_positives,
        misses,
        false_positives,
    })
}

// Capture candidate names on the very same MIME read the extractor uses, including decorations.
struct NamedParts<'a> {
    mime: &'a MimeEmail,
    names: RefCell<Vec<(PartPosition, String)>>,
}

impl ReadEmail for NamedParts<'_> {
    fn parts<'a>(&self, raw: &'a [u8]) -> Result<Vec<CandidatePart<'a>>, UnreadableEmail> {
        let parts = self.mime.parts(raw)?;
        self.names.borrow_mut().extend(parts.iter().map(|part| {
            let name = part
                .name
                .as_deref()
                .filter(|name| !name.is_empty())
                .map_or_else(|| format!("part-{}", part.position.get()), str::to_owned);
            (part.position, name)
        }));
        Ok(parts)
    }
}

struct Intake {
    id: IntakeId,
    run: RunId,
    raw: Cell<Option<Vec<u8>>>,
    state: Cell<IntakeState>,
}

impl Intake {
    fn pending(&self) -> bool {
        self.state.get() == IntakeState::Pending
    }

    fn record(&self, id: IntakeId, run: RunId, state: IntakeState) -> Result<(), LedgerError> {
        if id != self.id || run != self.run || !self.pending() {
            return Err(LedgerError::NotPending);
        }
        self.state.set(state);
        Ok(())
    }
}

impl IntakeWork for Intake {
    fn last_pending(&self) -> Result<i64, LedgerError> {
        Ok(i64::from(self.pending()))
    }

    fn next_pending(&self, after: i64) -> Result<Option<PendingIntakeRow>, LedgerError> {
        Ok((after < 1 && self.pending()).then_some((1, Ok(self.id))))
    }

    fn load_pending(&self, id: IntakeId) -> Result<Option<(RunId, Vec<u8>)>, LedgerError> {
        if id != self.id || !self.pending() {
            return Ok(None);
        }
        // The eval extracts each Intake exactly once; transfer its buffer without copying.
        self.raw
            .take()
            .map(|raw| Some((self.run, raw)))
            .ok_or(LedgerError::NotPending)
    }

    fn hand_off(&self, received: &DocumentReceived) -> Result<(), LedgerError> {
        // The eval measures Document detection, not downstream processing.
        if received.intake != self.id || !self.pending() {
            return Err(LedgerError::NotPending);
        }
        Ok(())
    }

    fn record_extracted(&self, id: IntakeId, run: RunId) -> Result<(), LedgerError> {
        self.record(id, run, IntakeState::Extracted)
    }

    fn record_failed(
        &self,
        id: IntakeId,
        run: RunId,
        cause: IntakeFailure,
    ) -> Result<(), LedgerError> {
        self.record(id, run, IntakeState::Failed(cause))
    }
}

#[derive(Default)]
struct MemoryDocuments(RefCell<HashMap<DocumentId, StoredDocument>>);

impl DocumentStore for MemoryDocuments {
    fn put(
        &self,
        id: DocumentId,
        document: &Document<'_>,
        at: OccurredAt,
    ) -> Result<(), DocumentStoreError> {
        match self.0.borrow_mut().entry(id) {
            Entry::Occupied(entry) if entry.get().document != *document => {
                Err(DocumentStoreError::Conflict)
            }
            Entry::Occupied(_) => Ok(()),
            Entry::Vacant(entry) => {
                entry.insert(StoredDocument {
                    document: Document {
                        kind: document.kind,
                        name: document.name.as_deref().map(|name| name.to_owned().into()),
                        bytes: document.bytes.as_ref().to_vec().into(),
                    },
                    stored_at: at,
                });
                Ok(())
            }
        }
    }

    fn get(&self, id: DocumentId) -> Result<Option<StoredDocument>, DocumentReadError> {
        Ok(self.0.borrow().get(&id).cloned())
    }

    fn purge_through(&self, _cutoff: OccurredAt) -> Result<usize, LedgerError> {
        unreachable!("the eval never expires Documents")
    }
}
