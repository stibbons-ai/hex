//! Domain: business values and rules.

use std::time::Duration;

mod chat;
mod id;
mod operation;

pub use chat::{
    ChatId, Conversation, InvalidChatRef, InvalidMessageText, MAX_TEXT, MessageText, MessageTs,
};
pub use id::{EventId, IdError, OperationId, PREFIXES, RunId};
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
