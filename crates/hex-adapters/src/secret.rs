//! Credentials read from the environment, never from the settings file, and never printed.

use std::env;
use std::fmt;

/// A credential. `Debug` shows only that it is redacted.
#[derive(Clone)]
pub struct Secret(String);

/// Why a credential is unusable. Names the variable, never its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretError {
    Missing(&'static str),
    Invalid {
        variable: &'static str,
        prefix: &'static str,
    },
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(variable) => write!(f, "environment variable {variable} is not set"),
            Self::Invalid { variable, prefix } => write!(
                f,
                "environment variable {variable} must be a token starting with `{prefix}` \
                 without spaces"
            ),
        }
    }
}

impl std::error::Error for SecretError {}

impl Secret {
    /// Reads `variable`, which must hold `prefix` followed by visible ASCII.
    pub fn from_env(variable: &'static str, prefix: &'static str) -> Result<Self, SecretError> {
        let value = env::var_os(variable).ok_or(SecretError::Missing(variable))?;
        Self::parse(value.to_str().unwrap_or(""), prefix)
            .ok_or(SecretError::Invalid { variable, prefix })
    }

    /// `value` as a credential if it is `prefix` followed by visible ASCII.
    pub fn parse(value: &str, prefix: &str) -> Option<Self> {
        let valid = value.len() > prefix.len()
            && value.len() <= 1024
            && value.starts_with(prefix)
            && value.bytes().all(|b| b.is_ascii_graphic());
        valid.then(|| Self(value.to_owned()))
    }

    /// The credential, for an outgoing request header only.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_need_their_prefix_and_never_print() {
        let token = Secret::parse("xoxb-SENTINEL", "xoxb-").unwrap();
        assert_eq!(token.expose(), "xoxb-SENTINEL");
        assert_eq!(format!("{token:?}"), "Secret(<redacted>)");
        for bad in ["", "xoxb-", "xapp-1", "xoxb-a b", "xoxb-\n"] {
            assert!(Secret::parse(bad, "xoxb-").is_none(), "{bad:?}");
        }
        let e = SecretError::Invalid {
            variable: "HEX_SLACK_BOT_TOKEN",
            prefix: "xoxb-",
        };
        assert!(e.to_string().contains("HEX_SLACK_BOT_TOKEN"));
    }
}
