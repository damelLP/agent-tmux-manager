//! Daemon configuration, state stores and exclusive per-name claims.
use super::{
    channel::Channels, peer::Peers, people::People, route::Router, schedule::Scheduler, Limits,
    Pulse,
};
use crate::{incident::Stops, registry::Registry, seen::Seen, store::Store};
use atm_core::{id::AgentId, paths::Paths, procid::ProcId, registry::Record};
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
    pub(super) unnoticed_stops: Stops,
    people: People,
    schedules: Arc<Scheduler>,
    channels: Arc<Channels>,
    peers: Peers,
    pub(super) logins: super::rollover::Logins,
    pub(super) usage: super::usage::Cache,
    pub(super) checks: super::schedule_check::RunningChecks,
    pub(super) boot_recovery: super::watch::PendingRecovery,
    busy: Mutex<HashSet<String>>,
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
            channels: Arc::new(Channels::new(
                channel_paths,
                config.host_home.clone(),
                config.bwrap_exe.clone(),
                config.atm_exe.clone(),
            )),
            peers: Peers::open(paths, limits, &store),
            registry: Registry::new(paths.clone()),
            logins: super::rollover::Logins::open(paths.root.join("login-limits.json"))?,
            people: People::open(paths.root.join("people.json"), crate::procid::own_login())?,
            unnoticed_stops: Stops::new(&paths.root),
            config,
            store,
            seen,
            schedules,
            boot_recovery: super::watch::PendingRecovery::default(),
            busy: Mutex::default(),
            seat_tree: Mutex::default(),
            router: Router::default(),
            usage: super::usage::Cache::default(),
            checks: super::schedule_check::RunningChecks::default(),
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
            unnoticed_stops: Stops::new(&paths.root),
            people: People::open(paths.root.join("people.json"), crate::procid::own_login())
                .unwrap(),
            store,
            schedules: Arc::new(schedules),
            channels: Arc::new(Channels::new(
                paths.clone(),
                home.to_path_buf(),
                PathBuf::new(),
                PathBuf::new(),
            )),
            peers: Peers::off(),
            boot_recovery: super::watch::PendingRecovery::default(),
            busy: Mutex::default(),
            seat_tree: Mutex::default(),
            router: Router::default(),
            usage: super::usage::Cache::default(),
            checks: super::schedule_check::RunningChecks::default(),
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

pub(super) enum ExitClaim<'a> {
    Busy,
    Stale,
    Current(Claim<'a>, Box<Record>),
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

    /// A watcher may claim only the generation it watched. Read the one record with the name free
    /// and keep the claim mutex through insertion, so a stop/start cannot replace it in between.
    pub(super) fn claim_exit(&self, id: &AgentId, launcher: ProcId) -> io::Result<ExitClaim<'_>> {
        self.claim_exit_with(id, launcher, || self.registry.get(id))
    }

    fn claim_exit_with(
        &self,
        id: &AgentId,
        launcher: ProcId,
        lookup: impl FnOnce() -> io::Result<Option<Record>>,
    ) -> io::Result<ExitClaim<'_>> {
        let mut busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        if busy.contains(id.as_str()) {
            return Ok(ExitClaim::Busy);
        }
        let Some(record) = lookup()?.filter(|r| r.launcher == launcher) else {
            return Ok(ExitClaim::Stale);
        };
        let id = id.to_string();
        busy.insert(id.clone());
        Ok(ExitClaim::Current(
            Claim { daemon: self, id },
            Box::new(record),
        ))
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::daemon::watch::tests::test_record;
    use std::{fs, sync::TryLockError, time::Duration};

    #[test]
    fn watcher_of_replaced_run_leaves_name_free_for_stop() {
        let dir = tempfile::tempdir().unwrap();
        let tick = Duration::from_secs(60);
        let schedules =
            Scheduler::open(dir.path().join("schedules.json"), tick, tick, tick).unwrap();
        let d = Daemon::for_test(dir.path(), schedules);
        let old = test_record();
        fs::create_dir_all(d.config().paths.agent(&old.id)).unwrap();
        d.registry().put(&old).unwrap();

        let start = d.claim(&old.id).unwrap();
        assert!(matches!(
            d.claim_exit(&old.id, old.launcher).unwrap(),
            ExitClaim::Busy
        ));
        let mut replacement = old.clone();
        replacement.launcher.start += 1; // Same PID does not make it the same run.
        d.registry().put(&replacement).unwrap();
        drop(start);

        // Observe the claim while the old watcher's lookup is still in progress. An observer
        // acting as stop must wait for the mutex, not see the stale watcher as holding the name.
        let mut looked_up = false;
        let watch = d
            .claim_exit_with(&old.id, old.launcher, || {
                looked_up = true;
                assert!(
                    matches!(d.busy.try_lock(), Err(TryLockError::WouldBlock)),
                    "lookup must hold the claim mutex"
                );
                d.registry().get(&old.id)
            })
            .unwrap();
        assert!(looked_up);
        assert!(matches!(watch, ExitClaim::Stale));
        let stop = d.claim(&old.id);
        assert!(stop.is_some());
        drop(stop);
        assert!(matches!(
            d.claim_exit(&old.id, replacement.launcher).unwrap(),
            ExitClaim::Current(..)
        ));
    }
}
