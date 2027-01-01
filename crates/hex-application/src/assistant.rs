//! Drive one claimed message through durable model, tool and reply steps.
//!
//! Admission (who may reach the assistant, from where) is decided by the channel adapter
//! before a [`ChatRequest`] exists, so nothing here ever sees a message it may not answer.

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::time::Duration;

use hex_domain::{Conversation, MessageId, MessageText, MessageTs, ToolCallId};

use crate::LedgerError;

mod boundaries;
pub use boundaries::{
    ChatMessage, ChatProgress, ChatState, ClaimedMessage, Continuation, ConversationStore,
    LanguageModel, ModelTurn, PendingCall, ProviderCallId, RecordedCall, RecordedTurn, Tool,
    ToolCall, ToolCalls, ToolDescription, ToolOutcome, ToolUnavailable, Turn,
};

/// Replied when an answer could not be produced or stored. Never gives failure details.
pub const FAILURE_REPLY: &str =
    "Sorry, I could not answer that just now. Please try again in a moment.";

/// An admitted message to answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatRequest {
    /// Where the message was posted; the reply goes to the same Conversation.
    pub conversation: Conversation,
    pub ts: MessageTs,
    pub text: MessageText,
}

impl ChatRequest {
    pub fn id(&self) -> MessageId {
        MessageId::derive(&self.conversation, &self.ts)
    }
}

/// Fills outcomes that could not be recorded before the loop failed.
pub const UNRECORDED_OUTCOME: &str =
    "No result was recorded; the call may or may not have taken effect.";

// Raising either limit requires a Conversation schema upgrade; raising ATTEMPTS also
// requires updating the reservation predicate in the store's count_attempt.
const ATTEMPTS: u32 = 4;
const TURNS: u32 = 8;
const STORE_RECOVERY: Duration = Duration::from_secs(30);

fn backoff(attempts: u32) -> Duration {
    Duration::from_secs(3u64.pow(attempts - 1))
}

/// Why the language model gave no answer. Never carries prompt, answer or provider text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelError {
    /// No complete answer within the call's deadline.
    Timeout,
    /// The provider could not be reached or the connection failed.
    Transport,
    /// The provider asked to slow down (HTTP 429).
    RateLimited,
    /// The provider failed or is overloaded (HTTP 5xx and similar).
    Unavailable { status: u16 },
    /// The configured credential was refused (HTTP 401 or 403).
    Authentication,
    /// The provider refused the request as invalid (other HTTP 4xx).
    Rejected { status: u16 },
    /// Recorded Conversation history cannot be encoded for the provider. The label is fixed.
    InvalidHistory(&'static str),
    /// A tool description cannot be encoded for the provider.
    InvalidTool,
    /// The response is not a well-formed answer.
    InvalidResponse,
    /// The answer was cut off at the configured output limit.
    Truncated,
    /// The model declined to answer.
    Refused,
}

impl ModelError {
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::Timeout | Self::Transport | Self::RateLimited | Self::Unavailable { .. }
        )
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("model call timed out"),
            Self::Transport => f.write_str("model provider unreachable"),
            Self::RateLimited => f.write_str("model provider rate limited the call"),
            Self::Unavailable { status } => write!(f, "model provider unavailable (HTTP {status})"),
            Self::Authentication => f.write_str("model provider refused the credential"),
            Self::Rejected { status } => {
                write!(f, "model provider rejected the call (HTTP {status})")
            }
            Self::InvalidHistory(label) => {
                write!(
                    f,
                    "recorded conversation cannot be sent to the model: {label}"
                )
            }
            Self::InvalidTool => f.write_str("tool description cannot be sent to the model"),
            Self::InvalidResponse => f.write_str("model response is not a valid answer"),
            Self::Truncated => f.write_str("model answer was cut off at the output limit"),
            Self::Refused => f.write_str("model declined to answer"),
        }
    }
}

impl Error for ModelError {}

