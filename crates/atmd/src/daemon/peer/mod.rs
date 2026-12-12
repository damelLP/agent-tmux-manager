//! Federation: the peer door, through which a paired `atmd` asks this one, and the asking of paired ones.
//! Off unless `[federation]` is in `config.toml`, which is read once, when the daemon starts.
//!
//! - [`handshake`]: the exchange and its keys, with no socket.
//! - `config`: the section and the key files.
//! - `wire`: one exchange's lines over TCP, under one deadline.
//! - `door`: the listener, and the table of what a peer may ask.
//! - `dial`: asking a peer. [`list`] is the local request that does, for the owner and for agents.
//!
//! One `reach` line works both ways. It names the local agents the peer sees in the list it gets from this
//! door, and those same agents are the local ones that see that peer's list through `peer.list`: an agent a
//! peer may not reach is told nothing of that peer. The owner sees every peer.
//!
//! What a peer says of its agents is another machine's text, and it reaches local agents. A remote summary
//! is given to them as plain text made one line, with control characters, line separators and the marks
//! that turn text round written as escapes (`atm_core::render::one_line`), so it cannot add a row or change
//! how its neighbours read. That is all that is done to it: what it says is the peer's, and an agent that
//! reads it reads words a paired install chose. A remote name is taken only if it is a name.

mod config;
mod dial;
mod door;
pub mod handshake;
mod shipper;
mod whois;
mod wire;

use super::agent::now_ms;
use super::{
    internal, invalid_params, not_found, refused, route, watch::Recovery, Caller, Daemon, Limits,
};
use crate::store::Store;
use atm_core::id::{MessageId, ValidId};
use atm_core::paths::Paths;
use atm_protocol::{
    PeerAgent, PeerDoor, PeerEntry, PeerHold, PeerListResult, PeerState, PeerSwitchParams,
    PeerSwitchResult, WireError, PEER_OFF_THERE,
};
use config::{Federation, Peer};
use dial::{Outcome, Why};
use door::{Door, Quiet, Refusals};
use serde_json::Value;
use shipper::Shipper;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard};
use std::thread;
use std::time::{Duration, Instant};
use std::{fs, io};

/// How long one exchange may take, from the first byte to the last.
pub const EXCHANGE: Duration = Duration::from_secs(10);

/// How long the door waits before it tries again to bind an address it could not have.
pub const BIND_AGAIN: Duration = Duration::from_secs(5);

/// How long a paired daemon that did not answer is remembered so, and not asked again.
pub const ASK_AGAIN: Duration = Duration::from_secs(15);

/// Time between attempts to ship the same outbound message.
pub const SHIP_AGAIN: Duration = Duration::from_secs(15);

const SWITCHED_OFF: &str = "it was switched off by the owner";

/// This daemon's federation, if its settings ask for one.
pub(super) enum Peers {
    /// No `[federation]` section: nothing listens, nothing is asked, nothing is said.
    None,
    /// A section that was refused: off, with the fixed text that says why to the owner.
    Refused(&'static str),
    On(Arc<Live>),
}

pub(super) enum Outbound {
    Hidden,
    Off(String),
    Ready(Option<PeerHold>),
}

/// A federation that is on.
pub(super) struct Live {
    federation: Federation,
    limits: Times,
    door: Mutex<Door>,
    refusals: Refusals,
    /// The log's few lines a minute for calls the door closed, which anyone who reaches the door can cause.
    calls: Mutex<Quiet>,
    /// Authenticated lookup failures have their own budget, apart from unauthenticated callers.
    login_checks: Mutex<Quiet>,
    /// The same for peers that gave no list: its own, so that the door's callers cannot use these up.
    asks: Mutex<Quiet>,
    shipping_notes: Mutex<Quiet>,
    hold_notes: Mutex<Quiet>,
    peer_errors: Mutex<Quiet>,
    shippers: HashMap<ValidId, Shipper>,
    /// Presence is off, and the value is the last log number admitted when it was switched off.
    switched_off: Mutex<HashMap<ValidId, u64>>,
    switch_version: AtomicU64,
    /// The peers that did not answer when they were last asked, by name.
    missed: Mutex<HashMap<String, Missed>>,
}

struct Times {
    exchange: Duration,
    bind_again: Duration,
    ask_again: Duration,
    ship_again: Duration,
}

/// A peer that did not answer.
struct Missed {
    why: Miss,
    /// When it was first found so, in milliseconds since the Unix epoch.
    since: u64,
    asked: Instant,
}

#[derive(PartialEq, Eq)]
enum Miss {
    Unreachable,
    Refused,
    UnknownMethod,
    Off,
}

impl Missed {
    fn state(&self) -> PeerState {
        let since = self.since;
        match self.why {
            Miss::Unreachable => PeerState::Unreachable { since },
            Miss::Refused => PeerState::Refused {
                since,
                reason: None,
            },
            Miss::UnknownMethod => PeerState::Refused {
                since,
                reason: Some(Why::UnknownMethod.to_string()),
            },
            Miss::Off => PeerState::Refused {
                since,
                reason: Some(PEER_OFF_THERE.to_owned()),
            },
        }
    }
}

impl Peers {
    /// No federation.
    #[cfg(test)]
    pub(super) fn off() -> Self {
        Self::None
    }

