//! Answering an admitted message with its Conversation's durable history and suppressing
//! duplicates. A model answer is stored before it is posted.
//!
//! Admission (who may reach the assistant, from where) is decided by the channel adapter
//! before a [`ChatRequest`] exists, so nothing here ever sees a message it may not answer.

use std::error::Error;
use std::fmt;

use hex_domain::{Conversation, MessageId, MessageText, MessageTs};

use crate::LedgerError;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

/// One turn, independent of channel and model provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: Role,
    pub text: MessageText,
}

pub trait ConversationStore {
    /// Atomically records a new question and returns its Conversation's messages in
    /// processing order, ending with this question. `None` means it was already taken.
    fn take(&self, request: &ChatRequest) -> Result<Option<Vec<ChatMessage>>, LedgerError>;

    /// Stores the answer to a taken question before it is posted.
    fn record_answer(&self, id: MessageId, text: &MessageText) -> Result<(), LedgerError>;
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
    /// The response is not a well-formed answer.
    InvalidResponse,
    /// The answer was cut off at the configured output limit.
    Truncated,
    /// The model declined to answer.
    Refused,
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
    Refused(String),
    /// The response is not one the adapter understands.
    InvalidResponse,
}

impl fmt::Display for ChannelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("channel call timed out"),
            Self::Transport => f.write_str("channel unreachable"),
            Self::RateLimited => f.write_str("channel rate limited the call"),
            Self::Status(status) => write!(f, "channel answered HTTP {status}"),
            Self::Refused(code) => write!(f, "channel refused the call: {code}"),
            Self::InvalidResponse => f.write_str("channel response not understood"),
        }
    }
}

impl Error for ChannelError {}

/// Produces an answer to the last question in a Conversation.
pub trait LanguageModel {
    fn answer(&self, messages: &[ChatMessage]) -> Result<MessageText, ModelError>;
}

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
pub enum AnswerError {
    Store(LedgerError),
    Model(ModelError),
}

/// What answering a nonduplicate request did. Failed replies may still have been posted.
#[derive(Debug)]
pub struct Answered {
    pub typing_error: Option<ChannelError>,
    /// `Err` means the fixed [`FAILURE_REPLY`] was attempted instead of a model answer.
    pub answer: Result<(), AnswerError>,
    pub reply: Result<(), ChannelError>,
}

pub struct AnswerChat<'a> {
    store: &'a dyn ConversationStore,
    model: &'a dyn LanguageModel,
    channel: &'a dyn ChatChannel,
}

impl<'a> AnswerChat<'a> {
    pub fn new(
        store: &'a dyn ConversationStore,
        model: &'a dyn LanguageModel,
        channel: &'a dyn ChatChannel,
    ) -> Self {
        Self {
            store,
            model,
            channel,
        }
    }

