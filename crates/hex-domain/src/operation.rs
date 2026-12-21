//! Operations: durably accepted work that stays pending until a run's success is recorded.

use std::fmt;

use crate::id::{EventId, OperationId, RunId};

/// Longest operation name, in bytes.
pub const MAX_NAME: usize = 32;

/// The canonical input naming an operation: 1 to [`MAX_NAME`] of `a-z`, `0-9` and `-`. Only
/// one spelling is valid, so equal operations always have equal names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OperationName(String);

/// Why text is not an operation name. Never carries the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidOperationName;

impl fmt::Display for InvalidOperationName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "an operation name is 1 to {MAX_NAME} of `a-z`, `0-9` and `-`"
        )
    }
}

impl std::error::Error for InvalidOperationName {}

impl OperationName {
    pub fn parse(text: &str) -> Result<Self, InvalidOperationName> {
        let valid = (1..=MAX_NAME).contains(&text.len())
            && text
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if valid {
            Ok(Self(text.to_owned()))
        } else {
            Err(InvalidOperationName)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for OperationName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// When an event occurred, in milliseconds since the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct OccurredAt(u64);

impl OccurredAt {
    pub fn from_unix_millis(millis: u64) -> Self {
        Self(millis)
    }

    pub fn unix_millis(self) -> u64 {
        self.0
    }
}

/// An operation's current state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationState {
    /// Accepted; its effect is outstanding.
    Pending,
    /// Its run's success is recorded; it is never dispatched again.
    Succeeded,
}

/// The operation was durably accepted with its first run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationAccepted {
    pub id: EventId,
    pub operation: OperationId,
    pub run: RunId,
    pub at: OccurredAt,
}

/// The `failed` run's effect failed; the operation stays pending under the fresh `run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationRetried {
    pub id: EventId,
    pub operation: OperationId,
    pub failed: RunId,
    pub run: RunId,
    pub at: OccurredAt,
}

/// The run's effect succeeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationSucceeded {
    pub id: EventId,
    pub operation: OperationId,
    pub run: RunId,
    pub at: OccurredAt,
}
