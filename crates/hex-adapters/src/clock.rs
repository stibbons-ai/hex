//! The system clock.

use std::time::{SystemTime, UNIX_EPOCH};

use hex_application::Clock;
use hex_domain::OccurredAt;

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> OccurredAt {
        // A clock set before 1970 reads as the epoch rather than failing the event.
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        OccurredAt::from_unix_millis(u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
    }
}
