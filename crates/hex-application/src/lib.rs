//! Application: use cases and the ports they need. Depends on Domain only.

use std::time::Instant;

pub use hex_domain::ServiceStatus;

/// Answers status queries about the running service.
pub trait StatusQuery {
    fn status(&self) -> ServiceStatus;
}

/// Reports how long the service has been serving.
pub struct ReportStatus {
    started: Instant,
}

impl ReportStatus {
    /// Starts the uptime clock now.
    pub fn start() -> Self {
        Self {
            started: Instant::now(),
        }
    }
}

impl StatusQuery for ReportStatus {
    fn status(&self) -> ServiceStatus {
        ServiceStatus {
            uptime: self.started.elapsed(),
        }
    }
}