/// Why a channel operation failed. Never carries message text or channel response bodies.
/// A failure after the request was sent may still have taken effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelError {
    /// No response within the call's deadline.
    Timeout,
    /// The channel could not be reached or the connection failed.
    Transport,
    /// The channel asked to slow down.
    RateLimited,
    /// The channel answered with an unexpected HTTP status.
    Status(u16),
    /// The channel refused the call with this error code (a short, fixed identifier).
    Refused(&'static str),
    /// The channel reported a failure without proving rejection (a short, fixed label).
    Failed(&'static str),
    /// The response is not one the adapter understands.
    InvalidResponse,
}

impl ChannelError {
    /// Describes the delivery outcome of this attempt only.
    pub fn posting_status(&self) -> &'static str {
        match self {
            Self::RateLimited | Self::Status(400..=499 | 501) | Self::Refused(_) => "not posted",
            Self::Timeout
            | Self::Transport
            | Self::Status(_)
            | Self::Failed(_)
            | Self::InvalidResponse => "posting unconfirmed",
        }
    }

    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Timeout | Self::Transport | Self::RateLimited | Self::Status(500..=599)
        )
    }
}

impl fmt::Display for ChannelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("channel call timed out"),
            Self::Transport => f.write_str("channel unreachable"),
            Self::RateLimited => f.write_str("channel rate limited the call"),
            Self::Status(status) => write!(f, "channel answered HTTP {status}"),
            Self::Refused(code) => write!(f, "channel refused the call: {code}"),
            Self::Failed(code) => write!(f, "channel failed the call: {code}"),
            Self::InvalidResponse => f.write_str("channel response not understood"),
        }
    }
}

impl Error for ChannelError {}

/// A messaging channel the assistant answers in.
pub trait ChatChannel {
    /// Shows that an answer is being prepared. Best effort: a failure never stops the reply.
    /// Channels without such an indication keep this default, which does nothing.
    fn typing(&self, _conversation: &Conversation) -> Result<(), ChannelError> {
        Ok(())
    }

    /// Posts `text` as one message in `conversation`.
    fn reply(&self, conversation: &Conversation, text: &MessageText) -> Result<(), ChannelError>;
}

#[derive(Debug)]
pub enum ChatFailure {
    Store(LedgerError),
    Model(ModelError),
    Tool,
    Post(ChannelError),
    Attempts,
    Turns,
}

impl fmt::Display for ChatFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(e) => write!(f, "conversation storage failed: {e}"),
            Self::Model(e) => write!(f, "no answer: {e}"),
            Self::Tool => f.write_str("tool unavailable"),
            Self::Post(e) => write!(f, "reply {}: {e}", e.posting_status()),
            Self::Attempts => f.write_str("step attempts exhausted"),
            Self::Turns => f.write_str("model turn limit reached"),
        }
    }
}

impl ChatFailure {
    fn is_retryable(&self) -> bool {
        match self {
            Self::Model(e) => e.is_retryable(),
            Self::Post(e) => e.is_retryable(),
            Self::Tool => true,
            _ => false,
        }
    }
}

#[derive(Debug)]
pub enum ChatEvent {
    Retrying(ChatFailure),
    Terminal(ChatFailure),
    TypingFailed(ChannelError),
    ReplyPosted,
}

pub trait ChatRuntime {
    /// True if shutdown has arrived by the end of the wait (zero just checks it).
    fn stopped(&self, wait: Duration) -> bool;
    fn report(&self, event: ChatEvent);
}

enum Halt {
    Stopped,
    Failed(ChatFailure),
}

#[derive(Debug)]
pub struct DuplicateTool(pub &'static str);

impl fmt::Display for DuplicateTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "duplicate tool name: {}", self.0)
    }
}

impl Error for DuplicateTool {}

/// Collect descriptions in dispatch order, reading each registration's metadata once.
pub fn tool_descriptions<'a>(
    tools: &[&'a (impl Tool + ?Sized)],
) -> Result<Vec<&'a ToolDescription>, DuplicateTool> {
    let mut names = HashSet::with_capacity(tools.len());
    tools
        .iter()
        .map(|tool| {
            let description = tool.description();
            if names.insert(description.name) {
                Ok(description)
            } else {
                Err(DuplicateTool(description.name))
            }
        })
        .collect()
}

pub struct AnswerChat<'a> {
    store: &'a dyn ConversationStore,
    model: &'a dyn LanguageModel,
    channel: &'a dyn ChatChannel,
    tools: &'a [&'a dyn Tool],
    descriptions: Vec<&'a ToolDescription>,
    runtime: &'a dyn ChatRuntime,
}

