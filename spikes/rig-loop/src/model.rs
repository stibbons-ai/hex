//! Model-facing ports and their typed, redacted failures.

use std::fmt;

/// A model call that failed. Carries only categories and status codes, never
/// provider bodies, prompts or Document content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelError {
    Retryable(Cause),
    Permanent(Cause),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// No reply arrived: connection refused or reset.
    Transport,
    /// The configured deadline passed.
    Timeout,
    RateLimited,
    Unavailable {
        status: u16,
    },
    Rejected {
        status: u16,
    },
    Authentication,
    /// The reply could not be decoded as the provider's format.
    InvalidResponse,
    /// The reply decoded but its content breaks the contract (schema, empty
    /// answer, a turn the provider failed or refused).
    InvalidOutput,
    /// The output-token limit cut the reply.
    Truncated,
    /// The request could not be built from persisted state.
    InvalidState,
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Retryable(cause) => write!(f, "retryable model failure: {cause:?}"),
            Self::Permanent(cause) => write!(f, "permanent model failure: {cause:?}"),
        }
    }
}

/// A validated calendar date printed on a Document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentDate {
    year: u16,
    month: u8,
    day: u8,
}

impl DocumentDate {
    /// Parses strict `YYYY-MM-DD` with a real calendar day.
    pub fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
            return None;
        }
        let digits = |range: std::ops::Range<usize>| -> Option<u16> {
            text.get(range.clone())
                .filter(|part| part.bytes().all(|b| b.is_ascii_digit()))?
                .parse()
                .ok()
        };
        let (year, month, day) = (digits(0..4)?, digits(5..7)?, digits(8..10)?);
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return None,
        };
        (year >= 1 && (1..=days).contains(&day)).then_some(Self {
            year,
            month: month as u8,
            day: day as u8,
        })
    }
}

impl fmt::Display for DocumentDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Pdf,
    Png,
    Jpeg,
}

/// The unchanged bytes of one Document.
pub struct DocumentInput<'a> {
    pub kind: MediaKind,
    pub bytes: &'a [u8],
}

/// Only `Absent` permits the received-date fallback; any failure is an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateOutcome {
    Found(DocumentDate),
    Absent,
}

pub trait DateExtractor {
    fn extract(&self, document: &DocumentInput<'_>) -> Result<DateOutcome, ModelError>;
}

#[cfg(test)]
mod tests {
    use super::DocumentDate;

    #[test]
    fn document_date_accepts_only_real_calendar_days() {
        for valid in ["2024-02-29", "2026-11-03", "2026-12-31"] {
            assert_eq!(
                DocumentDate::parse(valid).map(|d| d.to_string()).as_deref(),
                Some(valid)
            );
        }
        for invalid in [
            "2026-02-29",
            "2026-13-01",
            "2026-04-31",
            "2026-1-01",
            "+026-01-01",
            "26-01-2026",
            "",
        ] {
            assert_eq!(DocumentDate::parse(invalid), None, "{invalid}");
        }
    }
}
