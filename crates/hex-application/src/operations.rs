//! Starting operations durably and dispatching every pending one, also after a restart.
//!
//! An operation is accepted only once its pending run is committed, so a crash between
//! acceptance and dispatch loses nothing: the next dispatch finds the run still pending. A
//! success is recorded only after the effect, so a crash between the two repeats the effect
//! (at least once, not exactly once). A failed effect leaves the operation pending under a
//! fresh run, the next attempt. A ledger failure stops the pass: the run whose outcome it could
//! not record stays pending under the same run, and later runs wait for the next pass. A
//! repeated start never resets an accepted operation.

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
    /// The state was written by another schema version, which this build cannot read.
    UnsupportedSchema { found: i64, expected: i64 },
    /// The run is not pending, so it can no longer be marked succeeded or retried.
    NotPending,
    /// The store failed while doing `during`, for a cause the adapter classified. Neither
    /// field holds store text, which may quote stored data.
    Storage {
        during: &'static str,
        cause: StorageCause,
    },
}

/// Why the store failed, as classified by its adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageCause {
    /// The disk, or the store's size limit, is full.
    Full,
    /// The store cannot be written.
    ReadOnly,
    /// Access was denied.
    PermissionDenied,
    /// The store cannot be opened.
    CannotOpen,
    /// Reading or writing failed.
    Io,
    /// A rule of the stored schema refused the change.
    Constraint,
    /// The store's file is damaged or is not a store.
    Damaged,
    /// Any other failure.
    Other,
}

impl fmt::Display for StorageCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Full => "disk full",
            Self::ReadOnly => "read-only",
            Self::PermissionDenied => "permission denied",
            Self::CannotOpen => "cannot open",
            Self::Io => "I/O error",
            Self::Constraint => "refused by a schema rule",
            Self::Damaged => "damaged",
            Self::Other => "other failure",
        })
    }
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InUse => f.write_str("the state is in use by another process"),
            Self::Corrupt(what) => write!(f, "stored {what} is invalid"),
            Self::UnsupportedSchema { found, expected } => write!(
                f,
                "stored schema version {found} is not supported (this build reads {expected})"
            ),
            Self::NotPending => f.write_str("the run is not pending"),
            Self::Storage { during, cause } => write!(f, "cannot {during}: {cause}"),
        }
    }
}

impl Error for LedgerError {}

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

/// Why a start failed.
#[derive(Debug)]
pub enum StartFailed {
    /// The operation could not be registered.
    Ledger(LedgerError),
    /// The operation is durably accepted, but nothing dispatches it until a restart.
    NotDispatching { operation: OperationId },
}

impl From<LedgerError> for StartFailed {
    fn from(e: LedgerError) -> Self {
        Self::Ledger(e)
    }
}

impl fmt::Display for StartFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ledger(e) => e.fmt(f),
            Self::NotDispatching { operation } => write!(
                f,
                "{operation} is accepted, but the dispatcher stopped; it runs after a restart"
            ),
        }
    }
}

impl Error for StartFailed {}

/// Starts operations by name.
pub trait StartOperation {
    /// Returns once the operation is durably accepted; dispatch happens later.
    fn start(&self, name: &OperationName) -> Result<Started, StartFailed>;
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
    fn start(&self, name: &OperationName) -> Result<Started, StartFailed> {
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

/// A pass stopped by a ledger failure; the runs after the one it stopped at wait for a later
/// pass.
#[derive(Debug)]
pub struct DispatchAborted {
    /// What the pass recorded before it stopped.
    pub done: Dispatched,
    /// The run whose outcome could not be recorded; `None` if the pending runs could not be
    /// listed.
    pub unrecorded: Option<Unrecorded>,
    pub cause: LedgerError,
}

/// A performed run whose outcome was not recorded. It stays pending under the same run, so a
/// later pass performs its effect again.
#[derive(Debug)]
pub struct Unrecorded {
    pub run: RunId,
    pub effect: Result<(), PerformFailed>,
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

    /// Stops at the first ledger failure, returning what the pass did until then.
    pub fn dispatch(&self) -> Result<Dispatched, DispatchAborted> {
        let mut done = Dispatched::default();
        let pending = match self.ledger.pending() {
            Ok(pending) => pending,
            Err(cause) => {
                return Err(DispatchAborted {
                    done,
                    unrecorded: None,
                    cause,
                });
            }
        };
        for pending in pending {
            let effect = self.perform.perform(&pending);
            let recorded = match effect {
                Ok(()) => self.ledger.record_success(&OperationSucceeded {
                    id: EventId::generate(),
                    operation: pending.operation,
                    run: pending.run,
                    at: self.clock.now(),
                }),
                Err(_) => self.ledger.retry(&OperationRetried {
                    id: EventId::generate(),
                    operation: pending.operation,
                    failed: pending.run,
                    run: RunId::generate(),
                    at: self.clock.now(),
                }),
            };
            match (recorded, effect) {
                (Ok(()), Ok(())) => done.succeeded.push(pending.run),
                (Ok(()), Err(e)) => done.failed.push((pending.run, e)),
                (Err(cause), effect) => {
                    return Err(DispatchAborted {
                        done,
                        unrecorded: Some(Unrecorded {
                            run: pending.run,
                            effect,
                        }),
                        cause,
                    });
                }
            }
        }
        Ok(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_errors_name_their_cause_without_quoting_the_store() {
        let storage = LedgerError::Storage {
            during: "register the operation",
            cause: StorageCause::Full,
        };
        assert_eq!(
            storage.to_string(),
            "cannot register the operation: disk full"
        );
        assert!(storage.source().is_none());
        assert_eq!(
            LedgerError::UnsupportedSchema {
                found: 2,
                expected: 1
            }
            .to_string(),
            "stored schema version 2 is not supported (this build reads 1)"
        );
        assert_eq!(
            LedgerError::Corrupt("operation state").to_string(),
            "stored operation state is invalid"
        );
    }
}
