//! Test-only watchdog shared by the unit tests (`#[cfg(test)] mod watchdog` in `lib.rs`) and the
//! integration probes (`#[path]` include in `tests/boundary.rs`).

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Bound on a whole test body, setup and shutdown included.
pub const WATCHDOG: Duration = Duration::from_secs(10);

/// Runs `body` on its own thread and fails, rather than hangs, once it exceeds [`WATCHDOG`].
/// A panic in `body` is re-raised here. On timeout the body's thread is left behind; the failing
/// test process ends it.
pub fn watchdog(body: impl FnOnce() + Send + 'static) {
    let (done, finished) = mpsc::channel();
    let thread = thread::spawn(move || {
        body();
        let _ = done.send(());
    });
    match finished.recv_timeout(WATCHDOG) {
        Ok(()) => thread.join().unwrap(),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(thread.join().unwrap_err())
        }
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("still running after {WATCHDOG:?}"),
    }
}