    /// `None` indicates a duplicate, ignored without typing or a reply.
    pub fn answer(&self, request: &ChatRequest) -> Option<Answered> {
        let mut typing_error = None;
        let result = match self.store.take(request) {
            Ok(None) => return None,
            Err(e) => Err(AnswerError::Store(e)),
            Ok(Some(messages)) => {
                typing_error = self.channel.typing(&request.conversation).err();
                // shortcut: send the complete history until #99 adds a token budget.
                self.model
                    .answer(&messages)
                    .map_err(AnswerError::Model)
                    .and_then(|text| {
                        self.store
                            .record_answer(request.id(), &text)
                            .map_err(AnswerError::Store)?;
                        Ok(text)
                    })
            }
        };
        let (answer, text) = match result {
            Ok(text) => (Ok(()), text),
            Err(e) => (
                Err(e),
                MessageText::parse(FAILURE_REPLY).expect("a valid fixed reply"),
            ),
        };
        Some(Answered {
            typing_error,
            answer,
            reply: self.channel.reply(&request.conversation, &text),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use hex_domain::{ChatAdapter, ChatId};

    use super::*;

    #[derive(Default)]
    struct Peer {
        effects: RefCell<Vec<&'static str>>,
        replies: RefCell<Vec<(Conversation, MessageText)>>,
        history: RefCell<Vec<ChatMessage>>,
        duplicate: bool,
        take_error: bool,
        record_error: bool,
        model_error: bool,
        typing_error: bool,
    }

    impl ConversationStore for Peer {
        fn take(&self, request: &ChatRequest) -> Result<Option<Vec<ChatMessage>>, LedgerError> {
            self.effects.borrow_mut().push("take");
            if self.take_error {
                return Err(LedgerError::InUse);
            }
            if self.duplicate {
                return Ok(None);
            }
            let mut history = self.history.borrow_mut();
            history.push(ChatMessage {
                role: Role::User,
                text: request.text.clone(),
            });
            Ok(Some(history.clone()))
        }

        fn record_answer(&self, id: MessageId, text: &MessageText) -> Result<(), LedgerError> {
            self.effects.borrow_mut().push("record");
            assert_eq!(id, request().id());
            if self.record_error {
                return Err(LedgerError::InUse);
            }
            self.history.borrow_mut().push(ChatMessage {
                role: Role::Assistant,
                text: text.clone(),
            });
            Ok(())
        }
    }

    impl LanguageModel for Peer {
        fn answer(&self, messages: &[ChatMessage]) -> Result<MessageText, ModelError> {
            self.effects.borrow_mut().push("model");
            assert_eq!(messages, self.history.borrow().as_slice());
            if self.model_error {
                Err(ModelError::Unavailable { status: 503 })
            } else {
                Ok(MessageText::parse("an answer").unwrap())
            }
        }
    }

    impl ChatChannel for Peer {
        fn typing(&self, _: &Conversation) -> Result<(), ChannelError> {
            self.effects.borrow_mut().push("typing");
            if self.typing_error {
                Err(ChannelError::Refused("not_supported".into()))
            } else {
                Ok(())
            }
        }

        fn reply(
            &self,
            conversation: &Conversation,
            text: &MessageText,
        ) -> Result<(), ChannelError> {
            self.effects.borrow_mut().push("reply");
            self.replies
                .borrow_mut()
                .push((conversation.clone(), text.clone()));
            Ok(())
        }
    }

    fn request() -> ChatRequest {
        ChatRequest {
            conversation: Conversation {
                adapter: ChatAdapter::new("test"),
                workspace: ChatId::parse("T1").unwrap(),
                channel: ChatId::parse("D1").unwrap(),
                root: MessageTs::parse("1.000100").unwrap(),
            },
            ts: MessageTs::parse("1.000200").unwrap(),
            text: MessageText::parse("question").unwrap(),
        }
    }

    fn reply_is(peer: &Peer, expected: &str) {
        assert_eq!(
            *peer.replies.borrow(),
            [(
                request().conversation,
                MessageText::parse(expected).unwrap()
            )]
        );
    }

    #[test]
    fn a_failed_typing_indication_does_not_block_the_recorded_answer() {
        let peer = Peer {
            typing_error: true,
            ..Peer::default()
        };
        let outcome = AnswerChat::new(&peer, &peer, &peer)
            .answer(&request())
            .unwrap();
        assert_eq!(
            outcome.typing_error,
            Some(ChannelError::Refused("not_supported".into()))
        );
        assert!(outcome.answer.is_ok());
        assert_eq!(
            *peer.effects.borrow(),
            ["take", "typing", "model", "record", "reply"]
        );
        reply_is(&peer, "an answer");
    }

    #[test]
    fn duplicate_has_no_effect_after_take() {
        let peer = Peer {
            duplicate: true,
            ..Peer::default()
        };
        assert!(
            AnswerChat::new(&peer, &peer, &peer)
                .answer(&request())
                .is_none()
        );
        assert_eq!(*peer.effects.borrow(), ["take"]);
    }

    #[test]
    fn a_take_failure_posts_only_the_apology_without_calling_the_model() {
        let peer = Peer {
            take_error: true,
            ..Peer::default()
        };
        let outcome = AnswerChat::new(&peer, &peer, &peer)
            .answer(&request())
            .unwrap();
        assert!(matches!(
            outcome.answer,
            Err(AnswerError::Store(LedgerError::InUse))
        ));
        assert_eq!(*peer.effects.borrow(), ["take", "reply"]);
        reply_is(&peer, FAILURE_REPLY);
    }

    #[test]
    fn an_answer_that_cannot_be_recorded_is_not_posted() {
        let peer = Peer {
            record_error: true,
            ..Peer::default()
        };
        let outcome = AnswerChat::new(&peer, &peer, &peer)
            .answer(&request())
            .unwrap();
        assert!(matches!(
            outcome.answer,
            Err(AnswerError::Store(LedgerError::InUse))
        ));
        assert_eq!(
            *peer.effects.borrow(),
            ["take", "typing", "model", "record", "reply"]
        );
        reply_is(&peer, FAILURE_REPLY);
    }

    #[test]
    fn a_model_failure_keeps_the_question_and_posts_only_the_apology() {
        let peer = Peer {
            model_error: true,
            ..Peer::default()
        };
        let outcome = AnswerChat::new(&peer, &peer, &peer)
            .answer(&request())
            .unwrap();
        assert!(matches!(
            outcome.answer,
            Err(AnswerError::Model(ModelError::Unavailable { status: 503 }))
        ));
        assert_eq!(*peer.effects.borrow(), ["take", "typing", "model", "reply"]);
        assert_eq!(
            *peer.history.borrow(),
            [ChatMessage {
                role: Role::User,
                text: request().text
            }]
        );
        reply_is(&peer, FAILURE_REPLY);
    }
}
