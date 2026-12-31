//! Starting operations durably and dispatching every pending one, also after a restart.
//!
//! An operation is accepted only once its pending run is committed, so a crash between
//! acceptance and dispatch loses nothing: the next dispatch finds the run still pending. A
//! success is recorded only after the effect, so a crash between the two repeats the effect
//! (at least once, not exactly once). A transiently failed effect leaves the operation pending
//! under a fresh run, the next attempt; a terminally failed one leaves it failed under its run
//! until a manual retry gives it a fresh pending run. A ledger failure stops the pass: the run
//! whose outcome it could not record stays pending under the same run, and later runs wait for
//! the next pass. A repeated start never resets an accepted operation.

use std::error::Error;
use std::fmt;

use hex_domain::{
    EventId, FailureCause, OccurredAt, OperationAccepted, OperationFailed, OperationId,
    OperationName, OperationRetried, OperationState, OperationSucceeded, RunId,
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
    /// An obsolete Intake store cannot be read by this build.
    ObsoleteIntakeSchema { found: i64, expected: i64 },
    /// The run is not pending, so it can no longer be marked succeeded, failed or retried.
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
            Self::ObsoleteIntakeSchema { found, expected } => write!(
                f,
                "{}; stop hex and remove intake.sqlite and documents.sqlite together",
                Self::UnsupportedSchema {
                    found: *found,
                    expected: *expected
                }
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

    /// Atomically marks the pending run failed with its cause and appends `failed`;
    /// [`LedgerError::NotPending`] if that run is not pending.
    fn record_failure(&self, failed: &OperationFailed) -> Result<(), LedgerError>;

    /// Up to `limit` runs whose operation is failed under them, in run order, after `after`.
    fn failed(&self, after: Option<RunId>, limit: usize) -> Result<Vec<RunView>, LedgerError>;

    /// What is known about `run`; `None` if no operation ever had it.
    fn run(&self, run: RunId) -> Result<Option<RunView>, LedgerError>;

    /// Atomically: if `failed` was already replaced, returns its replacement unchanged; else,
    /// if it is its operation's failed run, replaces it with the pending `next.run` and appends
    /// the `retried` event. Any other run is refused unchanged.
    fn retry_failed(&self, failed: RunId, next: &NewAttempt) -> Result<Retry, LedgerError>;
}

/// A manually requested attempt, before its operation is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewAttempt {
    pub id: EventId,
    pub run: RunId,
    pub at: OccurredAt,
}

/// One run with its operation, for inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunView {
    pub run: RunId,
    pub operation: OperationId,
    pub name: OperationName,
    pub state: RunState,
}

/// A run's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    /// Its operation's current attempt, outstanding.
    Pending,
    /// Its operation's current attempt, succeeded.
    Succeeded,
    /// Its operation's current attempt, failed terminally: it can be retried.
    Failed(FailureCause),
    /// Replaced by `next`; `cause` is set if it had failed terminally.
    Retried {
        next: RunId,
        cause: Option<FailureCause>,
    },
}

/// What a manual retry of a run found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retry {
    /// The failed run was replaced by this new pending run.
    Accepted { operation: OperationId, run: RunId },
    /// The run was replaced earlier, by this run; nothing was changed.
    AlreadyRetried { operation: OperationId, run: RunId },
    /// The run is its operation's current attempt, outstanding.
    Pending,
    /// The run is its operation's current attempt and succeeded.
    Succeeded,
    /// No operation ever had the run.
    Unknown,
}

/// Performs a run's effect, within its own time bound.
pub trait Perform {
    fn perform(&self, run: &PendingRun) -> Result<(), PerformFailed>;
}

/// The effect did not succeed. Carries no dependency text: the performer classifies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerformFailed {
    /// Might succeed when tried again: the operation stays pending under a fresh run.
    Transient,
    /// Fails again until someone acts on the cause: the run stays failed until retried.
    Terminal(FailureCause),
}

impl fmt::Display for PerformFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transient => f.write_str("effect failed transiently"),
            Self::Terminal(cause) => write!(f, "effect failed: {cause}"),
        }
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

/// Why a start or a manual retry failed.
#[derive(Debug)]
pub enum StartFailed {
    /// The operation could not be registered or retried.
    Ledger(LedgerError),
    /// The operation's run is durably accepted, but nothing dispatches it until a restart.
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

/// Failed runs per listing page.
pub const FAILED_PAGE: usize = 16;

/// One page of failed runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedPage {
    /// At most [`FAILED_PAGE`], in run order.
    pub runs: Vec<RunView>,
    /// More failed runs follow the last one.
    pub more: bool,
}

/// Inspects runs and retries failed ones by Run ID.
pub trait RecoverRuns {
    /// The failed runs after `after`, one page.
    fn failed(&self, after: Option<RunId>) -> Result<FailedPage, LedgerError>;

    fn inspect(&self, run: RunId) -> Result<Option<RunView>, LedgerError>;

    /// Returns once a retry of the failed run is durably accepted; dispatch happens later.
    /// If the run was already replaced, returns its existing replacement unchanged, so repeating
    /// it returns the same new run. Refuses unknown, pending and succeeded runs unchanged.
    fn retry(&self, failed: RunId) -> Result<Retry, StartFailed>;
}

/// Recovery on the ledger.
pub struct Recovery<'a> {
    ledger: &'a dyn OperationLedger,
    clock: &'a dyn Clock,
}

impl<'a> Recovery<'a> {
    pub fn new(ledger: &'a dyn OperationLedger, clock: &'a dyn Clock) -> Self {
        Self { ledger, clock }
    }
}

impl RecoverRuns for Recovery<'_> {
    fn failed(&self, after: Option<RunId>) -> Result<FailedPage, LedgerError> {
        let mut runs = self.ledger.failed(after, FAILED_PAGE + 1)?;
        let more = runs.len() > FAILED_PAGE;
        runs.truncate(FAILED_PAGE);
        Ok(FailedPage { runs, more })
    }

    fn inspect(&self, run: RunId) -> Result<Option<RunView>, LedgerError> {
        self.ledger.run(run)
    }

    fn retry(&self, failed: RunId) -> Result<Retry, StartFailed> {
        let next = NewAttempt {
            id: EventId::generate(),
            run: RunId::generate(),
            at: self.clock.now(),
        };
        Ok(self.ledger.retry_failed(failed, &next)?)
    }
}

/// What one dispatch pass did.
#[derive(Debug, Default)]
pub struct Dispatched {
    pub succeeded: Vec<RunId>,
    /// Runs whose effect failed. After a transient failure the operation stays pending under a
    /// fresh run, dispatched by a later pass: after the next wake-up or restart. After a
    /// terminal one it stays failed.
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

/// Performs every pending run once, records each success and terminal failure, and gives each
/// transient failure a fresh run.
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
                Err(PerformFailed::Transient) => self.ledger.retry(&OperationRetried {
                    id: EventId::generate(),
                    operation: pending.operation,
                    failed: pending.run,
                    run: RunId::generate(),
                    at: self.clock.now(),
                }),
                Err(PerformFailed::Terminal(cause)) => {
                    self.ledger.record_failure(&OperationFailed {
                        id: EventId::generate(),
                        operation: pending.operation,
                        run: pending.run,
                        cause,
                        at: self.clock.now(),
                    })
                }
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
