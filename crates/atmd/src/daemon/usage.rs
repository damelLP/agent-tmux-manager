//! On-demand subscription reads. Only the harness sees the login's credentials.

#[cfg(feature = "agy")]
mod agy;
mod claude;
#[cfg(feature = "codex")]
mod codex;
mod probe;

use super::{harness_kind, seat, Daemon};
use crate::seats::SeatStore;
use atm_claude_adapter::subscription;
use atm_core::{harness::Harness, paths::Paths, seat::SeatConfig};
use atm_protocol::{UsageRow, WireError};
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex, PoisonError},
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

type Snapshot<W = Window> = Result<Vec<W>, String>;
type Entry<W> = Arc<Mutex<Option<(Instant, Snapshot<W>)>>>;

#[derive(Default)]
pub(super) struct Cache {
    claude: LoginCache<subscription::Window>,
    #[cfg(any(feature = "agy", feature = "codex"))]
    other: LoginCache<Window>,
    #[cfg(test)]
    pub(super) claude_program: Option<PathBuf>,
}

struct LoginCache<W>(Mutex<HashMap<(&'static str, PathBuf), Entry<W>>>);

impl<W> Default for LoginCache<W> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<W: Clone> LoginCache<W> {
    fn read(
        &self,
        provider: &'static str,
        login: &Path,
        observed: Option<Instant>,
        probe: impl FnOnce() -> Snapshot<W>,
    ) -> Snapshot<W> {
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
            // A pre-refusal result cannot tell us which window just filled. This also
            // excludes earlier probe errors, which might no longer be reproducible.
            if at.elapsed() < CACHE_FOR && observed.is_none_or(|t| *at >= t) {
                return result.clone();
            }
        }
        // The waiter may already have fallen back while this thread was queued. Don't
        // start a doomed second probe, and don't cache a failure we didn't observe.
        if observed.is_some_and(|t| t.elapsed() >= probe::TIMEOUT) {
            return Err("usage probe timed out".into());
        }
        let result = probe();
        // Timestamp completion so a refusal observed while this probe was in flight
        // will reuse its result without starting another one.
        *entry = Some((Instant::now(), result.clone()));
        result
    }
}

impl Cache {
    #[cfg(test)]
    pub(super) fn seed_claude(&self, login: &Path, response: &serde_json::Value) {
        let _ = self
            .claude
            .read("claude", login, None, || subscription::decode(response));
    }

    #[cfg(test)]
    pub(super) fn wait_for_claude_probe(&self, login: &Path) {
        let entry = self
            .claude
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&("claude", login.to_owned()))
            .cloned();
        // The per-login mutex covers Probe::drop (including the child wait). Any worker
        // that hasn't got this far when the refusal budget expires will skip the probe.
        if let Some(entry) = entry {
            drop(entry.lock().unwrap_or_else(PoisonError::into_inner));
        }
    }

    fn claude(
        &self,
        login: &Path,
        cwd: &Path,
        observed: Option<Instant>,
    ) -> Snapshot<subscription::Window> {
        let program = Path::new(claude::PROGRAM);
        #[cfg(test)]
        let program = self.claude_program.as_deref().unwrap_or(program);
        self.claude.read("claude", login, observed, || {
            let deadline = observed.unwrap_or_else(Instant::now) + probe::TIMEOUT;
            claude::read(program, login, cwd, deadline)
        })
    }
}

/// A confirmed full model window, whose reset may itself be absent.
pub(super) fn full_model_reset(
    d: &Arc<Daemon>,
    login: &Path,
    model: &str,
    observed_at: Instant,
    now: u64,
) -> Option<Option<u64>> {
    let d = Arc::clone(d);
    let login = login.to_owned();
    let (tx, rx) = mpsc::channel();
    // Cap this worker's wait even if an earlier usage request holds the login's cache
    // lock. Only refusals asking for evidence wait; unrelated workers use no such lock.
    thread::Builder::new()
        .spawn(move || {
            let _ = tx.send(
                d.usage
                    .claude(&login, &d.config().paths.run(), Some(observed_at)),
            );
        })
        .ok()?;
    let windows = rx
        .recv_timeout(probe::TIMEOUT.saturating_sub(observed_at.elapsed()))
        .ok()?
        .ok()?;
    let window = subscription::full_model_window(&windows, model, now)?;
    Some(
        window
            .resets_at
            .and_then(|s| u64::try_from(s).ok()?.checked_mul(1000)),
    )
}

