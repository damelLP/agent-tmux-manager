//! Subscription availability is shared by login folder, or by (login, model). A transition belongs to a seat generation.
use super::{harness_kind, internal, start, stop, Daemon};
use atm_core::{harness::Harness, registry::Record};
use atm_protocol::WireError;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Mark {
    observed: u64,
    until: u64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(from = "SavedMarks")]
struct LoginMarks {
    account: Option<Mark>,
    models: BTreeMap<String, Mark>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SavedMarks {
    Scoped {
        account: Option<Mark>,
        models: BTreeMap<String, Mark>,
    },
    Legacy(Mark),
}

impl From<SavedMarks> for LoginMarks {
    fn from(saved: SavedMarks) -> Self {
        match saved {
            SavedMarks::Scoped { account, models } => Self { account, models },
            SavedMarks::Legacy(mark) => Self {
                account: Some(mark),
                ..Self::default()
            },
        }
    }
}

impl LoginMarks {
    fn until(&self, model: Option<&str>, now: u64) -> Option<u64> {
        self.account
            .iter()
            .chain(model.and_then(|m| self.models.get(m)))
            .map(|mark| mark.until)
            .max()
            .filter(|&until| until > now)
    }
}

pub(super) struct Logins {
    file: PathBuf,
    marks: Mutex<BTreeMap<PathBuf, LoginMarks>>,
}
impl Logins {
    pub fn open(file: PathBuf) -> io::Result<Self> {
        let marks = match fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e),
        };
        Ok(Self {
            file,
            marks: Mutex::new(marks),
        })
    }
    fn lock(&self) -> MutexGuard<'_, BTreeMap<PathBuf, LoginMarks>> {
        // Only a complete, persisted snapshot replaces the in-memory marks.
        self.marks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn mark(
        &self,
        login: &Path,
        model: Option<&str>,
        observed: u64,
        reset: Option<u64>,
    ) -> io::Result<()> {
        let mut marks = self.lock();
        let reset = reset.filter(|&r| r > observed);
        if let Some(old) = marks.get(login).and_then(|m| match model {
            Some(model) => m.models.get(model),
            None => m.account.as_ref(),
        }) {
            if observed <= old.observed
                || (observed < old.until && reset.is_none_or(|r| r <= old.until))
            {
                return Ok(());
            }
        }
        let until = reset.unwrap_or_else(|| observed.saturating_add(3_600_000));
        let mut next = marks.clone();
        let scoped = next.entry(login.into()).or_default();
        let mark = Mark { observed, until };
        if let Some(model) = model {
            scoped.models.insert(model.into(), mark);
        } else {
            scoped.account = Some(mark);
        }
        crate::fs_atomic::write_private(&self.file, &serde_json::to_vec(&next)?)?;
        *marks = next;
        Ok(())
    }
    /// Choose using one snapshot. If none is ready, return the earliest reset among
    /// the candidates (none if all candidates have already failed to start).
    pub fn choose<'a>(
        &self,
        candidates: impl IntoIterator<Item = &'a PathBuf>,
        model: Option<&str>,
        now: u64,
    ) -> Result<&'a PathBuf, Option<u64>> {
        let marks = self.lock();
        let mut earliest: Option<u64> = None;
        for p in candidates {
            let Some(until) = marks.get(p).and_then(|m| m.until(model, now)) else {
                return Ok(p);
            };
            earliest = Some(earliest.map_or(until, |e| e.min(until)));
        }
        Err(earliest)
    }
    pub fn until(&self, path: &Path, model: Option<&str>, now: u64) -> Option<u64> {
        self.lock().get(path)?.until(model, now)
    }

    pub(super) fn known_paths(&self) -> Vec<PathBuf> {
        self.lock().keys().cloned().collect()
    }
}

pub(super) fn login(d: &Daemon, record: &Record) -> Option<PathBuf> {
    if record.unboxed {
        return None;
    }
    record
        .grants
        .active_login
        .clone()
        .or_else(|| record.grants.custom_auth_dir.clone())
        .or_else(|| {
            atm_sandbox::default_auth_dir(
                harness_kind(Harness::parse(&record.harness).ok()?),
                &d.config().host_home,
            )
            .ok()
        })
}

