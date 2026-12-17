//! Production-shaped adapters and the replacement adapters the explicit root uses in tests.
//! None of them knows about a container.

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;

use composition_spike_inner::application::{
    DateExtractor, Document, ExtractionFailed, FallbackLog, RecordFailed,
};
use composition_spike_inner::domain::{DocumentDate, FilingMonth};

/// Reads the printed `Date: YYYY-MM-DD` line of a text Document. Stands in for a model
/// client: stateless here, but one instance is meant to serve every Filing worker.
pub struct PrintedDateExtractor;

impl DateExtractor for PrintedDateExtractor {
    fn extract(&self, document: &Document) -> Result<Option<DocumentDate>, ExtractionFailed> {
        let text = str::from_utf8(&document.bytes).map_err(|_| ExtractionFailed)?;
        text.lines()
            .find_map(|line| line.strip_prefix("Date: "))
            .map(|date| date.trim().parse().map_err(|_| ExtractionFailed))
            .transpose()
    }
}

/// Appends each fallback to a local file, opened on first use and kept open: mutable state
/// one Filing worker owns.
pub struct FileFallbackLog {
    path: PathBuf,
    file: Option<File>,
}

impl FileFallbackLog {
    pub fn new(path: PathBuf) -> Self {
        Self { path, file: None }
    }
}

impl FallbackLog for FileFallbackLog {
    fn record(&mut self, document: &Document, month: FilingMonth) -> Result<(), RecordFailed> {
        let file = match &mut self.file {
            Some(file) => file,
            None => self.file.insert(
                File::options()
                    .create(true)
                    .append(true)
                    .open(&self.path)
                    .map_err(|_| RecordFailed)?,
            ),
        };
        // One write per entry, so workers appending to the same file never interleave lines.
        file.write_all(format!("{}\n", fallback_entry(document, month)).as_bytes())
            .map_err(|_| RecordFailed)
    }
}

pub fn fallback_entry(document: &Document, month: FilingMonth) -> String {
    format!("{} {month}", document.name)
}

/// Canned extraction outcomes borrowed from the caller; a Document not listed fails.
pub struct FixtureDates<'a>(pub &'a [(&'a str, Option<DocumentDate>)]);

impl DateExtractor for FixtureDates<'_> {
    fn extract(&self, document: &Document) -> Result<Option<DocumentDate>, ExtractionFailed> {
        self.0
            .iter()
            .find(|(name, _)| *name == document.name)
            .map(|(_, date)| *date)
            .ok_or(ExtractionFailed)
    }
}

/// Records fallbacks into the caller's vector, exclusively borrowed.
pub struct RecordingLog<'a>(pub &'a mut Vec<String>);

impl FallbackLog for RecordingLog<'_> {
    fn record(&mut self, document: &Document, month: FilingMonth) -> Result<(), RecordFailed> {
        self.0.push(fallback_entry(document, month));
        Ok(())
    }
}
