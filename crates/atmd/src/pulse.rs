//! A count of changes, and a way to wait for the next one.

use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Following connections wait on it; agents' threads, the store and the daemon's own changes move it on.
#[derive(Default)]
pub struct Pulse {
    count: Mutex<u64>,
    moved: Condvar,
}

impl Pulse {
    pub fn bump(&self) {
        let mut count = self.count.lock().unwrap_or_else(PoisonError::into_inner);
        *count = count.wrapping_add(1);
        self.moved.notify_all();
    }

    pub fn count(&self) -> u64 {
        *self.count.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until the count is no longer `seen`, or `limit` passes, and returns the count.
    pub fn wait(&self, seen: u64, limit: Duration) -> u64 {
        let end = Instant::now() + limit;
        let mut count = self.count.lock().unwrap_or_else(PoisonError::into_inner);
        while *count == seen {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            count = self
                .moved
                .wait_timeout(count, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        *count
    }
}