    /// Reads `[federation]` and the key files. Whatever is wrong with them is said in the log and turns
    /// federation off, or the one peer: it never stops the daemon.
    pub(super) fn open(paths: &Paths, limits: &Limits, store: &Store) -> Self {
        let federation = match config::read(paths, |note| eprintln!("atmd: federation: {note}")) {
            Ok(Some(federation)) => federation,
            Ok(None) => return Self::None,
            Err(refused) => {
                eprintln!("atmd: federation is off: {}", refused.detail);
                return Self::Refused(refused.shown);
            }
        };
        for peer in &federation.peers {
            if peer.login.is_none() {
                eprintln!(
                    "atmd: federation: peer '{}': login is not checked (no login configured)",
                    peer.name
                );
            }
        }
        let store_id = store.identity();
        let last = store.last_number();
        let shippers = federation
            .peers
            .iter()
            .map(|peer| {
                (
                    peer.name.clone(),
                    Shipper::open(
                        paths.peer_cursor(&peer.name),
                        &peer.name,
                        store_id.as_ref(),
                        last,
                    ),
                )
            })
            .collect();
        let switched_off = federation
            .peers
            .iter()
            .map(|p| &p.name)
            .chain(federation.off.iter().map(|p| &p.name))
            .filter(|name| marker_present(paths, name))
            .map(|name| (name.clone(), last))
            .collect();
        Self::On(Arc::new(Live {
            federation,
            shippers,
            switched_off: Mutex::new(switched_off),
            switch_version: AtomicU64::default(),
            shipping_notes: Mutex::new(Quiet::shipping()),
            hold_notes: Mutex::new(Quiet::shipping_holds()),
            peer_errors: Mutex::new(Quiet::peer_errors()),
            limits: Times {
                exchange: limits.peer_exchange,
                bind_again: limits.peer_bind_again,
                ask_again: limits.peer_ask_again,
                ship_again: limits.peer_ship_again,
            },
            door: Mutex::new(Door::Closed("it has not started".to_owned())),
            refusals: Refusals::default(),
            calls: Mutex::new(Quiet::calls()),
            login_checks: Mutex::new(Quiet::login_checks()),
            asks: Mutex::new(Quiet::asks()),
            missed: Mutex::default(),
        }))
    }

    /// Whether the owner can still address this peer, independent of its current connection or hold.
    pub(super) fn enabled(&self, name: &str) -> bool {
        matches!(self, Self::On(live) if live.federation.peers.iter().any(|p| p.name.as_str() == name && !live.is_off(&p.name)))
    }

    /// Whether the enabled peer's reach line names this local agent.
    pub(super) fn reaches(&self, peer: &str, agent: &str) -> bool {
        match self {
            Self::On(live) => live.federation.peers.iter().any(|paired| {
                paired.name.as_str() == peer
                    && paired.reach.names(agent)
                    && !live.is_off(&paired.name)
            }),
            Self::None | Self::Refused(_) => false,
        }
    }

