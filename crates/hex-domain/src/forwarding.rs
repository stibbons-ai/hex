//! Stable Forwarding identity and validated SMTP envelope addresses.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForwardingTarget {
    SevDesk,
    Paperless,
}

impl ForwardingTarget {
    pub const ALL: [Self; 2] = [Self::SevDesk, Self::Paperless];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SevDesk => "sevdesk",
            Self::Paperless => "paperless-ngx",
        }
    }
}

impl fmt::Display for ForwardingTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardingFailure {
    Unauthorized,
    Rejected,
    Expired,
    Missing,
    Exhausted,
}

impl ForwardingFailure {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unauthorized => "unauthorized",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
            Self::Missing => "missing",
            Self::Exhausted => "exhausted",
        }
    }

    pub fn parse(token: &str) -> Option<Self> {
        [
            Self::Unauthorized,
            Self::Rejected,
            Self::Expired,
            Self::Missing,
            Self::Exhausted,
        ]
        .into_iter()
        .find(|cause| cause.as_str() == token)
    }
}

impl fmt::Display for ForwardingFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unauthorized => "credentials refused",
            Self::Rejected => "message rejected",
            Self::Expired => "Document expired; supply it again",
            Self::Missing => "Document is missing",
            Self::Exhausted => "attempt limit reached",
        })
    }
}

/// One bare ASCII mailbox with a dot-atom local part and a DNS domain.
#[derive(Clone, PartialEq, Eq)]
pub struct MailAddress(String);

impl MailAddress {
    pub fn parse(text: String) -> Option<Self> {
        let (local, domain) = text.split_once('@')?;
        let valid = text.len() <= 254
            && local.len() <= 64
            && local.split('.').all(|atom| {
                !atom.is_empty()
                    && atom
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&b))
            })
            && domain.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        valid.then_some(Self(text))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for MailAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MailAddress(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_storage_tokens() {
        assert_eq!(
            ForwardingTarget::ALL.map(ForwardingTarget::as_str),
            ["sevdesk", "paperless-ngx"]
        );
        assert_eq!(
            [
                "unauthorized",
                "rejected",
                "expired",
                "missing",
                "exhausted"
            ]
            .map(ForwardingFailure::parse),
            [
                ForwardingFailure::Unauthorized,
                ForwardingFailure::Rejected,
                ForwardingFailure::Expired,
                ForwardingFailure::Missing,
                ForwardingFailure::Exhausted
            ]
            .map(Some)
        );
        assert_eq!(ForwardingFailure::parse("unknown"), None);
    }

    #[test]
    fn accepts_only_bare_ascii_dot_atom_and_dns_labels() {
        let address = "a+b.c@foo-bar.example";
        assert_eq!(
            MailAddress::parse(address.into()).unwrap().as_str(),
            address
        );
        for invalid in [
            "ab",
            "@b",
            "a@",
            "a..b@c",
            ".a@b",
            "a.@b",
            "a@b.",
            "a@-b",
            "a@b-",
            "a@b_c",
            "a@b@c",
            "A <a@b>",
            "a@b,c@d",
            "a@b\r\nDATA",
            "\"a\"@b",
            "a@bücher",
        ] {
            assert!(MailAddress::parse(invalid.into()).is_none(), "{invalid:?}");
        }
        assert!(MailAddress::parse(format!("{}@b", "a".repeat(65))).is_none());
        let label = "b".repeat(63);
        assert!(MailAddress::parse(format!("a@{label}")).is_some());
        assert!(MailAddress::parse(format!("a@{label}b")).is_none());
        assert!(MailAddress::parse(format!("a@{label}.{label}.{label}.{label}")).is_none());
    }
}
