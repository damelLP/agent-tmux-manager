//! Daemon configuration, state stores and exclusive per-name claims.
use super::{
    channel::Channels, peer::Peers, people::People, route::Router, schedule::Scheduler, Limits,
    Pulse,
};
use crate::{registry::Registry, seen::Seen, store::Store};
use atm_core::{id::AgentId, paths::Paths, procid::ProcId};
use std::{
    collections::HashSet,
    io,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

pub(super) struct DaemonConfig {
    pub(super) paths: Paths,
    pub(super) launcher_exe: PathBuf,
    pub(super) atm_exe: PathBuf,
    pub(super) bwrap_exe: PathBuf,
    pub(super) isolation: super::isolation::Isolation,
    pub(super) host_home: PathBuf,
    pub(super) limits: Limits,
}

pub struct Daemon {
    config: DaemonConfig,
    registry: Registry,
    store: Arc<Store>,
    seen: Seen,
    people: People,
    schedules: Arc<Scheduler>,
    channels: Arc<Channels>,
    peers: Peers,
    pub(super) logins: super::rollover::Logins,
    pub(super) usage: super::usage::Cache,
    busy: Mutex<HashSet<String>>,
    lock_killed: Mutex<HashSet<(String, u32, u64)>>,
    seat_tree: Mutex<()>,
    router: Router,
}

impl Daemon {
    pub(super) fn open(config: DaemonConfig) -> io::Result<Self> {
        let paths = &config.paths;
        let store = Arc::new(Store::open(&paths.root)?);
        let seen = Seen::open(paths.root.join("seen.json"), store.last_number())?;
        let limits = &config.limits;
        let schedules = Arc::new(Scheduler::open(
            paths.root.join("schedules.json"),
            limits.repeat_floor,
            limits.retry_gap,
            limits.timeout,
        )?);
        // The bridge runs in a different cwd and needs an absolute state override.
        let mut channel_paths = paths.clone();
        channel_paths.root = std::fs::canonicalize(&paths.root)?;
        Ok(Self {
            channels: Arc::new(Channels::new(channel_paths, config.host_home.clone())),
            peers: Peers::open(paths, limits, &store),
            registry: Registry::new(paths.clone()),
            logins: super::rollover::Logins::open(paths.root.join("login-limits.json"))?,
            people: People::open(paths.root.join("people.json"), crate::procid::own_login())?,
            config,
            store,
            seen,
            schedules,
            busy: Mutex::default(),
            lock_killed: Mutex::default(),
            seat_tree: Mutex::default(),
            router: Router::default(),
            usage: super::usage::Cache::default(),
        })
    }

    /// A daemon at `home` that no request reaches, holding `schedules`.
    #[cfg(test)]
    pub(crate) fn for_test(home: &std::path::Path, schedules: Scheduler) -> Self {
        let paths = Paths::at(home);
        let store = Arc::new(Store::open(&paths.root).unwrap());
        Self {
            registry: Registry::new(paths.clone()),
            logins: super::rollover::Logins::open(paths.root.join("login-limits.json")).unwrap(),
            seen: Seen::open(paths.root.join("seen.json"), store.last_number()).unwrap(),
            people: People::open(paths.root.join("people.json"), crate::procid::own_login())
                .unwrap(),
            store,
            schedules: Arc::new(schedules),
            channels: Arc::new(Channels::new(paths.clone(), home.to_path_buf())),
            peers: Peers::off(),
            busy: Mutex::default(),
            lock_killed: Mutex::default(),
            seat_tree: Mutex::default(),
            router: Router::default(),
            usage: super::usage::Cache::default(),
            config: DaemonConfig {
                paths,
                launcher_exe: PathBuf::new(),
                atm_exe: PathBuf::new(),
                bwrap_exe: PathBuf::new(),
                isolation: super::isolation::Isolation::default(),
                host_home: PathBuf::new(),
                limits: Limits {
                    timeout: atm_core::limits::BLOCKER_TIMEOUT,
                    wait_limit: atm_core::limits::WAIT_LIMIT,
                    follow_write: super::FOLLOW_WRITE,
                    repeat_floor: atm_core::limits::REPEAT_FLOOR,
                    retry_gap: atm_core::limits::RETRY_GAP,
                    peer_exchange: super::peer::EXCHANGE,
                    peer_bind_again: super::peer::BIND_AGAIN,
                    peer_ask_again: super::peer::ASK_AGAIN,
                    peer_ship_again: super::peer::SHIP_AGAIN,
                },
            },
        }
    }

    pub(super) fn note_lock_killed(&self, id: &AgentId, launcher: ProcId) {
        self.lock_killed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((id.to_string(), launcher.pid, launcher.start));
    }

    pub(super) fn take_lock_killed(&self, id: &AgentId, launcher: ProcId) -> bool {
        self.lock_killed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(id.to_string(), launcher.pid, launcher.start))
    }

    pub(super) fn config(&self) -> &DaemonConfig {
        &self.config
    }

    pub(super) fn registry(&self) -> &Registry {
        &self.registry
    }
    pub(super) fn store(&self) -> &Arc<Store> {
        &self.store
    }
    pub(super) fn seen(&self) -> &Seen {
        &self.seen
    }
    pub(super) fn people(&self) -> &People {
        &self.people
    }
    pub(super) fn schedules(&self) -> &Arc<Scheduler> {
        &self.schedules
    }
    pub(super) fn channels(&self) -> &Arc<Channels> {
        &self.channels
    }
    pub(super) fn peers(&self) -> &Peers {
        &self.peers
    }
    pub(super) fn router(&self) -> &Router {
        &self.router
    }
    pub(super) fn changed(&self) -> Arc<Pulse> {
        self.store.changed()
    }

    /// Keeps a lead-chain check coherent with seat config changes made through the daemon.
    /// Acquire after any per-name claim, and before the schedule diary lock.
    pub(super) fn lock_seat_tree(&self) -> MutexGuard<'_, ()> {
        self.seat_tree
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Holds one id busy until the request finishes.
pub struct Claim<'a> {
    daemon: &'a Daemon,
    id: String,
}

impl Daemon {
    /// A startup or stop may be in progress even when no record or worker is visible yet.
    pub(super) fn is_busy(&self, id: &str) -> bool {
        self.busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(id)
    }

    /// Holds `id` busy, unless it already is. A panic elsewhere while the set was held cannot leave it half-changed
    /// (one insert or remove), so a poisoned lock is used as it is.
    pub fn claim(&self, id: &str) -> Option<Claim<'_>> {
        let id = id.to_owned();
        let mut busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        if busy.insert(id.clone()) {
            Some(Claim { daemon: self, id })
        } else {
            None
        }
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut busy = self
            .daemon
            .busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        busy.remove(&self.id);
    }
}
