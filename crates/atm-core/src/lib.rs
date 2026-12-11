//! atm-core: the types `atm` and `atmd` share. Pure: no I/O and no environment reads at run time.

pub mod address;
pub mod build;
pub mod harness;
pub mod id;
pub mod message;
pub mod paths;
pub mod procid;
pub mod registry;
pub mod render;
pub mod sandbox;
pub mod schedule;
pub mod seat;
pub mod step;

/// Waits and sizes shared by the daemon, launcher and client.
pub mod limits {
    use std::time::Duration;

    /// Time between SIGTERM and SIGKILL when stopping an agent.
    pub const GRACE: Duration = Duration::from_secs(5);
    /// Longest time spent killing what is left under a launcher.
    pub const SWEEP_LIMIT: Duration = Duration::from_secs(10);
    /// Longest time to wait for a launcher to exit.
    pub const LAUNCHER_WAIT: Duration = Duration::from_secs(20);
    /// Longest time to wait for an entry's cleanup.
    pub const CLEANUP_WAIT: Duration = Duration::from_secs(5);
    /// Longest time to wait for a launcher's report.
    pub const REPORT_WAIT: Duration = Duration::from_secs(5);
    /// How long `start` waits before checking the agent is still up.
    pub const SETTLE: Duration = Duration::from_millis(500);
    /// Longest wire line, in bytes.
    pub const MAX_LINE: usize = 1_048_576;
    /// How long a blocker is held for a quiet agent before it is slipped in anyway.
    pub const BLOCKER_TIMEOUT: Duration = Duration::from_secs(300);
    /// Longest time an agent's `send --wait` waits for the reply.
    pub const WAIT_LIMIT: Duration = Duration::from_secs(90);
    /// How often atmd reads an agent's output file.
    pub const TICK: Duration = Duration::from_millis(50);
    /// Longest message body, in bytes. Also the longest text of a schedule.
    pub const MAX_BODY: usize = 262_144;
    /// Largest picture a message may carry, in bytes. It goes as a file, never on a wire line.
    pub const MAX_IMAGE: u64 = 10 * 1024 * 1024;
    /// The largest sum of picture sizes in one message, in bytes.
    pub const MAX_IMAGE_TOTAL: u64 = 20 * 1024 * 1024;
    /// The most pictures in one message.
    pub const MAX_IMAGE_COUNT: usize = 32;
    /// The most schedules one seat may hold (scheduling design goal 12). One value for everyone.
    pub const MAX_SCHEDULES: usize = 50;
    /// The shortest repeat a schedule may have (goal 4).
    pub const REPEAT_FLOOR: Duration = Duration::from_secs(60);
    /// How many times a firing is tried in all (goal 9).
    pub const TRIES: u32 = 3;
    /// The time between a firing's tries.
    pub const RETRY_GAP: Duration = Duration::from_secs(120);
    /// The longest cron expression a schedule may have, in bytes: room for any sensible one, and a bound on the
    /// work of each step through it.
    pub const MAX_CRON: usize = 100;
    // A body is smaller than a wire line.
    const _: () = assert!(MAX_BODY < MAX_LINE);
}

#[cfg(test)]
mod tests {
    use super::limits::*;
    use std::time::Duration;

    #[test]
    fn messaging_limits() {
        assert_eq!(BLOCKER_TIMEOUT, Duration::from_secs(300));
        assert_eq!(WAIT_LIMIT, Duration::from_secs(90));
        assert_eq!(TICK, Duration::from_millis(50));
        assert_eq!(MAX_BODY, 262_144);
    }

    #[test]
    fn scheduling_limits() {
        assert_eq!(MAX_SCHEDULES, 50);
        assert_eq!(REPEAT_FLOOR, Duration::from_secs(60));
        assert_eq!(TRIES, 3);
        assert_eq!(RETRY_GAP, Duration::from_secs(120));
        assert_eq!(MAX_CRON, 100);
    }
}
