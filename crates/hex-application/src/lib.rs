//! Application: use cases and the ports they need. Depends on Domain only.

use std::time::Instant;

mod assistant;
mod extraction;
mod mail;
mod operations;

pub use assistant::{
    AnswerChat, ChannelError, ChatChannel, ChatEvent, ChatFailure, ChatMessage, ChatProgress,
    ChatRequest, ChatRuntime, ChatState, ClaimedMessage, Continuation, ConversationStore,
    DuplicateTool, FAILURE_REPLY, LanguageModel, ModelError, ModelTurn, PendingCall,
    ProviderCallId, RecordedCall, RecordedTurn, Tool, ToolCall, ToolCalls, ToolDescription,
    ToolOutcome, ToolUnavailable, Turn, UNRECORDED_OUTCOME, failure_reply, tool_descriptions,
};
pub use extraction::{
    CandidatePart, Document, DocumentExpired, DocumentReadError, DocumentStore, DocumentStoreError,
    ExpireDocuments, ExtractDocuments, ExtractError, Extraction, IntakeWork, PendingIntakeRow,
    ReadEmail, StoredDocument, UnreadableEmail,
};
pub use hex_domain::ServiceStatus;
pub use mail::{
    AcceptFailed, AcceptMail, ConnectionCause, InboxSession, IntakeStore, Listed, MailError,
    Recorded,
};
pub use operations::{
    Clock, DispatchAborted, DispatchPending, Dispatched, FAILED_PAGE, FailedPage, LedgerError,
    NewAttempt, OperationLedger, PendingRun, Perform, PerformFailed, RecoverRuns, Recovery,
    RegisterOperation, Registration, Retry, RunState, RunView, StartFailed, StartOperation,
    Started, StorageCause, Unrecorded,
};

/// Answers status queries about the running service.
pub trait StatusQuery {
    fn status(&self) -> ServiceStatus;
}

/// Reports how long the service has been serving.
pub struct ReportStatus {
    started: Instant,
}

impl ReportStatus {
    /// Starts the uptime clock now.
    pub fn start() -> Self {
        Self {
            started: Instant::now(),
        }
    }
}

impl StatusQuery for ReportStatus {
    fn status(&self) -> ServiceStatus {
        ServiceStatus {
            uptime: self.started.elapsed(),
        }
    }
}
