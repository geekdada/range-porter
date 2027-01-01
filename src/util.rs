use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) fn unix_timestamp_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock drifted before unix epoch")
        .as_secs()
}

/// Lock-free record of the last activity. It is monotonic because a wall clock
/// stepping backwards would postpone idle timeouts.
#[derive(Debug)]
pub(crate) struct ActivityClock {
    created_at: Instant,
    last_active_millis: AtomicU64,
}

impl ActivityClock {
    pub(crate) fn new() -> Self {
        Self {
            created_at: Instant::now(),
            last_active_millis: AtomicU64::new(0),
        }
    }

    pub(crate) fn touch(&self) {
        let now = self.created_at.elapsed().as_millis() as u64;
        self.last_active_millis.store(now, Ordering::Relaxed);
    }

    pub(crate) fn idle_for(&self) -> Duration {
        let last_active = Duration::from_millis(self.last_active_millis.load(Ordering::Relaxed));
        self.created_at.elapsed().saturating_sub(last_active)
    }
}