/// The routing endpoint continues accepting mail until the successor worker takes over.
/// We hold the name claim (not the routing gate) through the process change. The source
/// record stays registered between generations so sends and stops still have an address.
pub(super) fn replace(d: &Arc<Daemon>, source: &Record, target: &Path) -> Result<(), WireError> {
    if d.config().isolation.unboxed([source]) {
        return Err(super::refused(
            "login rollover is not available without a sandbox",
        ));
    }
    if d.registry()
        .get(&source.id)
        .map_err(internal)?
        .as_ref()
        .map(|r| r.launcher)
        != Some(source.launcher)
    {
        return Err(super::refused("source generation has changed"));
    }
    if source
        .grants
        .logins
        .as_ref()
        .is_some_and(|list| !list.iter().any(|p| p == target))
        || source.grants.logins.is_none() && login(d, source).as_deref() != Some(target)
    {
        return Err(super::refused("login is not granted to this run"));
    }
    if source.grants.custom_auth_dir.is_some() || source.grants.logins.is_some() {
        let canonical =
            atm_sandbox::check_login_dir(target, &d.config().host_home, &d.config().paths)
                .map_err(super::sandbox_error)?;
        if canonical != target {
            return Err(super::refused("login folder changed since start"));
        }
    }
    crate::launcher::Ticket::revoke(&d.config().paths.agent(&source.id), source.launcher)
        .map_err(internal)?;
    let _ = stop::terminate(source).map_err(internal)?;
    if let Some(report) = super::watch::peek_lock_kill(d, source) {
        let _ = atm_sandbox::clean_scratch(&d.config().paths.scratch(&source.id));
        let _ = crate::seat_runtime::clean_runtime(&d.config().paths.seat_runtime(&source.id));
        d.registry().remove(&source.id).map_err(internal)?;
        super::route::detach(d, &source.id, true);
        let _ = atm_sandbox::clean_scratch(&d.config().paths.image_inbox(&source.id));
        super::watch::notify_lock_kill(d, source, &report);
        super::watch::clear_lock_kill_files(d, &source.id);
        return Err(super::refused(
            "a read-only box lock detached; inspect the replaced file before starting again",
        ));
    }
    super::watch::clear_lock_kill_files(d, &source.id);
    // A new FIFO so bytes left in the old pipe can never reach the new process.
    match fs::remove_file(&source.input) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(internal(e)),
    }
    atm_sandbox::clean_scratch(&d.config().paths.scratch(&source.id)).map_err(internal)?;
    crate::seat_runtime::clean_runtime(&d.config().paths.seat_runtime(&source.id))
        .map_err(internal)?;
    match start::replacement(d, source, target) {
        Ok(()) => Ok(()),
        Err(err) => {
            crate::launcher::Ticket::revoke(&d.config().paths.agent(&source.id), source.launcher)
                .map_err(internal)?;
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn availability_survives_reopen_and_stale_observations_do_not_move_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("limits.json");
        let a = Path::new("/A");
        let limits = Logins::open(path.clone()).unwrap();
        limits.mark(a, None, 1_000, None).unwrap();
        drop(limits);
        let limits = Logins::open(path).unwrap();
        limits.mark(a, None, 1_000, None).unwrap();
        assert_eq!(limits.until(a, None, 3_600_999), Some(3_601_000));
        assert_eq!(limits.until(a, None, 3_601_000), None);
        limits.mark(a, None, 4_000_000, Some(5_000_000)).unwrap();
        limits.mark(a, None, 1_500, Some(8_000_000)).unwrap();
        assert_eq!(limits.until(a, None, 4_000_001), Some(5_000_000));
        // A later positive report of a longer account window is evidence, not a replay.
        limits.mark(a, None, 4_000_001, Some(6_000_000)).unwrap();
        assert_eq!(limits.until(a, None, 5_100_000), Some(6_000_000));
    }

    #[test]
    fn model_marks_survive_reopen_without_affecting_other_models() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("limits.json");
        let [a, b] = [PathBuf::from("/A"), PathBuf::from("/B")];
        let limits = Logins::open(path.clone()).unwrap();
        limits.mark(&a, Some("x"), 1_000, Some(2_000)).unwrap();
        limits.mark(&a, Some("y"), 1_000, None).unwrap();
        drop(limits);
        let limits = Logins::open(path).unwrap();
        assert_eq!(limits.until(&a, None, 1_001), None, "not an account mark");
        assert_eq!(limits.until(&a, Some("y"), 1_001), Some(3_601_000));
        assert_eq!(limits.choose([&a, &b], Some("z"), 1_001), Ok(&a));
        assert_eq!(limits.choose([&a, &b], Some("x"), 1_001), Ok(&b));
        assert_eq!(limits.choose([&a], Some("x"), 1_001), Err(Some(2_000)));
        assert_eq!(limits.choose([&a, &b], Some("x"), 2_000), Ok(&a));
    }

    #[test]
    fn legacy_marks_are_login_wide_and_compose_with_model_marks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("limits.json");
        fs::write(&path, r#"{"/A":{"observed":1000,"until":3000}}"#).unwrap();
        let [a, b] = [PathBuf::from("/A"), PathBuf::from("/B")];
        let limits = Logins::open(path.clone()).unwrap();
        assert_eq!(limits.until(&a, Some("x"), 1_001), Some(3_000));
        limits.mark(&a, Some("x"), 1_001, Some(5_000)).unwrap();
        limits.mark(&b, Some("x"), 1_001, Some(4_000)).unwrap();
        drop(limits);
        let limits = Logins::open(path).unwrap();
        assert_eq!(limits.choose([&a, &b], Some("x"), 3_001), Err(Some(4_000)));
        assert_eq!(limits.choose([&a, &b], Some("y"), 1_001), Ok(&b));
        assert_eq!(limits.choose([&a, &b], Some("y"), 3_000), Ok(&a));
        assert_eq!(limits.choose([&a], Some("x"), 4_000), Err(Some(5_000)));
    }
}
