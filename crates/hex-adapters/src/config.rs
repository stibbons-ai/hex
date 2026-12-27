//! The service's TOML settings file, validated before anything is served.
//!
//! Errors name the setting and, for syntax errors, the line, never the file's content: a
//! settings file may hold values that must not reach logs.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use hex_domain::Category;
use rustls::pki_types::ServerName;

use crate::control::{ControlSocket, SocketPathError};

/// Largest settings file accepted, in bytes.
const MAX_LEN: u64 = 64 * 1024;

/// Validated service settings.
#[derive(Debug)]
pub struct Settings {
    pub socket: ControlSocket,
    /// The private state directory; required with a mailbox.
    pub state: Option<PathBuf>,
    /// The mailbox whose INBOX hex accepts mail from; without one, hex only serves status.
    pub mailbox: Option<MailboxSettings>,
}

/// The `[mailbox]` table: an IMAP account reached over implicit TLS.
#[derive(Debug)]
pub struct MailboxSettings {
    pub host: String,
    pub server_name: ServerName<'static>,
    pub port: u16,
    pub user: String,
    /// A private file holding the password.
    pub password_file: PathBuf,
    /// PEM certificates to trust instead of the system's, e.g. for a self-hosted server.
    pub ca_file: Option<PathBuf>,
    /// The Category of every Intake from this mailbox.
    pub category: Category,
    /// Folders accepted and refused mail is moved to.
    pub accepted: String,
    pub failed: String,
    /// The largest email accepted, in bytes.
    pub max_bytes: u64,
    /// Longest silence of each connection step and command, and its time before it must
    /// keep a minimum transfer rate.
    pub timeout: Duration,
    /// Rescan interval when the server lacks IDLE.
    pub poll: Duration,
}

