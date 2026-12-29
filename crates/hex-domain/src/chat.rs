//! Chat values: Conversations in a messaging channel and the text exchanged in them.

use std::fmt;

/// Longest message text accepted or sent, in bytes; within Slack's 40,000-character limit.
pub const MAX_TEXT: usize = 40_000;
/// Longest external chat identifier, in bytes.
const MAX_ID: usize = 32;
/// Longest message timestamp, in bytes.
const MAX_TS: usize = 32;

/// Text of one chat message: 1 to [`MAX_TEXT`] bytes, not only whitespace. Its content never
/// reaches `Debug` or a log; use [`MessageText::as_str`] to send it.
#[derive(Clone, PartialEq, Eq)]
pub struct MessageText(String);

/// Why text is not a message. Never carries the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidMessageText {
    Blank,
    TooLong,
}

impl fmt::Display for InvalidMessageText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blank => f.write_str("message text is empty or only whitespace"),
            Self::TooLong => write!(f, "message text is longer than {MAX_TEXT} bytes"),
        }
    }
}

impl std::error::Error for InvalidMessageText {}

impl MessageText {
    pub fn parse(text: &str) -> Result<Self, InvalidMessageText> {
        if text.len() > MAX_TEXT {
            Err(InvalidMessageText::TooLong)
        } else if text.trim().is_empty() {
            Err(InvalidMessageText::Blank)
        } else {
            Ok(Self(text.to_owned()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for MessageText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MessageText({} bytes)", self.0.len())
    }
}

/// A channel-assigned identifier (user, channel or workspace): 1 to 32 of `A-Z` and `0-9`.
/// External, so never derived from or mixed with hex's own IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatId(String);

/// Why text is not a chat identifier or message timestamp. Never carries the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidChatRef;

impl fmt::Display for InvalidChatRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a valid chat identifier or message timestamp")
    }
}

impl std::error::Error for InvalidChatRef {}

impl ChatId {
    pub fn parse(text: &str) -> Result<Self, InvalidChatRef> {
        let valid = (1..=MAX_ID).contains(&text.len())
            && text
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
        if valid {
            Ok(Self(text.to_owned()))
        } else {
            Err(InvalidChatRef)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ChatId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A message's channel-assigned timestamp, `<digits>.<digits>`, unique within its channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageTs(String);

impl MessageTs {
    pub fn parse(text: &str) -> Result<Self, InvalidChatRef> {
        let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        let valid = text.len() <= MAX_TS
            && text
                .split_once('.')
                .is_some_and(|(secs, fraction)| digits(secs) && digits(fraction));
        if valid {
            Ok(Self(text.to_owned()))
        } else {
            Err(InvalidChatRef)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One direct-message root and its replies: the channel it is in and the root's timestamp.
/// Answers go here, never to the Main channel by default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    pub channel: ChatId,
    pub root: MessageTs,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_text_is_bounded_and_never_debugged() {
        assert_eq!(MessageText::parse(" \n\t"), Err(InvalidMessageText::Blank));
        assert_eq!(MessageText::parse(""), Err(InvalidMessageText::Blank));
        let max = "x".repeat(MAX_TEXT);
        assert!(MessageText::parse(&max).is_ok());
        assert_eq!(
            MessageText::parse(&format!("{max}x")),
            Err(InvalidMessageText::TooLong)
        );
        let text = MessageText::parse("SENTINEL secret question").unwrap();
        assert_eq!(text.as_str(), "SENTINEL secret question");
        assert_eq!(format!("{text:?}"), "MessageText(24 bytes)");
    }

    #[test]
    fn chat_references_are_validated() {
        assert!(ChatId::parse("D0123ABC").is_ok());
        for bad in ["", "d0123", "D01-23", &"A".repeat(33)] {
            assert_eq!(ChatId::parse(bad), Err(InvalidChatRef), "{bad:?}");
        }
        assert!(MessageTs::parse("1355517523.000005").is_ok());
        for bad in [
            "",
            "1355517523",
            ".5",
            "1.",
            "1.2.3",
            "1x.2",
            &"1".repeat(40),
        ] {
            assert_eq!(MessageTs::parse(bad), Err(InvalidChatRef), "{bad:?}");
        }
    }
}
