//! On-demand subscription reads. Only the harness sees the login's credentials.

mod agy;
mod claude;
mod codex;
mod probe;

use super::{harness_kind, seat, Caller, Daemon};
use crate::seats::SeatStore;
use atm_core::{harness::Harness, paths::Paths, seat::SeatConfig};
use atm_protocol::{UsageRow, WireError};
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

const CACHE_FOR: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
struct Window {
    name: String,
    used_percent: f64,
    resets_at: Option<i64>,
    binding: bool,
}

type Snapshot = Result<Vec<Window>, String>;
type Entry = Arc<Mutex<Option<(Instant, Snapshot)>>>;

#[derive(Default)]
pub(super) struct Cache(Mutex<HashMap<(&'static str, PathBuf), Entry>>);

impl Cache {
    fn read(
        &self,
        provider: &'static str,
        login: &Path,
        probe: impl FnOnce() -> Snapshot,
    ) -> Snapshot {
        let entry = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry((provider, login.to_owned()))
            .or_default()
            .clone();
        // Hold only this login's lock over the read, so simultaneous requests share the same probe.
        let mut entry = entry.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, result)) = &*entry {
            if at.elapsed() < CACHE_FOR {
                return result.clone();
            }
        }
        let result = probe();
        *entry = Some((Instant::now(), result.clone()));
        result
    }
}

pub(super) fn list(daemon: &Daemon, caller: &Caller) -> Result<Vec<UsageRow>, WireError> {
    caller.manager("subscription usage")?;
    let config = daemon.config();
    let home = &config.host_home;
    let seats = SeatStore::new(config.paths.clone());
    let names = seats.list_names().map_err(seat::seat_error)?;
    // A broken or concurrently removed seat must not hide the other logins.
    let seats: Vec<_> = names
        .iter()
        .filter_map(|name| seats.load_config(name).ok())
        .collect();
    type Read = fn(&Path, &Path) -> Snapshot;
    let providers: [(Harness, &str, Read); 3] = [
        (Harness::Claude, "claude", claude::read),
        (Harness::Codex, "openai", codex::read),
        (Harness::Agy, "gemini", agy::read),
    ];
    let cwd = config.paths.run();
    let reports = thread::scope(|scope| {
        let jobs: Vec<_> = providers
            .into_iter()
            .flat_map(|(harness, provider, read)| {
                logins(harness, &seats, home, &config.paths)
                    .into_iter()
                    .map(move |login| (provider, read, login))
            })
            .map(|(provider, read, login)| {
                let display = login.strip_prefix(home).map(|rel| Path::new("~").join(rel));
                let display = display
                    .as_deref()
                    .unwrap_or(&login)
                    .to_string_lossy()
                    .into_owned();
                let cwd = &cwd;
                let job = thread::Builder::new().spawn_scoped(scope, move || {
                    daemon.usage.read(provider, &login, || read(&login, cwd))
                });
                (provider, display, job)
            })
            .collect();
        jobs.into_iter()
            .flat_map(|(provider, login, job)| {
                let snapshot = match job {
                    Ok(job) => job
                        .join()
                        .unwrap_or_else(|_| Err("usage probe failed".into())),
                    Err(e) => Err(format!("cannot start usage probe: {e}")),
                };
                rows(provider, login, snapshot)
            })
            .collect()
    });
    Ok(reports)
}

fn logins(harness: Harness, seats: &[SeatConfig], home: &Path, paths: &Paths) -> BTreeSet<PathBuf> {
    if harness == Harness::Agy {
        // `agy usage` can only read the default login under atmd's HOME.
        return BTreeSet::from([home.join(".gemini/antigravity-cli")]);
    }
    let mut logins: BTreeSet<_> = atm_sandbox::default_auth_dir(harness_kind(harness), home)
        .into_iter()
        .collect();
    for cfg in seats
        .iter()
        .filter(|cfg| cfg.harness.as_deref().unwrap_or("claude") == harness.id())
    {
        for path in cfg
            .sandbox
            .logins
            .iter()
            .flatten()
            .chain(&cfg.sandbox.auth_dir)
        {
            if let Ok(login) = atm_sandbox::check_login_dir(path, home, paths) {
                logins.insert(login);
            }
        }
    }
    logins
}

fn rows(harness: &str, login: String, snapshot: Snapshot) -> Vec<UsageRow> {
    match snapshot {
        Ok(mut windows) => {
            windows.sort_by_key(|w| (w.resets_at.is_none(), w.resets_at));
            windows
                .into_iter()
                .map(|w| UsageRow {
                    harness: harness.into(),
                    login: Some(login.clone()),
                    window: Some(w.name),
                    used_percent: Some(w.used_percent),
                    resets_at: w.resets_at,
                    binding: w.binding,
                    error: None,
                })
                .collect()
        }
        Err(error) => vec![UsageRow {
            harness: harness.into(),
            login: Some(login),
            window: None,
            used_percent: None,
            resets_at: None,
            binding: false,
            error: Some(error),
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caches_successes_and_failures_per_login_until_stale() {
        let cache = Cache::default();
        let a = Path::new("/a");
        let b = Path::new("/b");
        assert!(cache.read("claude", a, || Ok(vec![])).is_ok());
        assert!(cache.read("claude", b, || Err("no".into())).is_err());
        assert!(cache
            .read("claude", a, || panic!("should use cached success"))
            .is_ok());
        assert!(cache
            .read("claude", b, || panic!("should use cached error"))
            .is_err());
        let entry = cache.0.lock().unwrap()[&("claude", a.to_owned())].clone();
        entry.lock().unwrap().as_mut().unwrap().0 -= CACHE_FOR;
        assert!(cache.read("claude", a, || Err("expired".into())).is_err());
    }
}
