//! Extracting one accepted Intake. The Intake stays pending until every Document is stored
//! and handed off. Replay closes the gap between the two stores without duplicating work
//! or restoring expired bytes.

use std::borrow::Cow;
use std::time::Duration;
use std::{error::Error, fmt};

use hex_domain::{
    DocumentId, DocumentReceived, DocumentType, EventId, IntakeFailure, IntakeId, OccurredAt,
    PartPosition, RunId,
};

use crate::{Clock, LedgerError};

pub struct CandidatePart<'a> {
    pub position: PartPosition,
    pub declared_type: Cow<'a, str>,
    pub name: Option<Cow<'a, str>>,
    pub referenced_by_cid: bool,
    pub bytes: Cow<'a, [u8]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnreadableEmail;

pub trait ReadEmail {
    fn parts<'a>(&self, raw: &'a [u8]) -> Result<Vec<CandidatePart<'a>>, UnreadableEmail>;
}

#[derive(Clone, PartialEq, Eq)]
pub struct Document<'a> {
    pub kind: DocumentType,
    pub name: Option<Cow<'a, str>>,
    pub bytes: Cow<'a, [u8]>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct StoredDocument {
    pub document: Document<'static>,
    pub stored_at: OccurredAt,
}

#[derive(Debug)]
pub enum DocumentStoreError {
    Conflict,
    Storage(LedgerError),
}

impl From<LedgerError> for DocumentStoreError {
    fn from(error: LedgerError) -> Self {
        Self::Storage(error)
    }
}

impl fmt::Display for DocumentStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict => f.write_str("a different Document is already stored under this ID"),
            Self::Storage(error) => error.fmt(f),
        }
    }
}

impl Error for DocumentStoreError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentExpired {
    pub document: DocumentId,
    pub stored_at: OccurredAt,
}

impl fmt::Display for DocumentExpired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Document {} expired and must be supplied again",
            self.document
        )
    }
}

impl Error for DocumentExpired {}

#[derive(Debug)]
pub enum DocumentReadError {
    Expired(DocumentExpired),
    Storage(LedgerError),
}

impl fmt::Display for DocumentReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Expired(error) => error.fmt(f),
            Self::Storage(error) => error.fmt(f),
        }
    }
}

impl Error for DocumentReadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(match self {
            Self::Expired(error) => error,
            Self::Storage(error) => error,
        })
    }
}

pub trait DocumentStore {
    /// Replay keeps the first storage time and never restores expired bytes. Metadata must
    /// match, as must the bytes if still available.
    fn put(
        &self,
        id: DocumentId,
        document: &Document<'_>,
        at: OccurredAt,
    ) -> Result<(), DocumentStoreError>;
    /// Unknown IDs return `None`; expired Documents return a typed error.
    fn get(&self, id: DocumentId) -> Result<Option<StoredDocument>, DocumentReadError>;
    /// Removes only the bytes of Documents first stored at or before `cutoff`.
    fn purge_through(&self, cutoff: OccurredAt) -> Result<usize, LedgerError>;
}

pub struct ExpireDocuments<'a> {
    documents: &'a dyn DocumentStore,
    clock: &'a dyn Clock,
    retention: Duration,
}

impl<'a> ExpireDocuments<'a> {
    pub fn new(
        documents: &'a dyn DocumentStore,
        clock: &'a dyn Clock,
        retention: Duration,
    ) -> Self {
        Self {
            documents,
            clock,
            retention,
        }
    }

    /// Returns the time used for this cleanup and the number of Documents expired.
    pub fn expire(&self) -> Result<(OccurredAt, usize), LedgerError> {
        let now = self.clock.now();
        let Some(cutoff) = retention_cutoff(now, self.retention) else {
            return Ok((now, 0));
        };
        let purged = self.documents.purge_through(cutoff)?;
        Ok((now, purged))
    }
}

