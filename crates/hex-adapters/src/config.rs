//! The service's TOML settings file, validated before anything is served.
//!
//! Errors name the setting and, for syntax errors, the line, never the file's content: a
//! settings file may hold values that must not reach logs. Credentials never belong here;
//! the service reads them from its environment.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use hex_domain::{Category, ForwardingTarget, MailAddress};
use rustls::pki_types::ServerName;

use crate::anthropic::{MAX_OUTPUT_TOKENS, ModelName, ModelSettings};
use crate::control::{ControlSocket, SocketPathError};
use crate::http::Url;
use crate::slack::{SlackSettings, slack_id};

/// Largest settings file accepted, in bytes.
const MAX_LEN: u64 = 64 * 1024;

/// Default Slack Web API base.
const SLACK_API: &str = "https://slack.com/api";
/// Default Anthropic API base.
const ANTHROPIC_API: &str = "https://api.anthropic.com";
/// Default output limit of one answer, in tokens.
const DEFAULT_MAX_TOKENS: u32 = 1024;

/// Validated service settings.
#[derive(Debug)]
pub struct Settings {
    pub socket: ControlSocket,
    /// The Slack assistant; `None` when neither `[slack]` nor `[model]` is set.
    pub assistant: Option<AssistantSettings>,
    /// The private state directory; required with a mailbox or Slack.
    pub state: Option<PathBuf>,
    /// The mailbox whose INBOX hex accepts mail from, if configured.
    pub mailbox: Option<MailboxSettings>,
    pub forwarding: Vec<ForwardingSettings>,
    /// How long temporary Document bytes are kept from first storage.
    pub document_retention: Duration,
}

/// The assistant: always both its channel and its model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantSettings {
    pub slack: SlackSettings,
    pub model: ModelSettings,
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

/// A configured SMTP target over implicit TLS. Disabled targets are never opened.
#[derive(Debug)]
pub struct ForwardingSettings {
    pub target: ForwardingTarget,
    pub enabled: bool,
    /// Wait for SMTP confirmation after sending the end-of-DATA marker.
    pub final_reply_timeout: Duration,
    pub(crate) connection: ConnectionSettings,
    pub(crate) from: MailAddress,
    pub(crate) to: MailAddress,
}

#[derive(Debug)]
pub(crate) struct ConnectionSettings {
    pub host: String,
    pub server_name: ServerName<'static>,
    pub port: u16,
    pub user: String,
    pub password_file: PathBuf,
    pub ca_file: Option<PathBuf>,
    pub timeout: Duration,
}

