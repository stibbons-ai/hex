//! Explicit composition: plain constructors; the root picks borrow, `Box` or `Arc` per dependency.

use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use composition_spike_inner::application::{DateExtractor, Document, ResolveFilingMonth};
use composition_spike_inner::domain::DocumentDate;

use crate::adapters::{FileFallbackLog, FixtureDates, PrintedDateExtractor, RecordingLog};
use crate::report;
use crate::startup::{StartupError, load_utc_offset};

/// Starts one Filing worker per Document and hands the running workers to the caller, which
/// joins them. The workers outlive this call, so each owns a share of the one extractor: `Arc`
/// for those owners, `Send + Sync` for the threads. Each worker owns its fallback log
/// exclusively. A root that keeps every worker inside its own scope (`thread::scope`) lends
/// the extractor by reference instead: concurrency alone is no reason for `Arc`.
pub async fn production(
    settings: &Path,
    fallback_log: &Path,
    documents: Vec<Document>,
) -> Result<Vec<JoinHandle<String>>, StartupError> {
    let offset = load_utc_offset(settings).await?;
    let dates: Arc<dyn DateExtractor + Send + Sync> = Arc::new(PrintedDateExtractor);
    Ok(documents
        .into_iter()
        .map(|document| {
            let dates = Arc::clone(&dates);
            let fallback_log = fallback_log.to_owned();
            thread::spawn(move || {
                let log = Box::new(FileFallbackLog::new(fallback_log));
                let mut filing = ResolveFilingMonth::new(&*dates, log, offset);
                report(&document, &filing.resolve(&document))
            })
        })
        .collect())
}

/// Same use case on this thread with replacements that borrow the caller's stack.
pub async fn with_replacements(
    settings: &Path,
    dates: &[(&str, Option<DocumentDate>)],
    recorded: &mut Vec<String>,
    documents: &[Document],
) -> Result<Vec<String>, StartupError> {
    let offset = load_utc_offset(settings).await?;
    let dates = FixtureDates(dates);
    let mut filing = ResolveFilingMonth::new(&dates, Box::new(RecordingLog(recorded)), offset);
    Ok(documents
        .iter()
        .map(|document| report(document, &filing.resolve(document)))
        .collect())
}
