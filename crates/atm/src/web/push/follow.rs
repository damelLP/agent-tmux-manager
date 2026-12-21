//! Follow the owner's status independently of any open browser.

use super::send;
use crate::{
    client::CallError,
    web::{
        daemon::Daemon,
        events::{CHECK, RETRY},
        pairing::Pairing,
        STOP,
    },
};
use atm_protocol::StatusLine;
use serde_json::json;
use std::{
    collections::{btree_map::Entry, BTreeMap},
    ffi::OsStr,
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

// Terminal chat waits two seconds before marking a displayed message seen (SEEN_AFTER_MS).
const PUSH_WAIT: Duration = Duration::from_secs(5);

type Counts = BTreeMap<String, Count>;

struct Count {
    remembered: u64,
    wait: Option<Wait>,
}

struct Wait {
    until: Duration,
    unseen: u64,
}

impl Count {
    fn observe(&mut self, unseen: u64, now: Duration) {
        if unseen <= self.remembered {
            self.remembered = unseen;
            self.wait = None;
        } else if let Some(wait) = &mut self.wait {
            // There is still unread growth; keep the original deadline.
            wait.unseen = unseen;
        } else {
            self.wait = Some(Wait {
                until: now + PUSH_WAIT,
                unseen,
            });
        }
    }
}

pub(in crate::web) fn run(daemon: &Daemon, pairing: &Pairing, contact: &str) {
    let running = || !STOP.load(Ordering::Relaxed);
    let started = Instant::now();
    // Keep counts and deadlines across disconnects. Wait for a fresh line before checking
    // overdue waits after a reconnect.
    let mut previous = Counts::new();
    while running() {
        let opened = daemon
            .owner()
            .and_then(|_| daemon.open("status", json!({"follow": true})));
        if let Ok(mut lines) = opened {
            let mut fresh = false;
            while running() {
                let line = match lines.next(Some(CHECK)) {
                    Ok(Some(value)) => {
                        let Ok(line) = serde_json::from_value(value) else {
                            break;
                        };
                        Some(line)
                    }
                    Err(CallError::Timeout) => None,
                    _ => break,
                };
                // Don't check any waits until this connection has supplied a fresh snapshot.
                if line.is_none() && !fresh {
                    continue;
                }
                fresh = true;
                let (counts, notify) = changes(previous, line, started.elapsed());
                previous = counts;
                for agent in notify {
                    if !running() {
                        break;
                    }
                    send::send(pairing, &agent, contact, OsStr::new("curl"));
                }
            }
        }
        if running() {
            thread::sleep(RETRY);
        }
    }
}

fn changes(mut counts: Counts, line: Option<StatusLine>, now: Duration) -> (Counts, Vec<String>) {
    if let Some(line) = line {
        // Only agents named in the line change; remote peer-owed rows have no web route.
        for agent in line.agents {
            match counts.entry(agent.id) {
                Entry::Occupied(mut count) => count.get_mut().observe(agent.unseen, now),
                Entry::Vacant(count) => {
                    // First sighting is a baseline, even after startup.
                    count.insert(Count {
                        remembered: agent.unseen,
                        wait: None,
                    });
                }
            }
        }
    }
    let mut notify = Vec::new();
    for (agent, count) in &mut counts {
        if let Some(wait) = count.wait.take_if(|wait| wait.until <= now) {
            // observe cancels waits as soon as the count returns to the remembered level.
            count.remembered = wait.unseen;
            notify.push(agent.clone());
        }
    }
    (counts, notify)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(agents: &[(&str, u64)]) -> StatusLine {
        let agents: Vec<_> = agents.iter().map(|(id, unseen)| {
            json!({"id": id, "unseen": unseen, "harness": "claude", "work": {"state": "idle"}, "interrupt": true})
        }).collect();
        serde_json::from_value(json!({"agents": agents})).unwrap()
    }

    #[derive(Default)]
    struct Follow(Counts);

    impl Follow {
        fn step(&mut self, ms: u64, agents: Option<&[(&str, u64)]>) -> Vec<String> {
            let (next, sent) = changes(
                std::mem::take(&mut self.0),
                agents.map(line),
                Duration::from_millis(ms),
            );
            self.0 = next;
            sent
        }

        fn update(&mut self, ms: u64, agents: &[(&str, u64)]) -> Vec<String> {
            self.step(ms, Some(agents))
        }

        fn tick(&mut self, ms: u64) -> Vec<String> {
            self.step(ms, None)
        }
    }

    #[test]
    fn seen_during_push_wait_suppresses_notification() {
        let mut f = Follow::default();
        assert!(f.update(0, &[("first", 3)]).is_empty());
        assert!(f.update(1_000, &[("first", 4)]).is_empty());
        assert!(f.update(3_000, &[("first", 0)]).is_empty());
        assert!(f.tick(6_000).is_empty());
    }

    #[test]
    fn still_unseen_at_deadline_pushes_once() {
        let mut f = Follow::default();
        assert!(f.update(0, &[("first", 3)]).is_empty());
        assert!(f.tick(5_000).is_empty()); // Old unread messages seed silently.
        assert!(f.update(6_000, &[("first", 4)]).is_empty());
        assert!(f.tick(10_999).is_empty());
        assert_eq!(f.tick(11_000), ["first"]);
        assert!(f.update(11_250, &[("first", 4)]).is_empty());
        assert!(f.tick(16_250).is_empty());
    }

    #[test]
    fn unread_burst_pushes_once_without_extending_wait() {
        let mut f = Follow::default();
        assert!(f.update(0, &[("first", 1)]).is_empty());
        assert!(f.update(1_000, &[("first", 2)]).is_empty());
        assert!(f.update(5_000, &[("first", 4)]).is_empty());
        assert_eq!(f.update(6_000, &[("first", 3)]), ["first"]);
        assert!(f.tick(10_000).is_empty());
    }

    #[test]
    fn fall_to_remembered_count_cancels_wait_and_new_rise_starts_another() {
        let mut f = Follow::default();
        assert!(f.update(0, &[("first", 3)]).is_empty());
        assert!(f.update(1_000, &[("first", 4)]).is_empty());
        assert!(f.update(2_000, &[("first", 1)]).is_empty());
        assert!(f.update(3_000, &[("first", 2)]).is_empty());
        assert!(f.tick(6_000).is_empty());
        assert_eq!(f.tick(8_000), ["first"]);
    }

    #[test]
    fn agent_first_seen_after_startup_seeds_then_pushes_only_for_a_later_rise() {
        let mut f = Follow::default();
        assert!(f.update(0, &[("first", 1)]).is_empty());
        assert!(f.update(1_000, &[("first", 1), ("late", 3)]).is_empty());
        assert!(f.tick(6_000).is_empty());
        assert!(f.update(7_000, &[("first", 1), ("late", 4)]).is_empty());
        assert!(f.tick(11_999).is_empty());
        assert_eq!(f.tick(12_000), ["late"]);
        assert!(f.tick(17_000).is_empty());
    }

    #[test]
    fn agent_returning_with_the_same_unseen_count_does_not_push() {
        let mut f = Follow::default();
        assert!(f.update(0, &[("first", 3)]).is_empty());
        assert!(f.update(1_000, &[]).is_empty());
        assert!(f.update(2_000, &[("first", 3)]).is_empty());
        assert!(f.tick(7_000).is_empty());
    }

    #[test]
    fn agent_returning_with_a_higher_count_waits_for_only_the_growth() {
        let mut f = Follow::default();
        assert!(f.update(0, &[("read", 3), ("unread", 3)]).is_empty());
        assert!(f.update(1_000, &[]).is_empty());
        assert!(f.update(2_000, &[("read", 4), ("unread", 4)]).is_empty());
        // Clearing only the new unread growth is enough to cancel the wait.
        assert!(f.update(4_000, &[("read", 3), ("unread", 4)]).is_empty());
        assert!(f.tick(6_999).is_empty());
        assert_eq!(f.tick(7_000), ["unread"]);
        assert!(f.tick(12_000).is_empty());
    }

    #[test]
    fn agent_leaving_during_a_wait_still_pushes_at_the_deadline() {
        let mut f = Follow::default();
        assert!(f.update(0, &[("first", 0)]).is_empty());
        assert!(f.update(1_000, &[("first", 1)]).is_empty());
        assert!(f.update(4_000, &[]).is_empty());
        assert!(f.tick(5_999).is_empty());
        assert_eq!(f.tick(6_000), ["first"]);
        assert!(f.update(7_000, &[("first", 1)]).is_empty());
        assert!(f.tick(12_000).is_empty());
    }

    #[test]
    fn reconnect_judges_overdue_waits_against_fresh_counts_when_present() {
        let mut f = Follow::default();
        assert!(f
            .update(0, &[("first", 0), ("second", 0), ("third", 0)])
            .is_empty());
        assert!(f
            .update(1_000, &[("first", 1), ("second", 1), ("third", 1)])
            .is_empty());
        // No ticks while disconnected. Fresh counts cancel the second wait;
        // the omitted agent keeps its last known count and still pushes.
        assert_eq!(
            f.update(7_000, &[("first", 1), ("second", 0)]),
            ["first", "third"]
        );
        assert!(f
            .update(8_000, &[("first", 1), ("second", 0), ("third", 1)])
            .is_empty());
        assert!(f.tick(13_000).is_empty());
    }
}
