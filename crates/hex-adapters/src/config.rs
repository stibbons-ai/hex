//! The service's TOML settings file, validated before anything is served.
//!
//! Errors name the setting and, for syntax errors, the line, never the file's content: a
//! settings file may hold values that must not reach logs.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use crate::control::{ControlSocket, SocketPathError};

/// Largest settings file accepted, in bytes.
const MAX_LEN: u64 = 64 * 1024;

/// Validated service settings.
#[derive(Debug)]
pub struct Settings {
    pub socket: ControlSocket,
}

/// Why the settings were rejected.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    Read(io::ErrorKind),
    TooLarge,
    Syntax { line: usize },
    UnknownSetting,
    Missing(&'static str),
    NotAString(&'static str),
    Socket(SocketPathError),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(io::ErrorKind::InvalidData) => f.write_str("not valid UTF-8"),
            Self::Read(kind) => write!(f, "cannot read: {kind}"),
            Self::TooLarge => write!(f, "larger than {MAX_LEN} bytes"),
            Self::Syntax { line } => write!(f, "invalid TOML at line {line}"),
            Self::UnknownSetting => f.write_str("unknown setting; the only setting is `socket`"),
            Self::Missing(name) => write!(f, "missing setting `{name}`"),
            Self::NotAString(name) => write!(f, "setting `{name}` must be a string"),
            Self::Socket(e) => write!(f, "setting `socket`: {e}"),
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
    let socket = match table.remove("socket") {
        Some(toml::Value::String(socket)) => socket,
        Some(_) => return Err(ConfigError::NotAString("socket")),
        None => return Err(ConfigError::Missing("socket")),
    };
    if !table.is_empty() {
        return Err(ConfigError::UnknownSetting);
    }
    Ok(Settings {
        socket: ControlSocket::parse(&socket).map_err(ConfigError::Socket)?,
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
}