    /// The owner (`None`) sees all peers; an agent sees only its reach lines, including off peers.
    pub(super) fn outbound(&self, name: &str, agent: Option<&str>) -> Outbound {
        let Self::On(live) = self else {
            return Outbound::Hidden;
        };
        let sees = |reach: &config::Reach| agent.is_none_or(|id| reach.names(id));
        if let Some(peer) = live
            .federation
            .peers
            .iter()
            .find(|p| p.name.as_str() == name && sees(&p.reach))
        {
            return if live.is_off(&peer.name) {
                Outbound::Off(SWITCHED_OFF.to_owned())
            } else {
                Outbound::Ready(live.shippers.get(&peer.name).and_then(Shipper::held))
            };
        }
        live.federation
            .off
            .iter()
            .find(|p| p.name.as_str() == name && sees(&p.reach))
            .map_or(Outbound::Hidden, |peer| {
                Outbound::Off(live.off_reason(&peer.name, &peer.reason).to_owned())
            })
    }

    /// Only for owner status. This copies current holds, without scanning the log or asking peers.
    pub(super) fn holds(&self) -> BTreeMap<String, PeerHold> {
        let Self::On(live) = self else {
            return BTreeMap::new();
        };
        let off = live.switches();
        live.shippers
            .iter()
            .filter(|(name, _)| !off.contains_key(*name))
            .filter_map(|(name, shipper)| Some((name.to_string(), shipper.held()?)))
            .collect()
    }

    pub(super) fn switch_version(&self) -> u64 {
        match self {
            Self::On(live) => live.switch_version.load(Ordering::Relaxed),
            Self::None | Self::Refused(_) => 0,
        }
    }

    /// Whether a configured reach line names this agent, for its wake-up intro even while switched off.
    pub(super) fn names(&self, agent: &str) -> bool {
        match self {
            Self::On(live) => {
                live.federation
                    .peers
                    .iter()
                    .any(|peer| peer.reach.names(agent))
                    || live
                        .federation
                        .off
                        .iter()
                        .any(|peer| peer.reach.names(agent))
            }
            Self::None | Self::Refused(_) => false,
        }
    }

    /// Starts the shippers and door thread. The door binds only after boot recovery finishes.
    pub(super) fn start(&self, d: &Arc<Daemon>, recovery: Option<Recovery>) -> bool {
        let Self::On(live) = self else {
            return false;
        };
        shipper::start(d, live);
        match door::start(Arc::clone(d), Arc::clone(live), recovery) {
            Ok(()) => true,
            Err(error) => {
                live.set_door(Door::Closed(format!("its thread did not start ({error})")));
                false
            }
        }
    }
}

fn marker_present(paths: &Paths, name: &ValidId) -> bool {
    match fs::symlink_metadata(paths.peer_off(name)) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            eprintln!("atmd: could not read the switch for peer '{name}': {error}");
            true
        }
    }
}

fn remove_marker(path: &Path) -> io::Result<()> {
    let removed = match fs::remove_file(path) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("switch needs a parent directory"))?;
    // Even a retry after an unlink which failed to sync must confirm the on state on disk.
    match fs::File::open(parent) {
        Ok(directory) => directory.sync_all(),
        Err(error) if !removed && error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) fn switch_refused() -> WireError {
    refused("only the owner can switch a peer off or on")
}

