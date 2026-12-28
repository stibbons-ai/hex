//! Adapters: configuration, the local control socket, OS signals, the clock, SQLite state and
//! the IMAP mailbox.

pub mod clock;
pub mod config;
pub mod control;
pub mod documents;
pub mod imap;
pub mod intake;
pub mod ledger;
pub mod mime;
mod private_state;
pub mod signal;

/// Writes one diagnostic line to stderr and ignores failure. Unlike `eprintln!` it never
/// panics once stderr's reader is gone, so logging cannot kill the service or strand its work.
#[macro_export]
macro_rules! diagnose {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr(), $($arg)*);
    }};
}
