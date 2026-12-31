//! Adapters: configuration, the local control socket, OS signals, the clock, SQLite state,
//! the IMAP mailbox, Slack and the language model.

pub mod anthropic;
pub mod clock;
pub mod config;
pub mod control;
pub mod conversations;
pub mod documents;
pub mod http;
pub mod imap;
pub mod intake;
pub mod ledger;
pub mod mail_transport;
pub mod mime;
mod private_state;
pub mod secret;
pub mod signal;
pub mod slack;
pub mod smtp;

/// Writes one diagnostic line to stderr and ignores failure. Unlike `eprintln!` it never
/// panics once stderr's reader is gone, so logging cannot kill the service or strand its work.
#[macro_export]
macro_rules! diagnose {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr().lock(), $($arg)*);
    }};
}
