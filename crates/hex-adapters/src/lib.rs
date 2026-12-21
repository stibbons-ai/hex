//! Adapters: configuration, the local control socket and OS signals.

pub mod config;
pub mod control;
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
