//! SIGINT and SIGTERM as a readable descriptor (self-pipe), for graceful shutdown.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

/// Write end of the installed pipe, or -1. The handler may only use async-signal-safe calls.
static WAKE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_: libc::c_int) {
    let fd = WAKE.load(Ordering::Relaxed);
    if fd >= 0 {
        // A full pipe already holds a pending wake-up, so a failed write loses nothing.
        // SAFETY: `fd` is the open, non-blocking write end; `write` is async-signal-safe.
        unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
    }
}

/// Becomes readable once SIGINT or SIGTERM arrives. Install once, before serving.
pub struct ShutdownSignal {
    read: OwnedFd,
    write: OwnedFd,
}

impl ShutdownSignal {
    /// Creates a shutdown pipe for direct `raise()` calls without installing OS handlers.
    pub fn unregistered() -> io::Result<Self> {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors `pipe` writes.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `pipe` just returned these descriptors; nothing else owns them.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        for (fd, flags) in [(fds[0], 0), (fds[1], libc::O_NONBLOCK)] {
            // SAFETY: plain fcntl calls on descriptors owned above.
            let ok = unsafe {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == 0
                    && libc::fcntl(fd, libc::F_SETFL, flags) == 0
            };
            if !ok {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self { read, write })
    }

    pub fn install() -> io::Result<Self> {
        let shutdown = Self::unregistered()?;
        WAKE.store(shutdown.write.as_raw_fd(), Ordering::Relaxed);
        for signal in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: a zeroed sigaction with an empty mask and a valid handler is well formed.
            let ok = unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(signal, &action, std::ptr::null_mut()) == 0
            };
            if !ok {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(shutdown)
    }

    pub(crate) fn fd(&self) -> RawFd {
        self.read.as_raw_fd()
    }

    /// Signals shutdown from within the process, as SIGTERM would.
    pub fn raise(&self) {
        // A full pipe already holds a pending wake-up, so a failed write loses nothing.
        // SAFETY: `write` is the open, non-blocking write end.
        unsafe { libc::write(self.write.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
    }

    /// Waits up to `timeout` for the signal; `true` once it has arrived. Never consumes it,
    /// so every waiter sees it.
    pub fn wait(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut fd = libc::pollfd {
            fd: self.fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let millis = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
            // SAFETY: `fd` is one valid pollfd entry.
            // A negative result is EINTR; other poll failures cannot occur for one valid fd.
            if unsafe { libc::poll(&mut fd, 1, millis) } > 0 {
                return true;
            }
            if deadline <= Instant::now() {
                return false;
            }
        }
    }
}

impl Drop for ShutdownSignal {
    fn drop(&mut self) {
        let _ = WAKE.compare_exchange(
            self.write.as_raw_fd(),
            -1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_signal_only_wakes_the_installed_pipe() {
        // This is the only test in this binary that installs the process-wide handlers.
        let installed = ShutdownSignal::install().unwrap();
        let dropped = ShutdownSignal::unregistered().unwrap();
        let unregistered = ShutdownSignal::unregistered().unwrap();
        drop(dropped);

        // SAFETY: The handler for SIGTERM was installed above and remains registered.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        assert!(
            installed.wait(Duration::ZERO),
            "installed pipe did not wake"
        );
        assert!(!unregistered.wait(Duration::ZERO));
        unregistered.raise();
        assert!(unregistered.wait(Duration::ZERO));
    }
}