impl<'a> AnswerChat<'a> {
    pub fn new(
        store: &'a dyn ConversationStore,
        model: &'a dyn LanguageModel,
        channel: &'a dyn ChatChannel,
        tools: &'a [&'a dyn Tool],
        runtime: &'a dyn ChatRuntime,
    ) -> Result<Self, DuplicateTool> {
        Ok(Self {
            store,
            model,
            channel,
            tools,
            descriptions: tool_descriptions(tools)?,
            runtime,
        })
    }

    pub fn run(&self, message: &ClaimedMessage) {
        let Err(Halt::Failed(failure)) = self.process(message) else {
            return;
        };
        self.runtime.report(ChatEvent::Terminal(failure));
        let record_failure = || self.store.record_failure(message.id);
        let attempts = match self.storage(record_failure) {
            Ok(attempts) => attempts,
            Err(Halt::Stopped) => return,
            Err(Halt::Failed(failure)) => {
                self.runtime.report(ChatEvent::Terminal(failure));
                let Some(attempts) = self.repair(record_failure) else {
                    return;
                };
                attempts
            }
        };
        self.post_apology(message, attempts);
    }

    fn process(&self, message: &ClaimedMessage) -> Result<(), Halt> {
        self.wait(Duration::ZERO)?;
        loop {
            let ChatProgress { attempts, state } = self.storage(|| self.store.load(message.id))?;
            match state {
                ChatState::Replying(Some(text)) => return self.post(message, attempts, &text),
                ChatState::Replying(None) => {
                    self.post_apology(message, attempts);
                    return Ok(());
                }
                _ if attempts >= ATTEMPTS => return Err(Halt::Failed(ChatFailure::Attempts)),
                ChatState::AwaitingTool(PendingCall {
                    turn,
                    position,
                    call,
                }) => {
                    let outcome = match self.descriptions.iter().position(|d| d.name == call.name) {
                        Some(index) => self.effect(message.id, attempts, || {
                            let id = ToolCallId::derive(message.id, turn, position);
                            self.tools[index]
                                .run(id, &call.arguments)
                                .map_err(|_| ChatFailure::Tool)
                        })?,
                        None => ToolOutcome::Failed("This tool is not available.".into()),
                    };
                    self.storage(|| {
                        self.store
                            .record_outcome(message.id, turn, position, &outcome)
                    })?;
                }
                ChatState::AwaitingModel { turns } => {
                    if turns >= TURNS {
                        return Err(Halt::Failed(ChatFailure::Turns));
                    }
                    // shortcut: send complete Conversation history until #99 adds a token budget.
                    let history = self.storage(|| self.store.history(message.id))?;
                    let turn = self.effect(message.id, attempts, || {
                        if let Err(e) = self.channel.typing(&message.conversation) {
                            self.runtime.report(ChatEvent::TypingFailed(e));
                        }
                        self.model
                            .turn(&history, &self.descriptions)
                            .map_err(ChatFailure::Model)
                    })?;
                    self.storage(|| self.store.record_turn(message.id, turns, &turn))?;
                }
            }
            self.wait(Duration::ZERO)?;
        }
    }

    fn post_apology(&self, message: &ClaimedMessage, mut attempts: u32) {
        let apology = failure_reply();
        loop {
            match self.post(message, attempts, &apology) {
                Ok(()) | Err(Halt::Stopped) => return,
                Err(Halt::Failed(failure)) => self.runtime.report(ChatEvent::Terminal(failure)),
            }
            let Some(used) = self.repair(|| self.store.record_failure(message.id)) else {
                return;
            };
            attempts = used;
        }
    }

    fn post(
        &self,
        message: &ClaimedMessage,
        attempts: u32,
        text: &MessageText,
    ) -> Result<(), Halt> {
        match self.effect(message.id, attempts, || {
            self.channel
                .reply(&message.conversation, text)
                .map_err(ChatFailure::Post)
        }) {
            Ok(()) => self.runtime.report(ChatEvent::ReplyPosted),
            Err(failure @ Halt::Failed(ChatFailure::Store(_))) => return Err(failure),
            Err(Halt::Failed(failure)) => self.runtime.report(ChatEvent::Terminal(failure)),
            Err(Halt::Stopped) => return Err(Halt::Stopped),
        }
        self.close(message.id);
        Ok(())
    }

    fn close(&self, id: MessageId) {
        if let Err(Halt::Failed(failure)) = self.storage(|| self.store.close(id)) {
            self.runtime.report(ChatEvent::Terminal(failure));
            let _ = self.repair(|| self.store.close(id));
        }
    }

    fn repair<T>(&self, mut write: impl FnMut() -> Result<T, LedgerError>) -> Option<T> {
        while !self.runtime.stopped(STORE_RECOVERY) {
            match write() {
                Ok(value) => return Some(value),
                Err(e) => self
                    .runtime
                    .report(ChatEvent::Retrying(ChatFailure::Store(e))),
            }
        }
        None
    }

    fn wait(&self, duration: Duration) -> Result<(), Halt> {
        if self.runtime.stopped(duration) {
            Err(Halt::Stopped)
        } else {
            Ok(())
        }
    }

    fn effect<T>(
        &self,
        id: MessageId,
        used: u32,
        mut attempt: impl FnMut() -> Result<T, ChatFailure>,
    ) -> Result<T, Halt> {
        if used >= ATTEMPTS {
            return Err(Halt::Failed(ChatFailure::Attempts));
        }
        for previous in used..ATTEMPTS {
            self.wait(if previous == 0 {
                Duration::ZERO
            } else {
                backoff(previous)
            })?;
            self.storage(|| self.store.count_attempt(id, previous))?;
            match attempt() {
                Ok(value) => return Ok(value),
                Err(failure) if previous + 1 == ATTEMPTS || !failure.is_retryable() => {
                    return Err(Halt::Failed(failure));
                }
                Err(failure) => self.runtime.report(ChatEvent::Retrying(failure)),
            }
        }
        unreachable!("the last attempt returns")
    }

    fn storage<T>(&self, mut write: impl FnMut() -> Result<T, LedgerError>) -> Result<T, Halt> {
        for attempt in 1..=ATTEMPTS {
            match write() {
                Ok(value) => return Ok(value),
                Err(e) if attempt == ATTEMPTS => return Err(Halt::Failed(ChatFailure::Store(e))),
                Err(e) => {
                    self.runtime
                        .report(ChatEvent::Retrying(ChatFailure::Store(e)));
                    self.wait(backoff(attempt))?;
                }
            }
        }
        unreachable!("the last attempt returns")
    }
}

