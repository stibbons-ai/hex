//! Starting operations durably and dispatching every pending one, also after a restart.
//!
//! An operation is accepted only once its pending run is committed, so a crash between
//! acceptance and dispatch loses nothing: the next dispatch finds the run still pending. A
//! success is recorded only after the effect, so a crash between the two repeats the effect
//! (at least once, not exactly once). A failed effect leaves the operation pending under a
//! fresh run, the next attempt. A repeated start never resets an accepted operation.

use std::error::Error;
use std::fmt;

use hex_domain::{
    EventId, OccurredAt, OperationAccepted, OperationId, OperationName, OperationRetried,
    OperationState, OperationSucceeded, RunId,
};

/// An accepted run whose success is not recorded yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRun {
    pub operation: OperationId,
    pub run: RunId,
    pub name: OperationName,
}

/// What registering an operation found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registration {
    /// Newly accepted with this pending run.
    Accepted { run: RunId },
    /// Accepted earlier; nothing was changed.
    Existing { run: RunId, state: OperationState },
}

/// Why the operation state could not be read or changed.
#[derive(Debug)]
pub enum LedgerError {
    /// Another process holds the state.
    InUse,
    /// A stored value is invalid; names the value, never its content.
    Corrupt(&'static str),
    /// The run is not pending, so its success cannot be recorded.
    NotPending,
    /// The store failed while doing `during`. Display names only `during`: the source may
    /// quote stored data, so it stays in the error chain for callers that may show it.
    Storage {
        during: &'static str,
        source: Box<dyn Error + Send + Sync>,
    },
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InUse => f.write_str("the state is in use by another process"),
            Self::Corrupt(what) => write!(f, "stored {what} is invalid"),
            Self::NotPending => f.write_str("the run is not pending"),
            Self::Storage { during, .. } => write!(f, "cannot {during}"),
        }
    }
}

impl Error for LedgerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Storage { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

/// Durable current state of operations, with their immutable events.
pub trait OperationLedger {
    /// Atomically: unless `accepted.operation` is known, stores it as pending under `name`
    /// with `accepted.run` and appends `accepted`. A known operation is left unchanged.
    fn register(
        &self,
        name: &OperationName,
        accepted: &OperationAccepted,
    ) -> Result<Registration, LedgerError>;

    /// Every pending run, oldest acceptance first.
    fn pending(&self) -> Result<Vec<PendingRun>, LedgerError>;

    /// Atomically marks the pending run succeeded and appends `succeeded`.
    fn record_success(&self, succeeded: &OperationSucceeded) -> Result<(), LedgerError>;

    /// Atomically replaces the pending `retried.failed` run with `retried.run` and appends
    /// `retried`; [`LedgerError::NotPending`] if that run is not pending.
    fn retry(&self, retried: &OperationRetried) -> Result<(), LedgerError>;
}

/// Performs a run's effect, within its own time bound.
pub trait Perform {
    fn perform(&self, run: &PendingRun) -> Result<(), PerformFailed>;
}

/// The effect did not succeed; its operation stays pending under a fresh run.
#[derive(Debug)]
pub struct PerformFailed(pub Box<dyn Error + Send + Sync>);

impl fmt::Display for PerformFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "effect failed: {}", self.0)
    }
}

impl Error for PerformFailed {}

/// The current time, for events.
pub trait Clock {
    fn now(&self) -> OccurredAt;
}

/// An operation durably accepted, now or earlier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Started {
    pub operation: OperationId,
    pub registration: Registration,
}

/// Starts operations by name.
pub trait StartOperation {
    /// Returns once the operation is durably accepted; dispatch happens later.
    fn start(&self, name: &OperationName) -> Result<Started, LedgerError>;
}

/// Registers an operation under its derived identity with a fresh run.
pub struct RegisterOperation<'a> {
    ledger: &'a dyn OperationLedger,
    clock: &'a dyn Clock,
}

impl<'a> RegisterOperation<'a> {
    pub fn new(ledger: &'a dyn OperationLedger, clock: &'a dyn Clock) -> Self {
        Self { ledger, clock }
    }
}

impl StartOperation for RegisterOperation<'_> {
    fn start(&self, name: &OperationName) -> Result<Started, LedgerError> {
        let operation = OperationId::derive(name);
        let accepted = OperationAccepted {
            id: EventId::generate(),
            operation,
            run: RunId::generate(),
            at: self.clock.now(),
        };
        Ok(Started {
            operation,
            registration: self.ledger.register(name, &accepted)?,
        })
    }
}

/// What one dispatch pass did.
#[derive(Debug, Default)]
pub struct Dispatched {
    pub succeeded: Vec<RunId>,
    /// Runs whose effect failed. Each operation stays pending under a fresh run, dispatched
    /// by a later pass: after the next start or restart.
    pub failed: Vec<(RunId, PerformFailed)>,
}

/// Performs every pending run once, records each success and gives each failure a fresh run.
pub struct DispatchPending<'a> {
    ledger: &'a dyn OperationLedger,
    perform: &'a dyn Perform,
    clock: &'a dyn Clock,
}

impl<'a> DispatchPending<'a> {
    pub fn new(
        ledger: &'a dyn OperationLedger,
        perform: &'a dyn Perform,
        clock: &'a dyn Clock,
    ) -> Self {
        Self {
            ledger,
            perform,
            clock,
        }
    }

    pub fn dispatch(&self) -> Result<Dispatched, LedgerError> {
        let mut dispatched = Dispatched::default();
        for pending in self.ledger.pending()? {
            match self.perform.perform(&pending) {
                Ok(()) => {
                    self.ledger.record_success(&OperationSucceeded {
                        id: EventId::generate(),
                        operation: pending.operation,
                        run: pending.run,
                        at: self.clock.now(),
                    })?;
                    dispatched.succeeded.push(pending.run);
                }
                Err(e) => {
                    self.ledger.retry(&OperationRetried {
                        id: EventId::generate(),
                        operation: pending.operation,
                        failed: pending.run,
                        run: RunId::generate(),
                        at: self.clock.now(),
                    })?;
                    dispatched.failed.push((pending.run, e));
                }
            }
        }
        Ok(dispatched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_errors_name_their_cause_without_quoting_the_store() {
        let storage = LedgerError::Storage {
            during: "register the operation",
            source: "marker-in-raw-cause".into(),
        };
        assert_eq!(storage.to_string(), "cannot register the operation");
        assert_eq!(storage.source().unwrap().to_string(), "marker-in-raw-cause");
        assert_eq!(
            LedgerError::Corrupt("operation state").to_string(),
            "stored operation state is invalid"
        );
    }
}