/// Why the settings were rejected.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    Read(io::ErrorKind),
    TooLarge,
    Syntax {
        line: usize,
    },
    UnknownSetting,
    Missing(&'static str),
    NotAString(&'static str),
    Socket(SocketPathError),
    /// The setting has the right type but breaks `rule`.
    Invalid {
        setting: &'static str,
        rule: &'static str,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(io::ErrorKind::InvalidData) => f.write_str("not valid UTF-8"),
            Self::Read(kind) => write!(f, "cannot read: {kind}"),
            Self::TooLarge => write!(f, "larger than {MAX_LEN} bytes"),
            Self::Syntax { line } => write!(f, "invalid TOML at line {line}"),
            Self::UnknownSetting => f.write_str(
                "unknown setting; see config/hex.example.toml for the settings that exist",
            ),
            Self::Missing(name) => write!(f, "missing setting `{name}`"),
            Self::NotAString(name) => write!(f, "setting `{name}` must be a string"),
            Self::Socket(e) => write!(f, "setting `socket`: {e}"),
            Self::Invalid { setting, rule } => write!(f, "setting `{setting}` {rule}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Reads and validates the settings file at `path`.
pub fn load(path: &Path) -> Result<Settings, ConfigError> {
    let file = File::open(path).map_err(|e| ConfigError::Read(e.kind()))?;
    parse(&read_limited(file)?)
}

/// Reads at most [`MAX_LEN`] + 1 bytes; size is checked before UTF-8, so a cut inside a
/// multibyte character still reports [`ConfigError::TooLarge`].
fn read_limited(reader: impl Read) -> Result<String, ConfigError> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_LEN + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| ConfigError::Read(e.kind()))?;
    if bytes.len() as u64 > MAX_LEN {
        return Err(ConfigError::TooLarge);
    }
    String::from_utf8(bytes).map_err(|_| ConfigError::Read(io::ErrorKind::InvalidData))
}

/// Validates settings text.
pub fn parse(text: &str) -> Result<Settings, ConfigError> {
    let mut table: toml::Table = text.parse().map_err(|e: toml::de::Error| {
        let start = e.span().map_or(0, |span| span.start);
        ConfigError::Syntax {
            line: text[..start.min(text.len())].matches('\n').count() + 1,
        }
    })?;
    let socket = string(&mut table, "socket")?.ok_or(ConfigError::Missing("socket"))?;
    let state = string(&mut table, "state")?
        .map(|state| absolute(state, "state"))
        .transpose()?;
    let mailbox = match table.remove("mailbox") {
        None => None,
        Some(toml::Value::Table(mut mailbox)) => {
            let parsed = parse_mailbox(&mut mailbox)?;
            if !mailbox.is_empty() {
                return Err(ConfigError::UnknownSetting);
            }
            Some(parsed)
        }
        Some(_) => {
            return Err(ConfigError::Invalid {
                setting: "mailbox",
                rule: "must be a table",
            });
        }
    };
    if !table.is_empty() {
        return Err(ConfigError::UnknownSetting);
    }
    if mailbox.is_some() && state.is_none() {
        return Err(ConfigError::Missing("state"));
    }
    Ok(Settings {
        socket: ControlSocket::parse(&socket).map_err(ConfigError::Socket)?,
        state,
        mailbox,
    })
}

fn string(table: &mut toml::Table, name: &'static str) -> Result<Option<String>, ConfigError> {
    match table.remove(name) {
        Some(toml::Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(ConfigError::NotAString(name)),
        None => Ok(None),
    }
}

/// An integer setting in `min..=max`, else `default`.
fn integer(
    table: &mut toml::Table,
    (key, setting): (&str, &'static str),
    (min, max, default): (u64, u64, u64),
    rule: &'static str,
) -> Result<u64, ConfigError> {
    match table.remove(key) {
        None => Ok(default),
        Some(toml::Value::Integer(n)) => u64::try_from(n)
            .ok()
            .filter(|n| (min..=max).contains(n))
            .ok_or(ConfigError::Invalid { setting, rule }),
        Some(_) => Err(ConfigError::Invalid {
            setting,
            rule: "must be an integer",
        }),
    }
}

fn absolute(path: String, setting: &'static str) -> Result<PathBuf, ConfigError> {
    if Path::new(&path).is_absolute() && !path.contains('\0') {
        Ok(path.into())
    } else {
        Err(ConfigError::Invalid {
            setting,
            rule: "must be an absolute path",
        })
    }
}

/// Printable ASCII of 1 to `max` bytes: what an IMAP quoted string carries safely.
fn printable(
    value: String,
    setting: &'static str,
    max: usize,
    rule: &'static str,
) -> Result<String, ConfigError> {
    if (1..=max).contains(&value.len()) && value.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        Ok(value)
    } else {
        Err(ConfigError::Invalid { setting, rule })
    }
}

fn parse_mailbox(table: &mut toml::Table) -> Result<MailboxSettings, ConfigError> {
    let host = string(table, "host")?.ok_or(ConfigError::Missing("mailbox.host"))?;
    let server_name = ServerName::try_from(host.as_str())
        .map(|name| name.to_owned())
        .map_err(|_| ConfigError::Invalid {
            setting: "mailbox.host",
            rule: "must be a DNS name or IP address",
        })?;
    let port = integer(
        table,
        ("port", "mailbox.port"),
        (1, 65535, 993),
        "must be a TCP port (1 to 65535)",
    )?;
    let user = printable(
        string(table, "user")?.ok_or(ConfigError::Missing("mailbox.user"))?,
        "mailbox.user",
        256,
        "must be 1 to 256 bytes of printable ASCII",
    )?;
    let password_file = absolute(
        string(table, "password_file")?.ok_or(ConfigError::Missing("mailbox.password_file"))?,
        "mailbox.password_file",
    )?;
    let ca_file = string(table, "ca_file")?
        .map(|path| absolute(path, "mailbox.ca_file"))
        .transpose()?;
    let category = Category::parse(
        &string(table, "category")?.ok_or(ConfigError::Missing("mailbox.category"))?,
    )
    .map_err(|_| ConfigError::Invalid {
        setting: "mailbox.category",
        rule: "must be `ER`, the only Category",
    })?;
    let folder = |table: &mut toml::Table, setting: &'static str, name, default: &str| {
        let folder = printable(
            string(table, name)?.unwrap_or_else(|| default.to_owned()),
            setting,
            255,
            "must be 1 to 255 bytes of printable ASCII",
        )?;
        // IMAP mailbox names are modified UTF-7, where `&` starts an encoding (RFC 3501
        // §5.1.3); hex sends names as given, so a literal `&` would name another folder.
        if folder.contains('&') {
            return Err(ConfigError::Invalid {
                setting,
                rule: "must not contain `&`",
            });
        }
        if folder.eq_ignore_ascii_case("INBOX") {
            return Err(ConfigError::Invalid {
                setting,
                rule: "must not be INBOX",
            });
        }
        Ok(folder)
    };
    let accepted = folder(table, "mailbox.accepted", "accepted", "hex/accepted")?;
    let failed = folder(table, "mailbox.failed", "failed", "hex/failed")?;
    if accepted == failed {
        return Err(ConfigError::Invalid {
            setting: "mailbox.failed",
            rule: "must differ from `mailbox.accepted`",
        });
    }
    let max_bytes = integer(
        table,
        ("max_message_bytes", "mailbox.max_message_bytes"),
        (1, 256 * 1024 * 1024, 25 * 1024 * 1024),
        "must be 1 to 268435456 bytes",
    )?;
    let timeout = integer(
        table,
        ("timeout_secs", "mailbox.timeout_secs"),
        (1, 600, 30),
        "must be 1 to 600 seconds",
    )?;
    let poll = integer(
        table,
        ("poll_secs", "mailbox.poll_secs"),
        (1, 3600, 60),
        "must be 1 to 3600 seconds",
    )?;
    Ok(MailboxSettings {
        host,
        server_name,
        port: u16::try_from(port).expect("validated range"),
        user,
        password_file,
        ca_file,
        category,
        accepted,
        failed,
        max_bytes,
        timeout: Duration::from_secs(timeout),
        poll: Duration::from_secs(poll),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(text: &str) -> ConfigError {
        parse(text).unwrap_err()
    }

    #[test]
    fn reads_are_capped_and_size_is_checked_before_utf8() {
        let max = MAX_LEN as usize;
        assert_eq!(read_limited(&vec![b'#'; max][..]).unwrap().len(), max);

        let big = vec![b'#'; 4 * max];
        let mut unread = &big[..];
        assert_eq!(read_limited(&mut unread), Err(ConfigError::TooLarge));
        assert_eq!(big.len() - unread.len(), max + 1, "bytes read");

        // Valid UTF-8 whose two-byte `é` straddles the cut after MAX_LEN + 1 bytes.
        let split = format!("##{}\n", "é".repeat(max / 2));
        assert!(!split.is_char_boundary(max + 1));
        assert_eq!(read_limited(split.as_bytes()), Err(ConfigError::TooLarge));

        let invalid = read_limited(&b"# \xff\n"[..]).unwrap_err();
        assert_eq!(invalid, ConfigError::Read(io::ErrorKind::InvalidData));
        assert_eq!(invalid.to_string(), "not valid UTF-8");
        assert_eq!(ConfigError::TooLarge.to_string(), "larger than 65536 bytes");
    }

    #[test]
    fn accepts_an_absolute_socket() {
        let settings = parse("socket = \"/run/user/1/hex/hex.sock\"\n").unwrap();
        assert_eq!(
            settings.socket.as_path(),
            Path::new("/run/user/1/hex/hex.sock")
        );
    }

    #[test]
    fn each_cause_is_distinct_and_names_no_value() {
        let secret = "SENTINEL-4c1d";
        for (text, want) in [
            (
                format!("socket = \"/a/b\"\n{secret} = [\n"),
                ConfigError::Syntax { line: 2 },
            ),
            (
                format!("socket = \"/a/b\"\ntoken = \"{secret}\""),
                ConfigError::UnknownSetting,
            ),
            (
                format!("token = \"{secret}\""),
                ConfigError::Missing("socket"),
            ),
            ("socket = 7".into(), ConfigError::NotAString("socket")),
            (
                format!("socket = \"{secret}/hex.sock\""),
                ConfigError::Socket(SocketPathError::NotAbsolute),
            ),
        ] {
            let got = err(&text);
            assert_eq!(got, want, "{text}");
            assert!(!got.to_string().contains(secret), "{got}");
        }
    }

    const MAILBOX: &str = "socket = \"/s/hex.sock\"\nstate = \"/s\"\n[mailbox]\n\
        host = \"imap.example.com\"\nuser = \"hex@example.com\"\n\
        password_file = \"/s/password\"\ncategory = \"ER\"\n";

    #[test]
    fn a_mailbox_has_safe_defaults_and_maps_to_its_category() {
        assert!(parse("socket = \"/s/hex.sock\"").unwrap().mailbox.is_none());
        let settings = parse(MAILBOX).unwrap();
        assert_eq!(settings.state.as_deref(), Some(Path::new("/s")));
        let mailbox = settings.mailbox.unwrap();
        assert_eq!(mailbox.category, Category::Er);
        assert_eq!(
            (mailbox.host.as_str(), mailbox.port),
            ("imap.example.com", 993)
        );
        assert_eq!(
            (mailbox.accepted.as_str(), mailbox.failed.as_str()),
            ("hex/accepted", "hex/failed")
        );
        assert_eq!(mailbox.max_bytes, 25 * 1024 * 1024);
        assert_eq!(mailbox.timeout, Duration::from_secs(30));
        assert_eq!(mailbox.poll, Duration::from_secs(60));
        assert_eq!(mailbox.ca_file, None);
    }

    #[test]
    fn each_mailbox_cause_names_its_setting_and_no_value() {
        let secret = "SENTINEL-77ab";
        let invalid = |setting, rule| ConfigError::Invalid { setting, rule };
        for (extra, want) in [
            (format!("category = \"{secret}\""), None),
            (format!("{secret} = 1"), Some(ConfigError::UnknownSetting)),
            (
                format!("port = \"{secret}\""),
                Some(invalid("mailbox.port", "must be an integer")),
            ),
            (
                "port = 0".into(),
                Some(invalid("mailbox.port", "must be a TCP port (1 to 65535)")),
            ),
            (
                format!("ca_file = \"{secret}\""),
                Some(invalid("mailbox.ca_file", "must be an absolute path")),
            ),
            (
                "accepted = \"inbox\"".into(),
                Some(invalid("mailbox.accepted", "must not be INBOX")),
            ),
            (
                format!("accepted = \"R&D/{secret}\""),
                Some(invalid("mailbox.accepted", "must not contain `&`")),
            ),
            (
                format!("failed = \"{secret}&-\""),
                Some(invalid("mailbox.failed", "must not contain `&`")),
            ),
            (
                "failed = \"hex/accepted\"".into(),
                Some(invalid(
                    "mailbox.failed",
                    "must differ from `mailbox.accepted`",
                )),
            ),
            (
                format!("failed = \"{secret}\\u00e9\""),
                Some(invalid(
                    "mailbox.failed",
                    "must be 1 to 255 bytes of printable ASCII",
                )),
            ),
            (
                "max_message_bytes = 0".into(),
                Some(invalid(
                    "mailbox.max_message_bytes",
                    "must be 1 to 268435456 bytes",
                )),
            ),
            (
                "timeout_secs = 0".into(),
                Some(invalid("mailbox.timeout_secs", "must be 1 to 600 seconds")),
            ),
            (
                "poll_secs = 3601".into(),
                Some(invalid("mailbox.poll_secs", "must be 1 to 3600 seconds")),
            ),
        ] {
            // A later key of the same name is a TOML error, so the base category is replaced.
            let text = if want.is_none() {
                MAILBOX.replace("category = \"ER\"", &extra)
            } else {
                format!("{MAILBOX}{extra}\n")
            };
            let want = want.unwrap_or(invalid(
                "mailbox.category",
                "must be `ER`, the only Category",
            ));
            let got = err(&text);
            assert_eq!(got, want, "{text}");
            assert!(!got.to_string().contains(secret), "{got}");
        }
        for (text, want) in [
            (
                MAILBOX.replace("state = \"/s\"\n", ""),
                ConfigError::Missing("state"),
            ),
            (
                MAILBOX.replace("host = \"imap.example.com\"", "host = \"a b\""),
                invalid("mailbox.host", "must be a DNS name or IP address"),
            ),
            (
                MAILBOX.replace("user = \"hex@example.com\"\n", ""),
                ConfigError::Missing("mailbox.user"),
            ),
            (
                MAILBOX.replace("\"/s/password\"", "\"password\""),
                invalid("mailbox.password_file", "must be an absolute path"),
            ),
            (
                "socket = \"/s/hex.sock\"\nmailbox = 1".into(),
                invalid("mailbox", "must be a table"),
            ),
        ] {
            assert_eq!(err(&text), want, "{text}");
        }
    }
}
