//! Adapters and the two composition roots of the spike. Both roots build the same
//! `ResolveFilingMonth` use case; only the wiring differs.

pub mod adapters;
pub mod explicit;
pub mod shaku_root;
pub mod startup;

use composition_spike_inner::application::{Document, Filed, FilingError};
use composition_spike_inner::domain::FilingBasis;

/// The user-visible line for one Document.
pub fn report(document: &Document, outcome: &Result<Filed, FilingError>) -> String {
    let name = &document.name;
    match outcome {
        Ok(Filed {
            month,
            basis: FilingBasis::DocumentDate,
        }) => {
            format!("{name} -> {month} (document date)")
        }
        Ok(Filed {
            month,
            basis: FilingBasis::ReceivedDate,
        }) => {
            format!("{name} -> {month} (received date)")
        }
        Err(FilingError::ExtractionFailed) => format!("{name} failed: date extraction failed"),
        Err(FilingError::FallbackNotRecorded) => format!("{name} failed: fallback not recorded"),
    }
}
