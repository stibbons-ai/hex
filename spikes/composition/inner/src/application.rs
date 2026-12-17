//! The Filing month use case and its ports.

use crate::domain::{DocumentDate, FilingBasis, FilingMonth, ReceivedAt, UtcOffset, filing_month};

/// One Document as the use case sees it.
#[derive(Debug)]
pub struct Document {
    pub name: String,
    pub bytes: Vec<u8>,
    pub received_at: ReceivedAt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtractionFailed;

pub trait DateExtractor {
    /// `Ok(None)`: the Document carries no printed date. A failed extraction is `Err`, never `None`.
    fn extract(&self, document: &Document) -> Result<Option<DocumentDate>, ExtractionFailed>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordFailed;

/// Records a received-date fallback locally, without alerting anyone.
pub trait FallbackLog {
    fn record(&mut self, document: &Document, month: FilingMonth) -> Result<(), RecordFailed>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Filed {
    pub month: FilingMonth,
    pub basis: FilingBasis,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilingError {
    ExtractionFailed,
    FallbackNotRecorded,
}

/// Borrows its date extractor and owns its fallback log exclusively. The ownership of the
/// extractor and the log's own borrows (`'a`) are the composition root's choice.
pub struct ResolveFilingMonth<'a> {
    dates: &'a dyn DateExtractor,
    fallbacks: Box<dyn FallbackLog + 'a>,
    offset: UtcOffset,
}

impl<'a> ResolveFilingMonth<'a> {
    pub fn new(
        dates: &'a dyn DateExtractor,
        fallbacks: Box<dyn FallbackLog + 'a>,
        offset: UtcOffset,
    ) -> Self {
        Self {
            dates,
            fallbacks,
            offset,
        }
    }

    pub fn resolve(&mut self, document: &Document) -> Result<Filed, FilingError> {
        let date = self
            .dates
            .extract(document)
            .map_err(|_| FilingError::ExtractionFailed)?;
        let (month, basis) = filing_month(date, document.received_at, self.offset);
        if basis == FilingBasis::ReceivedDate {
            self.fallbacks
                .record(document, month)
                .map_err(|_| FilingError::FallbackNotRecorded)?;
        }
        Ok(Filed { month, basis })
    }
}