/// Install-wide usage. The dispatchers must check the caller's authority before calling this.
pub(super) fn report(daemon: &Daemon) -> Result<Vec<UsageRow>, WireError> {
    let config = daemon.config();
    let home = &config.host_home;
    let seats = SeatStore::new(config.paths.clone());
    let names = seats.list_names().map_err(seat::seat_error)?;
    // A broken or concurrently removed seat must not hide the other logins.
    let seats: Vec<_> = names
        .iter()
        .filter_map(|name| seats.load_config(name).ok())
        .collect();
    let providers = [
        (Harness::Claude, "claude"),
        #[cfg(feature = "codex")]
        (Harness::Codex, "openai"),
        #[cfg(feature = "agy")]
        (Harness::Agy, "gemini"),
    ];
    let cwd = config.paths.run();
    let reports = thread::scope(|scope| {
        let jobs: Vec<_> = providers
            .into_iter()
            .flat_map(|(harness, provider)| {
                logins(harness, &seats, home, &config.paths)
                    .into_iter()
                    .map(move |login| (harness, provider, login))
            })
            .map(|(harness, provider, login)| {
                let display = login.strip_prefix(home).map(|rel| Path::new("~").join(rel));
                let display = display
                    .as_deref()
                    .unwrap_or(&login)
                    .to_string_lossy()
                    .into_owned();
                let cwd = &cwd;
                let job = thread::Builder::new().spawn_scoped(scope, move || {
                    let cache = &daemon.usage;
                    match harness {
                        Harness::Claude => cache.claude(&login, cwd, None).map(|windows| {
                            windows
                                .into_iter()
                                .map(|w| Window {
                                    name: w.name,
                                    used_percent: w.used_percent,
                                    resets_at: w.resets_at,
                                    binding: w.binding,
                                })
                                .collect()
                        }),
                        #[cfg(feature = "codex")]
                        Harness::Codex => cache
                            .other
                            .read(provider, &login, None, || codex::read(&login, cwd)),
                        #[cfg(feature = "agy")]
                        Harness::Agy => cache
                            .other
                            .read(provider, &login, None, || agy::read(&login, cwd)),
                        Harness::Pi | Harness::Freehand => Ok(Vec::new()),
                        #[cfg(not(all(feature = "agy", feature = "codex")))]
                        _ => Ok(Vec::new()),
                    }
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
    #[cfg(feature = "agy")]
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
    fn refusal_shares_a_usage_probe_in_flight_when_observed() {
        for outcome in [Ok(vec![100]), Err("unavailable".into())] {
            let cache = LoginCache::<u8>::default();
            let login = Path::new("/a");
            let (started_tx, started_rx) = mpsc::channel();
            let (finish_tx, finish_rx) = mpsc::channel();
            let cache = &cache;
            thread::scope(|scope| {
                let result = outcome.clone();
                let other = scope.spawn(move || {
                    cache.read("claude", login, None, || {
                        started_tx.send(()).unwrap();
                        finish_rx.recv().unwrap();
                        result
                    })
                });
                started_rx.recv().unwrap();
                // The probe started before the refusal, but its result was not yet known.
                let observed = Instant::now();
                let refusal = scope.spawn(move || {
                    cache.read("claude", login, Some(observed), || panic!("probe again"))
                });
                finish_tx.send(()).unwrap();
                assert_eq!(other.join().unwrap(), outcome);
                assert_eq!(refusal.join().unwrap(), outcome);
            });
        }
    }

    #[test]
    fn an_expired_refusal_lookup_does_not_start_a_probe() {
        let cache = LoginCache::<u8>::default();
        let observed = Instant::now() - probe::TIMEOUT;
        let result = cache.read("claude", Path::new("/a"), Some(observed), || {
            panic!("probe started after the worker stopped waiting")
        });
        assert!(result.is_err());
        // Only actual probe results should be cached.
        assert_eq!(
            cache.read("claude", Path::new("/a"), None, || Ok(vec![100])),
            Ok(vec![100])
        );
    }

    #[test]
    fn caches_successes_and_failures_per_login_until_stale() {
        let cache = LoginCache::<Window>::default();
        let a = Path::new("/a");
        let b = Path::new("/b");
        assert!(cache.read("claude", a, None, || Ok(vec![])).is_ok());
        assert!(cache.read("claude", b, None, || Err("no".into())).is_err());
        assert!(cache
            .read("claude", a, None, || panic!("should use cached success"))
            .is_ok());
        assert!(cache
            .read("claude", b, None, || panic!("should use cached error"))
            .is_err());
        let entry = cache.0.lock().unwrap()[&("claude", a.to_owned())].clone();
        entry.lock().unwrap().as_mut().unwrap().0 -= CACHE_FOR;
        assert!(cache
            .read("claude", a, None, || Err("expired".into()))
            .is_err());
    }
}
