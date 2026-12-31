//! Domain: business values and rules.

use std::time::Duration;

mod chat;
mod document;
mod forwarding;
mod id;
mod mail;
mod operation;

pub use chat::{
    ChatAdapter, ChatId, Conversation, InvalidChatRef, InvalidMessageText, MAX_TEXT, MessageText,
    MessageTs,
};
pub use document::{DocumentType, IntakeFailure, IntakeState, PartPosition};
pub use forwarding::{ForwardingFailure, ForwardingTarget, MailAddress};
pub use id::{
    ConversationId, DocumentId, EventId, IdError, IntakeId, MessageId, OperationId, PREFIXES, RunId,
};
pub use mail::{
    AcceptanceFailed, Category, DocumentConsumer, DocumentReceived, IntakeAccepted, MailDelivery,
    MailSource, Placement, Refusal, Uid, UidValidity, UnknownCategory,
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
