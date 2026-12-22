//! Domain: business values and rules.

use std::time::Duration;

mod id;
mod mail;
mod operation;

pub use id::{EventId, IdError, IntakeId, OperationId, PREFIXES, RunId};
pub use mail::{
    AcceptanceFailed, Category, IntakeAccepted, MailDelivery, MailSource, Placement, Refusal, Uid,
    UidValidity, UnknownCategory,
};
pub use operation::{
    FailureCause, InvalidOperationName, MAX_NAME, OccurredAt, OperationAccepted, OperationFailed,
    OperationName, OperationRetried, OperationState, OperationSucceeded,
};

/// What a running hex service reports about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceStatus {
    /// Time since the service started serving.
    pub uptime: Duration,
}