pub fn failure_reply() -> MessageText {
    MessageText::parse(FAILURE_REPLY).expect("a valid fixed reply")
}

#[cfg(test)]
#[test]
fn reply_diagnostic_distinguishes_rejection_from_an_unconfirmed_post() {
    for (error, expected, retryable) in [
        (
            ChannelError::Transport,
            "posting unconfirmed: channel unreachable",
            true,
        ),
        (
            ChannelError::Timeout,
            "posting unconfirmed: channel call timed out",
            true,
        ),
        (
            ChannelError::RateLimited,
            "not posted: channel rate limited the call",
            true,
        ),
        (
            ChannelError::Status(204),
            "posting unconfirmed: channel answered HTTP 204",
            false,
        ),
        (
            ChannelError::Status(302),
            "posting unconfirmed: channel answered HTTP 302",
            false,
        ),
        (
            ChannelError::Status(303),
            "posting unconfirmed: channel answered HTTP 303",
            false,
        ),
        (
            ChannelError::Status(400),
            "not posted: channel answered HTTP 400",
            false,
        ),
        (
            ChannelError::Status(404),
            "not posted: channel answered HTTP 404",
            false,
        ),
        (
            ChannelError::Status(499),
            "not posted: channel answered HTTP 499",
            false,
        ),
        (
            ChannelError::Status(500),
            "posting unconfirmed: channel answered HTTP 500",
            true,
        ),
        (
            ChannelError::Status(501),
            "not posted: channel answered HTTP 501",
            true,
        ),
        (
            ChannelError::Status(502),
            "posting unconfirmed: channel answered HTTP 502",
            true,
        ),
        (
            ChannelError::Status(503),
            "posting unconfirmed: channel answered HTTP 503",
            true,
        ),
        (
            ChannelError::Refused("channel_not_found"),
            "not posted: channel refused the call: channel_not_found",
            false,
        ),
        (
            ChannelError::Failed("internal_error"),
            "posting unconfirmed: channel failed the call: internal_error",
            false,
        ),
        (
            ChannelError::Failed("unknown"),
            "posting unconfirmed: channel failed the call: unknown",
            false,
        ),
        (
            ChannelError::Failed("service_unavailable"),
            "posting unconfirmed: channel failed the call: service_unavailable",
            false,
        ),
        (
            ChannelError::InvalidResponse,
            "posting unconfirmed: channel response not understood",
            false,
        ),
    ] {
        assert_eq!(error.is_retryable(), retryable, "{error:?}");
        assert_eq!(
            ChatFailure::Post(error).to_string(),
            format!("reply {expected}")
        );
    }
}

#[cfg(test)]
mod tests;