pub(super) fn switch(
    d: &Daemon,
    caller: &Caller,
    params: Value,
    off: bool,
) -> Result<PeerSwitchResult, WireError> {
    if !matches!(caller, Caller::Person(name) if d.people().is_owner(name)) {
        return Err(switch_refused());
    }
    let PeerSwitchParams { name } = serde_json::from_value(params).map_err(invalid_params)?;
    let unknown = || not_found(format!("no peer '{name}' is configured"));
    let Peers::On(live) = d.peers() else {
        return Err(unknown());
    };
    if !live.federation.peers.iter().any(|p| p.name == name)
        && !live.federation.off.iter().any(|p| p.name == name)
    {
        return Err(unknown());
    }
    let shipper = live.shippers.get(&name);
    let _switch = shipper.map(|s| s.switch.lock().unwrap_or_else(PoisonError::into_inner));
    let cut = if off {
        None
    } else {
        live.switches().get(&name).copied()
    };
    if let (Some(cut), Some(shipper)) = (cut, shipper) {
        shipper.peer_is_here();
        if !shipper.wait_through(cut) {
            return Err(internal(format!(
                "{name} is still off: could not settle the old queue; retry after fixing the local error; if the shipper failed to start, restart atmd"
            )));
        }
    }
    let path = d.config().paths.peer_off(&name);
    let result = d.router().synchronized(|| {
        let saved = if off {
            crate::fs_atomic::write_private(&path, b"")
        } else {
            remove_marker(&path)
        };
        let durable = saved.is_ok();
        if let Err(error) = saved {
            eprintln!("atmd: peer '{name}' switch durability is uncertain: {error}");
            // A rename or unlink can have happened before its directory sync failed. Close in memory,
            // and for a failed `on` also try to put the marker back for the next restart.
            if !off {
                if let Err(error) = crate::fs_atomic::write_private(&path, b"") {
                    eprintln!("atmd: could not restore the off marker for '{name}': {error}");
                }
            }
        }
        let off = off || !durable;
        let cut = d.store().last_number();
        let mut switches = live.switches();
        let was_off = switches.contains_key(&name);
        if off {
            switches.entry(name.clone()).or_insert(cut);
        } else {
            switches.remove(&name);
        }
        if off != was_off {
            live.switch_version.fetch_add(1, Ordering::Relaxed);
        }
        drop(switches);
        live.missed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(name.as_str());
        if let Some(shipper) = shipper {
            shipper.peer_is_here();
            d.store().changed().bump();
        }
        d.changed().bump();
        let mut waits_ended = true;
        if off {
            // A delivery that already had an outbound permit may still complete before off returns.
            let reason = format!("{name} was switched off; delivery is uncertain");
            if let Err(error) = route::end_peer_waits(d, &name, cut, None, &reason) {
                eprintln!("atmd: peer '{name}' is off, but some waits could not be ended: {error}");
                waits_ended = false;
            }
        }
        PeerSwitchResult {
            off,
            durable,
            waits_ended,
        }
    });
    if let Some(shipper) = shipper.filter(|_| result.off) {
        shipper.finish_exchanges();
    }
    Ok(result)
}

/// `peer.list`: for each paired daemon the caller may see, whether it answered and its agents; and for the
/// owner, this install's door. The owner sees every peer. An agent sees the peers whose `reach` line names
/// it: what a peer may reach here is what may see that peer. A peer nobody may see is not asked.
pub(super) fn list(d: &Daemon, caller: &Caller) -> Result<PeerListResult, WireError> {
    let owner = matches!(caller, Caller::Person(_));
    let live = match d.peers() {
        Peers::On(live) => live,
        Peers::None => return Ok(PeerListResult::default()),
        // The settings are the owner's: an agent is told nothing of what is wrong with them.
        Peers::Refused(why) => {
            return Ok(PeerListResult {
                off: owner.then(|| (*why).to_owned()),
                ..PeerListResult::default()
            })
        }
    };
    let sees = |reach: &config::Reach| match caller {
        Caller::Person(_) => true,
        Caller::Agent(record, _) => reach.names(record.id.as_str()),
    };
    let visible: Vec<&Peer> = (live.federation.peers.iter())
        .filter(|peer| sees(&peer.reach))
        .collect();
    // After the peers that are asked, the ones that are off: in the settings, and nobody to the door.
    let off: Vec<PeerEntry> = (live.federation.off.iter())
        .filter(|peer| sees(&peer.reach))
        .map(|peer| PeerEntry {
            name: peer.name.to_string(),
            queue: None,
            state: PeerState::Off {
                reason: live.off_reason(&peer.name, &peer.reason).to_owned(),
            },
        })
        .collect();
    // All at once: one that does not answer costs its own time, not the others'.
    let states: Vec<PeerState> = thread::scope(|scope| {
        let asking: Vec<_> = visible
            .iter()
            .map(|peer| {
                thread::Builder::new()
                    .name("peer-ask".into())
                    .spawn_scoped(scope, || live.ask(d, peer))
            })
            .collect();
        asking
            .into_iter()
            .zip(&visible)
            .map(
                |(asking, peer)| match asking.map(thread::ScopedJoinHandle::join) {
                    Ok(Ok(state)) => state,
                    // No thread could be started, or it did not come back: ask here.
                    _ => live.ask(d, peer),
                },
            )
            .collect()
    });
    // The door is the owner's, like the settings: its address and why it is closed are told to no agent. An
    // agent that no reach line names is so told what it would be with no section at all.
    let door = owner.then(|| {
        let door = live.door.lock().unwrap_or_else(PoisonError::into_inner);
        let (address, listening, reason) = match &*door {
            Door::Listening(bound) => (bound.to_string(), true, None),
            Door::Closed(why) => (live.federation.listen.to_string(), false, Some(why.clone())),
        };
        PeerDoor {
            address,
            listening,
            reason,
        }
    });
    Ok(PeerListResult {
        off: None,
        door,
        peers: (visible.iter().zip(states))
            .map(|(peer, state)| PeerEntry {
                name: peer.name.to_string(),
                queue: live
                    .shippers
                    .get(&peer.name)
                    .filter(|_| owner)
                    .and_then(|worker| worker.queue(d.store(), &|m| shipper::for_peer(m, peer))),
                state,
            })
            .chain(off)
            .collect(),
    })
}

