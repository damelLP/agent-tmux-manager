//! Federation: the peer door, through which a paired `atmd` asks this one, and the asking of paired ones.
//! Off unless `[federation]` is in `config.toml`, which is read once, when the daemon starts.
//!
//! - [`handshake`]: the exchange and its keys, with no socket.
//! - `config`: the section and the key files.
//! - `wire`: one exchange's lines over TCP, under one deadline.
//! - `door`: the listener, and the table of what a peer may ask.

mod config;
mod door;
pub mod handshake;
mod wire;

use super::{Daemon, Limits};
use atm_core::paths::Paths;
use config::Federation;
use door::{Door, Quiet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long one exchange may take, from the first byte to the last.
pub const EXCHANGE: Duration = Duration::from_secs(10);

/// How long the door waits before it tries again to bind an address it could not have.
pub const BIND_AGAIN: Duration = Duration::from_secs(5);

/// This daemon's federation, if it has one.
pub(super) struct Peers(Option<Arc<Live>>);

/// A federation that is on.
struct Live {
    federation: Federation,
    limits: Times,
    door: Mutex<Door>,
    quiet: Mutex<Quiet>,
}

struct Times {
    exchange: Duration,
    bind_again: Duration,
}

impl Peers {
    /// No federation.
    #[cfg(test)]
    pub(super) fn off() -> Self {
        Self(None)
    }

    /// Reads `[federation]` and the key files. Whatever is wrong with them is said in the log and turns
    /// federation off, or the one peer: it never stops the daemon.
    pub(super) fn open(paths: &Paths, limits: &Limits) -> Self {
        match config::read(paths, |note| eprintln!("atmd: federation: {note}")) {
            Ok(Some(federation)) => Self(Some(Arc::new(Live {
                federation,
                limits: Times {
                    exchange: limits.peer_exchange,
                    bind_again: limits.peer_bind_again,
                },
                door: Mutex::new(Door::Closed("it has not started".to_owned())),
                quiet: Mutex::new(Quiet::new()),
            }))),
            Ok(None) => Self(None),
            Err(why) => {
                eprintln!("atmd: federation is off: {why}");
                Self(None)
            }
        }
    }

    /// Starts the door when federation is on, and says whether it did. A door that cannot be started is
    /// said in the log.
    pub(super) fn start(&self, d: &Arc<Daemon>) -> bool {
        let Some(live) = &self.0 else {
            return false;
        };
        match door::start(Arc::clone(d), Arc::clone(live)) {
            Ok(()) => true,
            Err(error) => {
                live.set_door(Door::Closed(format!("its thread did not start ({error})")));
                false
            }
        }
    }
}

impl Live {
    /// Records whether the door listens, and says so in the log when that changed.
    fn set_door(&self, door: Door) {
        let mut current = self.door.lock().unwrap_or_else(PoisonError::into_inner);
        if *current == door {
            return;
        }
        let address = self.federation.listen;
        match &door {
            Door::Listening => eprintln!("atmd: the peer door listens on {address}"),
            Door::Closed(why) => {
                eprintln!("atmd: the peer door is not listening on {address}: {why}");
            }
        }
        *current = door;
    }

    /// Says in the log that a call was refused, unless this minute's lines are used up.
    fn note_refused(&self, line: impl FnOnce() -> String) {
        let lines = self
            .quiet
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .lines(Instant::now(), line);
        for line in lines {
            eprintln!("atmd: {line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::schedule::Scheduler;

    fn limits() -> Limits {
        Limits {
            timeout: atm_core::limits::BLOCKER_TIMEOUT,
            wait_limit: atm_core::limits::WAIT_LIMIT,
            follow_write: crate::daemon::FOLLOW_WRITE,
            repeat_floor: atm_core::limits::REPEAT_FLOOR,
            retry_gap: atm_core::limits::RETRY_GAP,
            peer_exchange: EXCHANGE,
            peer_bind_again: BIND_AGAIN,
        }
    }

    fn daemon(home: &std::path::Path) -> Arc<Daemon> {
        let schedules = Scheduler::open(
            home.join("schedules.json"),
            atm_core::limits::REPEAT_FLOOR,
            atm_core::limits::RETRY_GAP,
            atm_core::limits::BLOCKER_TIMEOUT,
        )
        .unwrap();
        Arc::new(Daemon::for_test(home, schedules))
    }

    #[test]
    fn with_no_federation_section_nothing_is_on_and_no_listener_is_started() {
        for config in ["", "[[channel]]\nname = 'relay'\ncommand = '/bin/true'\n"] {
            let (dir, paths) = config::tests::home(config);
            let peers = Peers::open(&paths, &limits());
            assert!(peers.0.is_none());
            assert!(!peers.start(&daemon(dir.path())));
        }
    }

    #[test]
    fn a_section_that_is_refused_turns_federation_off() {
        let config = "[federation]\nname = \"north\"\nlisten = \"north.example:7411\"\n";
        let (dir, paths) = config::tests::home(config);
        let peers = Peers::open(&paths, &limits());
        assert!(peers.0.is_none());
        assert!(!peers.start(&daemon(dir.path())));
    }

    #[test]
    fn a_section_that_reads_is_on_with_the_peers_whose_keys_could_be_used() {
        let config = "[federation]\nname = \"north\"\nlisten = \"127.0.0.1:7411\"\n\n\
                      [[federation.peer]]\nname = \"south\"\naddress = \"127.0.0.1:7412\"\nreach = \"all\"\n\n\
                      [[federation.peer]]\nname = \"east\"\naddress = \"127.0.0.1:7413\"\nreach = []\n";
        let (_dir, paths) = config::tests::home(config);
        config::tests::key(&paths, "south", 1);
        let live = Peers::open(&paths, &limits()).0.unwrap();
        assert_eq!(live.federation.name, "north");
        let names: Vec<&str> = (live.federation.peers.iter())
            .map(|peer| peer.name.as_str())
            .collect();
        assert_eq!(names, ["south"]);
        // Not listening until the door has bound its address.
        assert!(matches!(*live.door.lock().unwrap(), Door::Closed(_)));
    }
}
