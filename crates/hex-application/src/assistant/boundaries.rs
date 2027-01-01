use std::fmt;

use hex_domain::{Conversation, MessageId, MessageText, ToolCallId};

use super::ModelError;
use crate::LedgerError;

/// Adapter-owned replay data. The loop never inspects it.
#[derive(Clone, PartialEq, Eq)]
pub struct Continuation {
    pub format: String,
    pub data: String,
}

/// An opaque, nonempty provider ID without control characters.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderCallId(String);

impl ProviderCallId {
    pub fn parse(text: &str) -> Option<Self> {
        (!text.is_empty() && !text.chars().any(char::is_control)).then(|| Self(text.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An ordered request in a model turn. Arguments are a JSON object in text form.
#[derive(Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub provider_id: ProviderCallId,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, PartialEq, Eq)]
pub enum ToolOutcome {
    Succeeded(String),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedCall {
    pub call: ToolCall,
    pub outcome: Option<ToolOutcome>,
}

impl fmt::Debug for Continuation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Continuation(..)")
    }
}

impl fmt::Debug for ToolCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ToolCall(..)")
    }
}

impl fmt::Debug for ToolOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Succeeded(_) => "Succeeded(..)",
            Self::Failed(_) => "Failed(..)",
        })
    }
}

/// One or more calls, in the order the model requested them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCalls<C>(Vec<C>);

impl<C> ToolCalls<C> {
    pub fn new(calls: Vec<C>) -> Option<Self> {
        (!calls.is_empty()).then_some(Self(calls))
    }

    pub fn as_slice(&self) -> &[C] {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Turn<C> {
    Answer {
        text: MessageText,
        continuation: Option<Continuation>,
    },
    Tools {
        text: Option<MessageText>,
        calls: ToolCalls<C>,
        continuation: Option<Continuation>,
    },
}

pub type ModelTurn = Turn<ToolCall>;
pub type RecordedTurn = Turn<RecordedCall>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatMessage {
    Question(MessageText),
    Turn(RecordedTurn),
}

pub struct ToolDescription {
    pub name: &'static str,
    pub description: &'static str,
    pub schema: &'static str,
}

/// Technical failure, never visible to the model. A failed operation may have taken effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolUnavailable;

pub trait Tool {
    /// Return the same metadata on every call: startup checks it, then each worker reads it again.
    fn description(&self) -> &ToolDescription;
    /// A tool must enforce its own deadline and deduplicate its effects by `id`.
    fn run(&self, id: ToolCallId, arguments: &str) -> Result<ToolOutcome, ToolUnavailable>;
}

/// Produces the next model turn. Every call in a complete history has an outcome.
/// Adapters must reject a missing outcome as [`ModelError::InvalidHistory`] without sending a request.
pub trait LanguageModel {
    fn turn(
        &self,
        history: &[ChatMessage],
        tools: &[&ToolDescription],
    ) -> Result<ModelTurn, ModelError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedMessage {
    pub id: MessageId,
    pub conversation: Conversation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatProgress {
    pub attempts: u32,
    pub state: ChatState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatState {
    AwaitingModel {
        turns: u32,
    },
    AwaitingTool(PendingCall),
    /// No text means to post the fixed apology, which is not a model turn.
    Replying(Option<MessageText>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCall {
    pub turn: u32,
    pub position: u32,
    pub call: ToolCall,
}

/// `AnswerChat` retries writes after uncertain commits. Replaying a recorded turn, outcome,
/// or close succeeds without resetting later progress. Conflicting replays and writes with
/// no matching target (open message, next turn, or pending call) return `LedgerError::Corrupt`.
/// An invalid new turn may instead return `LedgerError::Storage`. Neither changes state.
pub trait ConversationStore {
    fn load(&self, id: MessageId) -> Result<ChatProgress, LedgerError>;
    fn history(&self, through: MessageId) -> Result<Vec<ChatMessage>, LedgerError>;
    /// Reserves attempt `previous + 1`. Repeating it does not charge twice while the message
    /// is still at the same step; recorded progress resets the count.
    fn count_attempt(&self, id: MessageId, previous: u32) -> Result<(), LedgerError>;
    fn record_turn(
        &self,
        id: MessageId,
        position: u32,
        turn: &ModelTurn,
    ) -> Result<(), LedgerError>;
    fn record_outcome(
        &self,
        id: MessageId,
        turn: u32,
        call: u32,
        outcome: &ToolOutcome,
    ) -> Result<(), LedgerError>;
    /// Resolves outstanding calls and selects the apology atomically. Returns its used attempts,
    /// preserving them on replay. Requires an open message, even on replay.
    fn record_failure(&self, id: MessageId) -> Result<u32, LedgerError>;
    fn close(&self, id: MessageId) -> Result<(), LedgerError>;
}