impl Live {
    fn switches(&self) -> std::sync::MutexGuard<'_, HashMap<ValidId, u64>> {
        self.switched_off
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn is_off(&self, name: &ValidId) -> bool {
        self.switches().contains_key(name)
    }

    /// A payload exchange already admitted under this guard may finish before `off` returns.
    fn permit(
        &self,
        name: &ValidId,
        lane: fn(&Shipper) -> &RwLock<()>,
    ) -> Option<RwLockReadGuard<'_, ()>> {
        if self.is_off(name) {
            return None;
        }
        let guard = lane(self.shippers.get(name)?)
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        (!self.is_off(name)).then_some(guard)
    }

    fn off_reason<'a>(&self, name: &ValidId, otherwise: &'a str) -> &'a str {
        if self.is_off(name) {
            SWITCHED_OFF
        } else {
            otherwise
        }
    }

    fn peer_switched_off(
        &self,
        d: &Daemon,
        name: &ValidId,
        through: u64,
        except: Option<MessageId>,
    ) {
        let reason = format!("{name} has switched this link off");
        if let Err(error) = d
            .router()
            .synchronized(|| route::end_peer_waits(d, name, through, except, &reason))
        {
            note(&self.shipping_notes, || {
                format!("could not end waits for peer '{name}': {error}")
            });
        }
    }

    /// Asks `peer` for its agents, unless it did not answer a moment ago: then it is not asked again yet.
    fn ask(&self, d: &Daemon, peer: &Peer) -> PeerState {
        let Some(_permit) = self.permit(&peer.name, |shipper| &shipper.outbound) else {
            return PeerState::Off {
                reason: SWITCHED_OFF.to_owned(),
            };
        };
        let name = peer.name.as_str();
        let remembered = |missed: &HashMap<String, Missed>| {
            missed
                .get(name)
                // Do not cache a remote off answer: the next call can learn about an `on` immediately.
                .filter(|missed| {
                    missed.why != Miss::Off && missed.asked.elapsed() < self.limits.ask_again
                })
                .map(Missed::state)
        };
        if let Some(state) = remembered(&self.missed.lock().unwrap_or_else(PoisonError::into_inner))
        {
            return state;
        }
        let through = d.store().last_number();
        let outcome = dial::ask(&self.federation.name, peer, self.limits.exchange);
        let why = match outcome {
            Outcome::Answered(rows) => {
                (self.missed.lock().unwrap_or_else(PoisonError::into_inner)).remove(name);
                return PeerState::Answered {
                    agents: (rows.into_iter())
                        .map(|row| PeerAgent {
                            id: row.name,
                            summary: row.summary,
                        })
                        .collect(),
                };
            }
            Outcome::Unreachable => Miss::Unreachable,
            Outcome::Refused(why) => {
                note(&self.asks, || {
                    format!("peer '{name}' was reached and gave no list: {why}")
                });
                match why {
                    Why::UnknownMethod => Miss::UnknownMethod,
                    Why::Off => {
                        self.peer_switched_off(d, &peer.name, through, None);
                        Miss::Off
                    }
                    _ => Miss::Refused,
                }
            }
        };
        let mut missed = self.missed.lock().unwrap_or_else(PoisonError::into_inner);
        // Still as it was found before: since then.
        let since = (missed.get(name))
            .filter(|before| before.why == why)
            .map_or_else(now_ms, |before| before.since);
        let now = Missed {
            why,
            since,
            asked: Instant::now(),
        };
        let state = now.state();
        missed.insert(name.to_owned(), now);
        state
    }

    /// Records whether the door listens, and says so in the log when that changed.
    fn set_door(&self, door: Door) {
        let mut current = self.door.lock().unwrap_or_else(PoisonError::into_inner);
        if *current == door {
            return;
        }
        match &door {
            Door::Listening(bound) => eprintln!("atmd: the peer door listens on {bound}"),
            Door::Closed(why) => {
                let address = self.federation.listen;
                eprintln!("atmd: the peer door is not listening on {address}: {why}");
            }
        }
        *current = door;
    }

    /// Says in the log that the door closed a call, unless this minute's lines for that are used up.
    fn note_refused(&self, line: impl FnOnce() -> String) {
        note(&self.calls, line);
    }

    fn note_login_check(&self, line: impl FnOnce() -> String) {
        note(&self.login_checks, line);
    }
}