pub(crate) fn retention_cutoff(now: OccurredAt, retention: Duration) -> Option<OccurredAt> {
    Duration::from_millis(now.unix_millis())
        .checked_sub(retention)
        .map(|cutoff| OccurredAt::from_unix_millis(cutoff.as_millis() as u64))
}

/// A scan position and the corresponding Intake ID, which may be corrupt.
pub type PendingIntakeRow = (i64, Result<IntakeId, LedgerError>);

pub trait IntakeWork {
    /// The newest pending scan position, or 0 when none are pending.
    fn last_pending(&self) -> Result<i64, LedgerError>;
    /// Start at 0, then pass back each opaque position, even for a corrupt row.
    fn next_pending(&self, after: i64) -> Result<Option<PendingIntakeRow>, LedgerError>;
    /// The current run and raw email, only while this Intake is pending.
    fn load_pending(&self, id: IntakeId) -> Result<Option<(RunId, Vec<u8>)>, LedgerError>;
    /// Commits the event and all expected handoffs; replay fills gaps without replacing work.
    fn hand_off(&self, received: &DocumentReceived) -> Result<(), LedgerError>;
    /// Completes a pending `run` and releases its raw email.
    fn record_extracted(&self, id: IntakeId, run: RunId) -> Result<(), LedgerError>;
    /// Fails a pending `run` without releasing its raw email.
    fn record_failed(
        &self,
        id: IntakeId,
        run: RunId,
        cause: IntakeFailure,
    ) -> Result<(), LedgerError>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Extraction {
    Extracted(Vec<DocumentId>),
    Failed { run: RunId, cause: IntakeFailure },
}

#[derive(Debug)]
pub enum ExtractError {
    Intake(LedgerError),
    Document(DocumentStoreError),
}

impl From<LedgerError> for ExtractError {
    fn from(error: LedgerError) -> Self {
        Self::Intake(error)
    }
}

impl fmt::Display for ExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Intake(error) => error.fmt(f),
            Self::Document(error) => error.fmt(f),
        }
    }
}

impl Error for ExtractError {}

pub struct ExtractDocuments<'a> {
    intakes: &'a dyn IntakeWork,
    email: &'a dyn ReadEmail,
    documents: &'a dyn DocumentStore,
    clock: &'a dyn Clock,
}

impl<'a> ExtractDocuments<'a> {
    pub fn new(
        intakes: &'a dyn IntakeWork,
        email: &'a dyn ReadEmail,
        documents: &'a dyn DocumentStore,
        clock: &'a dyn Clock,
    ) -> Self {
        Self {
            intakes,
            email,
            documents,
            clock,
        }
    }

    /// Only recorded outcomes are returned for logging. A technical error leaves work pending.
    pub fn extract(&self, id: IntakeId) -> Result<Option<Extraction>, ExtractError> {
        let Some((run, raw)) = self.intakes.load_pending(id)? else {
            return Ok(None);
        };
        let failed = |cause| {
            self.intakes.record_failed(id, run, cause)?;
            Ok(Some(Extraction::Failed { run, cause }))
        };
        let Ok(parts) = self.email.parts(&raw) else {
            return failed(IntakeFailure::UnreadableEmail);
        };
        let mut stored = Vec::new();
        for part in parts {
            let Some(kind) = DocumentType::eligible(
                &part.declared_type,
                part.name.as_deref(),
                part.referenced_by_cid,
                part.bytes.len(),
            ) else {
                continue;
            };
            let document = Document {
                kind,
                name: part.name,
                bytes: part.bytes,
            };
            let doc = DocumentId::derive(id, part.position);
            let at = self.clock.now();
            self.documents
                .put(doc, &document, at)
                .map_err(ExtractError::Document)?;
            self.intakes.hand_off(&DocumentReceived {
                id: EventId::generate(),
                document: doc,
                intake: id,
                at,
            })?;
            stored.push(doc);
        }
        if stored.is_empty() {
            return failed(IntakeFailure::NoDocuments);
        }
        self.intakes.record_extracted(id, run)?;
        Ok(Some(Extraction::Extracted(stored)))
    }
}
