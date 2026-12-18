//! Domain: business values and rules. Depends on std only.

use std::time::Duration;

/// What a running hex service reports about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceStatus {
    /// Time since the service started serving.
    pub uptime: Duration,
}
