//! Answering one admitted chat message: a best-effort typing indication, one language model
//! call and one final, non-streamed reply in the message's own Conversation.
//!
//! Admission (who may reach the assistant, from where) is decided by the channel adapter
//! before a [`ChatRequest`] exists, so nothing here ever sees a message it may not answer.

use std::error::Error;
use std::fmt;

use hex_domain::{Conversation, MessageText};

/// Replied when the model gives no answer. Fixed text, so no failure detail reaches the chat.
pub const FAILURE_REPLY: &str =
    "Sorry, I could not answer that just now. Please try again in a moment.";

/// An admitted message to answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatRequest {
    /// Where the message was posted; the reply goes to the same Conversation.
    pub conversation: Conversation,
    pub text: MessageText,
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

/// Produces one answer to a question.
pub trait LanguageModel {
    fn answer(&self, question: &MessageText) -> Result<MessageText, ModelError>;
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

/// What answering one request did. Each step's failure is kept for the caller to log; only
/// `reply` failing means nothing was posted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answered {
    pub typing: Result<(), ChannelError>,
    /// `Err` means the fixed [`FAILURE_REPLY`] was posted instead of an answer.
    pub answer: Result<(), ModelError>,
    pub reply: Result<(), ChannelError>,
}

/// Answers admitted chat requests, one model call and one reply each.
pub struct AnswerChat<'a> {
    model: &'a dyn LanguageModel,
    channel: &'a dyn ChatChannel,
}

impl<'a> AnswerChat<'a> {
    pub fn new(model: &'a dyn LanguageModel, channel: &'a dyn ChatChannel) -> Self {
        Self { model, channel }
    }

    pub fn answer(&self, request: &ChatRequest) -> Answered {
        let typing = self.channel.typing(&request.conversation);
        let (answer, text) = match self.model.answer(&request.text) {
            Ok(text) => (Ok(()), text),
            Err(e) => (
                Err(e),
                MessageText::parse(FAILURE_REPLY).expect("a valid fixed reply"),
            ),
        };
        Answered {
            typing,
            answer,
            reply: self.channel.reply(&request.conversation, &text),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use hex_domain::{ChatId, MessageTs};

    use super::*;

    /// Records every call in order; `typing` is left at the trait's default.
    #[derive(Default)]
    struct Plain {
        replies: RefCell<Vec<(Conversation, String)>>,
    }

    impl ChatChannel for Plain {
        fn reply(
            &self,
            conversation: &Conversation,
            text: &MessageText,
        ) -> Result<(), ChannelError> {
            self.replies
                .borrow_mut()
                .push((conversation.clone(), text.as_str().to_owned()));
            Ok(())
        }
    }

    /// A channel whose typing indication always fails.
    #[derive(Default)]
    struct BrokenTyping(Plain);

    impl ChatChannel for BrokenTyping {
        fn typing(&self, _: &Conversation) -> Result<(), ChannelError> {
            Err(ChannelError::Refused("not_supported".into()))
        }

        fn reply(
            &self,
            conversation: &Conversation,
            text: &MessageText,
        ) -> Result<(), ChannelError> {
            self.0.reply(conversation, text)
        }
    }

    struct Echo;

    impl LanguageModel for Echo {
        fn answer(&self, question: &MessageText) -> Result<MessageText, ModelError> {
            Ok(MessageText::parse(&format!("answer to {}", question.as_str())).unwrap())
        }
    }

    struct Down;

    impl LanguageModel for Down {
        fn answer(&self, _: &MessageText) -> Result<MessageText, ModelError> {
            Err(ModelError::Unavailable { status: 503 })
        }
    }

    fn request() -> ChatRequest {
        ChatRequest {
            conversation: Conversation {
                channel: ChatId::parse("D1").unwrap(),
                root: MessageTs::parse("1.000100").unwrap(),
            },
            text: MessageText::parse("question").unwrap(),
        }
    }

    #[test]
    fn a_channel_without_typing_still_gets_one_answer() {
        let channel = Plain::default();
        let answered = AnswerChat::new(&Echo, &channel).answer(&request());
        assert_eq!(
            answered,
            Answered {
                typing: Ok(()),
                answer: Ok(()),
                reply: Ok(())
            }
        );
        assert_eq!(
            channel.replies.into_inner(),
            [(request().conversation, "answer to question".to_owned())]
        );
    }

    #[test]
    fn a_failed_typing_indication_does_not_block_the_answer() {
        let channel = BrokenTyping::default();
        let answered = AnswerChat::new(&Echo, &channel).answer(&request());
        assert_eq!(
            answered.typing,
            Err(ChannelError::Refused("not_supported".into()))
        );
        assert_eq!((answered.answer, answered.reply), (Ok(()), Ok(())));
        assert_eq!(
            channel.0.replies.into_inner(),
            [(request().conversation, "answer to question".to_owned())]
        );
    }

    #[test]
    fn a_model_failure_is_explained_once_in_the_conversation() {
        let channel = Plain::default();
        let answered = AnswerChat::new(&Down, &channel).answer(&request());
        assert_eq!(
            answered.answer,
            Err(ModelError::Unavailable { status: 503 })
        );
        assert_eq!(answered.reply, Ok(()));
        assert_eq!(
            channel.replies.into_inner(),
            [(request().conversation, FAILURE_REPLY.to_owned())]
        );
    }
}