/// Says `line` in the log, unless this minute's lines of `quiet` are used up.
fn note(quiet: &Mutex<Quiet>, line: impl FnOnce() -> String) {
    let lines = quiet
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .lines(Instant::now(), line);
    for line in lines {
        eprintln!("atmd: {line}");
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
            peer_ask_again: ASK_AGAIN,
            peer_ship_again: SHIP_AGAIN,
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
            let d = daemon(dir.path());
            let peers = Peers::open(&paths, &limits(), d.store());
            assert!(matches!(peers, Peers::None));
            assert!(!peers.start(&d, None));
        }
    }

    #[test]
    fn a_section_that_is_refused_turns_federation_off() {
        let config = "[federation]\nname = \"north\"\nlisten = \"north.example:7411\"\n";
        let (dir, paths) = config::tests::home(config);
        let d = daemon(dir.path());
        let peers = Peers::open(&paths, &limits(), d.store());
        assert!(matches!(
            peers,
            Peers::Refused("listen and address must each be an IP address and a port")
        ));
        assert!(!peers.start(&d, None));
    }

    #[test]
    fn a_section_that_reads_is_on_with_the_peers_whose_keys_could_be_used() {
        let config = "[federation]\nname = \"north\"\nlisten = \"127.0.0.1:7411\"\n\n\
                      [[federation.peer]]\nname = \"south\"\naddress = \"127.0.0.1:7412\"\nreach = \"all\"\n\n\
                      [[federation.peer]]\nname = \"east\"\naddress = \"127.0.0.1:7413\"\nreach = []\n";
        let (dir, paths) = config::tests::home(config);
        config::tests::key(&paths, "south", 1);
        let d = daemon(dir.path());
        let Peers::On(live) = Peers::open(&paths, &limits(), d.store()) else {
            panic!("federation is not on");
        };
        assert_eq!(live.federation.name, "north");
        let names: Vec<&str> = (live.federation.peers.iter())
            .map(|peer| peer.name.as_str())
            .collect();
        assert_eq!(names, ["south"]);
        // The other is in the settings and off, with why.
        let [east] = live.federation.off.as_slice() else {
            panic!("not one peer off");
        };
        assert_eq!(
            (east.name.as_str(), east.reason.as_str()),
            ("east", "its key file is missing")
        );
        // Not listening until the door has bound its address.
        assert!(matches!(*live.door.lock().unwrap(), Door::Closed(_)));
    }
}