/// Why the settings were rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    Read(io::ErrorKind),
    TooLarge,
    Syntax {
        line: usize,
    },
    /// A key the named table does not define.
    UnknownSetting(&'static str),
    Missing(&'static str),
    NotAString(&'static str),
    Socket(SocketPathError),
    /// The setting's value is unusable, for the fixed reason given.
    Invalid {
        setting: &'static str,
        reason: &'static str,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(io::ErrorKind::InvalidData) => f.write_str("not valid UTF-8"),
            Self::Read(kind) => write!(f, "cannot read: {kind}"),
            Self::TooLarge => write!(f, "larger than {MAX_LEN} bytes"),
            Self::Syntax { line } => write!(f, "invalid TOML at line {line}"),
            Self::UnknownSetting(table) => write!(
                f,
                "unknown setting in {table}; see config/hex.example.toml for every setting"
            ),
            Self::Missing(name) => write!(f, "missing setting `{name}`"),
            Self::NotAString(name) => write!(f, "setting `{name}` must be a string"),
            Self::Socket(e) => write!(f, "setting `socket`: {e}"),
            Self::Invalid { setting, reason } => write!(f, "setting `{setting}` {reason}"),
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
    let socket = required(&mut table, "socket")?;
    const RETENTION: &str = "document_retention_days";
    let retention_days = integer(
        &mut table,
        (RETENTION, RETENTION),
        (1, 3650, 90),
        "must be from 1 to 3650",
    )?;
    let slack = subtable(&mut table, "slack")?;
    let model = subtable(&mut table, "model")?;
    let state = string(&mut table, "state")?
        .map(|state| absolute(state, "state"))
        .transpose()?;
    let mailbox = match subtable(&mut table, "mailbox")? {
        None => None,
        Some(mut mailbox) => {
            let parsed = parse_mailbox(&mut mailbox)?;
            if !mailbox.is_empty() {
                return Err(ConfigError::UnknownSetting("[mailbox]"));
            }
            Some(parsed)
        }
    };
    let forwarding = match subtable(&mut table, "forwarding")? {
        None => Vec::new(),
        Some(_) if mailbox.is_none() => return Err(ConfigError::Missing("mailbox")),
        Some(mut targets) => parse_forwarding(&mut targets)?,
    };
    if !table.is_empty() {
        return Err(ConfigError::UnknownSetting("the top level"));
    }
    if (mailbox.is_some() || slack.is_some()) && state.is_none() {
        return Err(ConfigError::Missing("state"));
    }
    let socket = ControlSocket::parse(&socket).map_err(ConfigError::Socket)?;
    let assistant = match (slack, model) {
        (None, None) => None,
        (Some(_), None) => return Err(ConfigError::Missing("model")),
        (None, Some(_)) => return Err(ConfigError::Missing("slack")),
        (Some(slack), Some(model)) => Some(AssistantSettings {
            slack: parse_slack(slack)?,
            model: parse_model(model)?,
        }),
    };
    Ok(Settings {
        socket,
        assistant,
        state,
        mailbox,
        forwarding,
        document_retention: Duration::from_secs(retention_days * 86_400),
    })
}

fn parse_slack(mut table: toml::Table) -> Result<SlackSettings, ConfigError> {
    let id = |table: &mut toml::Table, setting, prefixes, reason| {
        slack_id(&required(table, setting)?, prefixes)
            .ok_or(ConfigError::Invalid { setting, reason })
    };
    let team = id(
        &mut table,
        "slack.team",
        "T",
        "must be the Slack ID of a workspace (T…)",
    )?;
    let main_channel = id(
        &mut table,
        "slack.main_channel",
        "D",
        "must be the Slack ID of a direct message (D…)",
    )?;
    const USERS: &str = "slack.allowed_users";
    let one_user = ConfigError::Invalid {
        setting: USERS,
        reason: "must list exactly one Slack user ID (U… or W…)",
    };
    let allowed_user = match table.remove("allowed_users") {
        None => return Err(ConfigError::Missing(USERS)),
        Some(toml::Value::Array(users)) => match users.as_slice() {
            [toml::Value::String(user)] => slack_id(user, "UW").ok_or(one_user)?,
            _ => return Err(one_user),
        },
        Some(_) => return Err(one_user),
    };
    let api = url(&mut table, "slack.api_base", SLACK_API)?;
    if !table.is_empty() {
        return Err(ConfigError::UnknownSetting("[slack]"));
    }
    Ok(SlackSettings {
        team,
        allowed_user,
        main_channel,
        api,
    })
}

fn parse_model(mut table: toml::Table) -> Result<ModelSettings, ConfigError> {
    if required(&mut table, "model.provider")? != "anthropic" {
        return Err(ConfigError::Invalid {
            setting: "model.provider",
            reason: "must be \"anthropic\", the only supported provider",
        });
    }
    let name =
        ModelName::parse(&required(&mut table, "model.name")?).ok_or(ConfigError::Invalid {
            setting: "model.name",
            reason: "must be a model id: 1 to 128 of letters, digits, `.`, `-`, `_`, `:`, `@`",
        })?;
    let max_tokens = match table.remove("max_tokens") {
        None => DEFAULT_MAX_TOKENS,
        Some(toml::Value::Integer(n)) if (1..=i64::from(MAX_OUTPUT_TOKENS)).contains(&n) => {
            n as u32
        }
        Some(_) => {
            return Err(ConfigError::Invalid {
                setting: "model.max_tokens",
                reason: "must be an integer from 1 to 4096",
            });
        }
    };
    let api = url(&mut table, "model.api_base", ANTHROPIC_API)?;
    if !table.is_empty() {
        return Err(ConfigError::UnknownSetting("[model]"));
    }
    Ok(ModelSettings {
        api,
        name,
        max_tokens,
    })
}

fn subtable(
    table: &mut toml::Table,
    key: &'static str,
) -> Result<Option<toml::Table>, ConfigError> {
    match table.remove(key) {
        None => Ok(None),
        Some(toml::Value::Table(sub)) => Ok(Some(sub)),
        Some(_) => Err(ConfigError::Invalid {
            setting: key,
            reason: "must be a table",
        }),
    }
}

/// Takes the string `setting` (a dotted `table.key` name) from its table.
fn string(table: &mut toml::Table, setting: &'static str) -> Result<Option<String>, ConfigError> {
    let key = setting.rsplit('.').next().unwrap_or(setting);
    match table.remove(key) {
        None => Ok(None),
        Some(toml::Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(ConfigError::NotAString(setting)),
    }
}

fn required(table: &mut toml::Table, setting: &'static str) -> Result<String, ConfigError> {
    string(table, setting)?.ok_or(ConfigError::Missing(setting))
}

fn url(table: &mut toml::Table, setting: &'static str, default: &str) -> Result<Url, ConfigError> {
    let raw = string(table, setting)?;
    Url::http(raw.as_deref().unwrap_or(default)).map_err(|e| ConfigError::Invalid {
        setting,
        reason: e.reason(),
    })
}

/// An integer setting in `min..=max`, else `default`.
fn integer(
    table: &mut toml::Table,
    (key, setting): (&str, &'static str),
    (min, max, default): (u64, u64, u64),
    reason: &'static str,
) -> Result<u64, ConfigError> {
    match table.remove(key) {
        None => Ok(default),
        Some(toml::Value::Integer(n)) => u64::try_from(n)
            .ok()
            .filter(|n| (min..=max).contains(n))
            .ok_or(ConfigError::Invalid { setting, reason }),
        Some(_) => Err(ConfigError::Invalid {
            setting,
            reason: "must be an integer",
        }),
    }
}

fn absolute(path: String, setting: &'static str) -> Result<PathBuf, ConfigError> {
    if Path::new(&path).is_absolute() && !path.contains('\0') {
        Ok(path.into())
    } else {
        Err(ConfigError::Invalid {
            setting,
            reason: "must be an absolute path",
        })
    }
}

/// Printable ASCII of 1 to `max` bytes: what an IMAP quoted string carries safely.
fn printable(
    value: String,
    setting: &'static str,
    max: usize,
    reason: &'static str,
) -> Result<String, ConfigError> {
    if (1..=max).contains(&value.len()) && value.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        Ok(value)
    } else {
        Err(ConfigError::Invalid { setting, reason })
    }
}

// Keep diagnostics fully qualified and static, without allocating dotted names.
macro_rules! connection_keys {
    ($table:literal) => {
        [
            concat!($table, ".host"),
            concat!($table, ".port"),
            concat!($table, ".user"),
            concat!($table, ".password_file"),
            concat!($table, ".ca_file"),
            concat!($table, ".timeout_secs"),
        ]
    };
}

fn parse_connection(
    table: &mut toml::Table,
    [
        host_key,
        port_key,
        user_key,
        password_key,
        ca_key,
        timeout_key,
    ]: [&'static str; 6],
    default_port: u64,
) -> Result<ConnectionSettings, ConfigError> {
    let host = required(table, host_key)?;
    let server_name = ServerName::try_from(host.as_str())
        .map(|name| name.to_owned())
        .map_err(|_| ConfigError::Invalid {
            setting: host_key,
            reason: "must be a DNS name or IP address",
        })?;
    let port = integer(
        table,
        ("port", port_key),
        (1, 65535, default_port),
        "must be a TCP port (1 to 65535)",
    )?;
    let user = printable(
        required(table, user_key)?,
        user_key,
        256,
        "must be 1 to 256 bytes of printable ASCII",
    )?;
    let password_file = absolute(required(table, password_key)?, password_key)?;
    let ca_file = string(table, ca_key)?
        .map(|path| absolute(path, ca_key))
        .transpose()?;
    let timeout = integer(
        table,
        ("timeout_secs", timeout_key),
        (1, 600, 30),
        "must be 1 to 600 seconds",
    )?;
    Ok(ConnectionSettings {
        host,
        server_name,
        port: u16::try_from(port).expect("validated range"),
        user,
        password_file,
        ca_file,
        timeout: Duration::from_secs(timeout),
    })
}

fn parse_forwarding(targets: &mut toml::Table) -> Result<Vec<ForwardingSettings>, ConfigError> {
    let mut forwarding = Vec::new();
    for target in ForwardingTarget::ALL {
        let Some(mut table) = subtable(targets, target.as_str())? else {
            continue;
        };
        let (connection, enabled, from, to, table_name) = match target {
            ForwardingTarget::SevDesk => (
                connection_keys!("forwarding.sevdesk"),
                "forwarding.sevdesk.enabled",
                "forwarding.sevdesk.from",
                "forwarding.sevdesk.to",
                "[forwarding.sevdesk]",
            ),
            ForwardingTarget::Paperless => (
                connection_keys!("forwarding.paperless-ngx"),
                "forwarding.paperless-ngx.enabled",
                "forwarding.paperless-ngx.from",
                "forwarding.paperless-ngx.to",
                "[forwarding.paperless-ngx]",
            ),
        };
        let enabled = match table.remove("enabled") {
            Some(toml::Value::Boolean(value)) => value,
            None => return Err(ConfigError::Missing(enabled)),
            Some(_) => {
                return Err(ConfigError::Invalid {
                    setting: enabled,
                    reason: "must be a boolean",
                });
            }
        };
        let connection = parse_connection(&mut table, connection, 465)?;
        let address = |table: &mut toml::Table, setting| {
            MailAddress::parse(required(table, setting)?).ok_or(ConfigError::Invalid {
                setting,
                reason: "must be a bare ASCII address",
            })
        };
        let from = address(&mut table, from)?;
        let to = address(&mut table, to)?;
        if !table.is_empty() {
            return Err(ConfigError::UnknownSetting(table_name));
        }
        forwarding.push(ForwardingSettings {
            target,
            enabled,
            // RFC 5321 §4.5.3.2.6: do not retransmit while the server may still accept DATA.
            final_reply_timeout: Duration::from_secs(600),
            connection,
            from,
            to,
        });
    }
    if !targets.is_empty() {
        return Err(ConfigError::UnknownSetting("[forwarding]"));
    }
    Ok(forwarding)
}

fn parse_mailbox(table: &mut toml::Table) -> Result<MailboxSettings, ConfigError> {
    let ConnectionSettings {
        host,
        server_name,
        port,
        user,
        password_file,
        ca_file,
        timeout,
    } = parse_connection(table, connection_keys!("mailbox"), 993)?;
    let category = Category::parse(
        &string(table, "category")?.ok_or(ConfigError::Missing("mailbox.category"))?,
    )
    .map_err(|_| ConfigError::Invalid {
        setting: "mailbox.category",
        reason: "must be `ER`, the only Category",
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
                reason: "must not contain `&`",
            });
        }
        if folder.eq_ignore_ascii_case("INBOX") {
            return Err(ConfigError::Invalid {
                setting,
                reason: "must not be INBOX",
            });
        }
        Ok(folder)
    };
    let accepted = folder(table, "mailbox.accepted", "accepted", "hex/accepted")?;
    let failed = folder(table, "mailbox.failed", "failed", "hex/failed")?;
    if accepted == failed {
        return Err(ConfigError::Invalid {
            setting: "mailbox.failed",
            reason: "must differ from `mailbox.accepted`",
        });
    }
    let max_bytes = integer(
        table,
        ("max_message_bytes", "mailbox.max_message_bytes"),
        (1, 256 * 1024 * 1024, 25 * 1024 * 1024),
        "must be 1 to 268435456 bytes",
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
        port,
        user,
        password_file,
        ca_file,
        category,
        accepted,
        failed,
        max_bytes,
        timeout,
        poll: Duration::from_secs(poll),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(text: &str) -> ConfigError {
        parse(text).unwrap_err()
    }

    const FORWARDING_MAILBOX: &str = "socket = '/tmp/hex.sock'\nstate = '/tmp/hex'\n\
        [mailbox]\nhost = 'localhost'\nuser = 'imap'\npassword_file = '/tmp/imap'\ncategory = 'ER'\n";
    const FORWARDING_TARGET: &str = "[forwarding.sevdesk]\nenabled = false\nhost = 'localhost'\n\
        user = 'smtp'\npassword_file = '/missing/password'\nca_file = '/missing/ca'\n\
        from = 'source@example.test'\nto = 'target@example.test'\n";

    #[test]
    fn example_forwarding_settings_are_accepted() {
        let example = include_str!("../../../config/hex.example.toml");
        let sample = example
            .lines()
            .skip_while(|line| *line != "# [forwarding.sevdesk]")
            .take_while(|line| !line.starts_with("# Optional: the Slack"))
            .filter_map(|line| line.strip_prefix("# "))
            .collect::<Vec<_>>()
            .join("\n");
        let settings = parse(&format!("{FORWARDING_MAILBOX}{sample}")).unwrap();
        assert_eq!(settings.forwarding.len(), 2);
        for (settings, target) in settings.forwarding.iter().zip(ForwardingTarget::ALL) {
            assert_eq!(settings.target, target);
            assert!(!settings.enabled);
            assert_eq!(settings.connection.port, 465);
            assert_eq!(settings.connection.timeout, Duration::from_secs(30));
            assert_eq!(settings.final_reply_timeout, Duration::from_secs(600));
        }
    }

    #[test]
    fn disabled_forwarding_accepts_unopened_files_but_validates_the_table() {
        let config = format!("{FORWARDING_MAILBOX}{FORWARDING_TARGET}");
        assert!(parse(&config).is_ok());
        for (old, new) in [
            ("enabled = false", ""),
            ("enabled = false", "enabled = 'false'"),
            ("[forwarding.sevdesk]", "[[forwarding.sevdesk]]"),
            ("host = 'localhost'\nuser = 'smtp'", "user = 'smtp'"),
            ("user = 'smtp'\n", ""),
            ("password_file = '/missing/password'\n", ""),
            ("from = 'source@example.test'\n", ""),
            ("to = 'target@example.test'\n", ""),
            ("user = 'smtp'", "user = 1"),
            ("'/missing/password'", "1"),
            ("'/missing/ca'", "1"),
            ("'target@example.test'", "1"),
            ("[forwarding.sevdesk]", "[forwarding.sevdesk]\nport = '465'"),
            (
                "[forwarding.sevdesk]",
                "[forwarding.sevdesk]\ntimeout_secs = '30'",
            ),
            ("[forwarding.sevdesk]", "[forwarding.unknown]"),
            ("[forwarding.sevdesk]", "[forwarding.sevdesk]\nunknown = 1"),
            ("[forwarding.sevdesk]", "[forwarding.sevdesk]\nport = 0"),
            (
                "[forwarding.sevdesk]",
                "[forwarding.sevdesk]\ntimeout_secs = 601",
            ),
            ("'localhost'\nuser = 'smtp'", "'bad host'\nuser = 'smtp'"),
            ("'smtp'", "''"),
            ("'/missing/password'", "'relative'"),
            ("'/missing/ca'", "'relative'"),
            ("'source@example.test'", "'Name <source@example.test>'"),
            ("'target@example.test'", "'a@b, c@d'"),
        ] {
            assert!(
                parse(&config.replace(old, new)).is_err(),
                "{old:?} → {new:?}"
            );
        }
        let no_mailbox = format!("socket = '/tmp/hex.sock'\n{FORWARDING_TARGET}");
        assert_eq!(err(&no_mailbox), ConfigError::Missing("mailbox"));
        assert_eq!(
            err(&format!("forwarding = 1\n{FORWARDING_MAILBOX}")),
            ConfigError::Invalid {
                setting: "forwarding",
                reason: "must be a table"
            }
        );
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
    fn document_retention_defaults_to_ninety_days_and_validates_the_range() {
        let socket = "socket = \"/a/b\"\n";
        assert_eq!(
            parse(socket).unwrap().document_retention,
            Duration::from_secs(7_776_000)
        );
        for (days, seconds) in [(1, 86_400), (3650, 315_360_000)] {
            let text = format!("{socket}document_retention_days = {days}");
            assert_eq!(
                parse(&text).unwrap().document_retention,
                Duration::from_secs(seconds)
            );
        }
        for (value, reason) in [
            ("0", "must be from 1 to 3650"),
            ("3651", "must be from 1 to 3650"),
            ("-1", "must be from 1 to 3650"),
            ("\"private\"", "must be an integer"),
            ("1.5", "must be an integer"),
        ] {
            assert_eq!(
                err(&format!("{socket}document_retention_days = {value}")),
                ConfigError::Invalid {
                    setting: "document_retention_days",
                    reason,
                }
            );
        }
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
                ConfigError::UnknownSetting("the top level"),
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

    const ASSISTANT: &str = r#"socket = "/a/b"
state = "/s"
[slack]
team = "T1"
allowed_users = ["U1"]
main_channel = "D1"
[model]
provider = "anthropic"
name = "claude-test"
"#;

    #[test]
    fn the_assistant_is_optional_but_complete() {
        assert!(parse("socket = \"/a/b\"").unwrap().assistant.is_none());
        let assistant = parse(ASSISTANT).unwrap().assistant.unwrap();
        assert_eq!(assistant.slack.allowed_user.as_str(), "U1");
        assert_eq!(assistant.slack.main_channel.as_str(), "D1");
        assert_eq!(assistant.slack.api.as_str(), SLACK_API);
        assert_eq!(assistant.model.api.as_str(), ANTHROPIC_API);
        assert_eq!(assistant.model.max_tokens, DEFAULT_MAX_TOKENS);

        let local = format!("{ASSISTANT}max_tokens = 64\napi_base = \"http://127.0.0.1:9\"\n");
        let model = parse(&local).unwrap().assistant.unwrap().model;
        assert_eq!(
            (model.max_tokens, model.api.as_str()),
            (64, "http://127.0.0.1:9")
        );
    }

    #[test]
    fn assistant_settings_fail_closed_and_name_no_value() {
        let secret = "SENTINEL-77ab";
        let users = |list: &str| ASSISTANT.replace(r#"["U1"]"#, list);
        let invalid = |setting, reason| ConfigError::Invalid { setting, reason };
        let one_user = invalid(
            "slack.allowed_users",
            "must list exactly one Slack user ID (U… or W…)",
        );
        for (text, want) in [
            (
                ASSISTANT.replace("allowed_users = [\"U1\"]\n", ""),
                ConfigError::Missing("slack.allowed_users"),
            ),
            (users("[]"), one_user.clone()),
            (users(r#"["U1", "U2"]"#), one_user.clone()),
            (users(&format!("[\"{secret}\"]")), one_user.clone()),
            (users("\"U1\""), one_user),
            (
                ASSISTANT.replace("\"D1\"", &format!("\"C{secret}\"")),
                invalid(
                    "slack.main_channel",
                    "must be the Slack ID of a direct message (D…)",
                ),
            ),
            (
                ASSISTANT.replace("main_channel = \"D1\"\n", ""),
                ConfigError::Missing("slack.main_channel"),
            ),
            (
                ASSISTANT.replace("\"T1\"", "\"U1\""),
                invalid("slack.team", "must be the Slack ID of a workspace (T…)"),
            ),
            (
                ASSISTANT.replace(
                    "[model]",
                    &format!("api_base = \"http://{secret}\"\n[model]"),
                ),
                invalid(
                    "slack.api_base",
                    "may use plain http only to 127.0.0.1, [::1] or localhost",
                ),
            ),
            (
                ASSISTANT.replace("[model]", &format!("token = \"{secret}\"\n[model]")),
                ConfigError::UnknownSetting("[slack]"),
            ),
            (
                ASSISTANT.replace("\"anthropic\"", "\"openai\""),
                invalid(
                    "model.provider",
                    "must be \"anthropic\", the only supported provider",
                ),
            ),
            (
                ASSISTANT.replace("name = \"claude-test\"\n", ""),
                ConfigError::Missing("model.name"),
            ),
            (
                format!("{ASSISTANT}max_tokens = 0\n"),
                invalid("model.max_tokens", "must be an integer from 1 to 4096"),
            ),
            (
                format!("{ASSISTANT}max_tokens = 4097\n"),
                invalid("model.max_tokens", "must be an integer from 1 to 4096"),
            ),
            (
                format!("{ASSISTANT}api_key = \"{secret}\"\n"),
                ConfigError::UnknownSetting("[model]"),
            ),
            (
                ASSISTANT[..ASSISTANT.find("[model]").unwrap()].to_owned(),
                ConfigError::Missing("model"),
            ),
            (
                format!(
                    "socket = \"/a/b\"\n{}",
                    &ASSISTANT[ASSISTANT.find("[model]").unwrap()..]
                ),
                ConfigError::Missing("slack"),
            ),
            (
                "socket = \"/a/b\"\nslack = 1\n[model]\n".into(),
                invalid("slack", "must be a table"),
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
        let invalid = |setting, reason| ConfigError::Invalid { setting, reason };
        for (extra, want) in [
            (format!("category = \"{secret}\""), None),
            (
                format!("{secret} = 1"),
                Some(ConfigError::UnknownSetting("[mailbox]")),
            ),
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

    #[test]
    fn one_settings_file_can_enable_mail_and_the_assistant() {
        let assistant_tables = &ASSISTANT[ASSISTANT.find("[slack]").unwrap()..];
        let settings = parse(&format!("{MAILBOX}{assistant_tables}")).unwrap();
        let mailbox = settings.mailbox.unwrap();
        assert_eq!(mailbox.host, "imap.example.com");
        let assistant = settings.assistant.unwrap();
        assert_eq!(assistant.slack.main_channel.as_str(), "D1");
    }
}
