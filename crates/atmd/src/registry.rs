//! One record file per agent.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::PathBuf;

use atm_core::id::AgentId;
use atm_core::paths::Paths;
use atm_core::registry::Record;

/// The record files under `<root>/agents/`. The disk is the only copy: no cache.
pub struct Registry {
    paths: Paths,
}

impl Registry {
    pub fn new(paths: Paths) -> Registry {
        Registry { paths }
    }

    /// The record for `id`, or `None` when there is none.
    pub fn get(&self, id: &AgentId) -> io::Result<Option<Record>> {
        match fs::read(self.paths.record(id)) {
            Ok(bytes) => {
                let mut record: Record = serde_json::from_slice(&bytes)?;
                // Every sandbox projection includes the work directory. Records predating that projection have no
                // verified bounds; leave their harness unknown, so the record bounds no start and no agent reads
                // its trace.
                if record.grants.writable.is_empty() {
                    record.grants.harness = None;
                } else if record.grants.harness.is_none() {
                    record.grants.harness = atm_core::harness::Harness::parse(&record.harness)
                        .ok()
                        .map(crate::daemon::harness_kind);
                }
                // The environment was on the record before it was among its grants.
                record.grants.env.clone_from(&record.sandbox.env);
                if record.id != *id {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        format!("record id '{}' differs from folder '{id}'", record.id),
                    ));
                }
                Ok(Some(record))
            }
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Writes `record.json.tmp`, syncs it, then renames it over `record.json`, so a reader never sees half a record.
    pub fn put(&self, record: &Record) -> io::Result<()> {
        crate::fs_atomic::write_private(
            &self.paths.record(&record.id),
            &serde_json::to_vec(record)?,
        )
    }

    /// Removes `in` first, then `record.json`, and finally tries to remove the empty folder (best
    /// effort, so an `EACCES` on `agents/` after `record.json` is unlinked cannot abort cleanup or
    /// drop a lock-kill notice). The output file stays; missing entries are Ok.
    pub fn remove(&self, id: &AgentId) -> io::Result<()> {
        for path in [self.paths.input(id), self.paths.record(id)] {
            match fs::remove_file(path) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        let _ = fs::remove_dir(self.paths.agent(id));
        Ok(())
    }

    /// Every record on disk, by folder name. A folder with no `record.json` is not an entry; an unreadable record is
    /// an `Err` naming its file, and an unreadable `agents` folder one naming that folder.
    pub fn all(&self) -> Vec<Result<Record, (PathBuf, io::Error)>> {
        let entries = match fs::read_dir(self.paths.agents()) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Vec::new(),
            Err(e) => return vec![Err((self.paths.agents(), e))],
        };
        let mut names = Vec::new();
        let mut records = Vec::new();
        for entry in entries {
            match entry {
                Ok(entry) => names.push(entry.file_name()),
                Err(err) => records.push(Err((self.paths.agents(), err))),
            }
        }
        names.sort();
        records.extend(names.into_iter().filter_map(|name| {
            let Some(id) = name.to_str().and_then(|s| s.parse::<AgentId>().ok()) else {
                let path = self.paths.agents().join(name).join("record.json");
                return match fs::symlink_metadata(&path) {
                    Err(e)
                        if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
                    {
                        None
                    }
                    Ok(_) => Some(Err((
                        path,
                        io::Error::new(ErrorKind::InvalidData, "invalid agent folder name"),
                    ))),
                    Err(e) => Some(Err((path, e))),
                };
            };
            match self.get(&id) {
                Ok(Some(record)) => Some(Ok(record)),
                Ok(None) => None,
                Err(e) => Some(Err((self.paths.record(&id), e))),
            }
        }));
        records
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atm_core::procid::ProcId;
    use std::path::PathBuf;

    fn agent_id(s: &str) -> AgentId {
        s.parse().unwrap()
    }

    fn record(paths: &Paths, id: &str) -> Record {
        Record {
            id: id.parse().unwrap(),
            harness: "claude".to_string(),
            model: Some("haiku".to_string()),
            effort: None,
            dir: PathBuf::from("/work"),
            wrapper: vec!["/usr/bin/env".to_string(), "K=V".to_string()],
            args: vec!["--verbose".to_string()],
            launcher: ProcId {
                pid: 10,
                start: 100,
            },
            agent: ProcId {
                pid: 11,
                start: 101,
            },
            input: paths.input(&agent_id(id)),
            output: paths.output(&agent_id(id)),
            manage: false,
            sandbox: Default::default(),
            unboxed: false,
            grants: Default::default(),
            seat: None,
            started_by: None,
            skills: Vec::new(),
            mcps: Vec::new(),
        }
    }

    #[test]
    fn put_get_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let reg = Registry::new(paths.clone());
        let rec = record(&paths, "reviewer");
        reg.put(&rec).unwrap();
        assert_eq!(reg.get(&agent_id("reviewer")).unwrap(), Some(rec));
        assert_eq!(reg.get(&agent_id("nobody")).unwrap(), None);
        assert!(!paths
            .agent(&agent_id("reviewer"))
            .join("record.json.tmp")
            .exists());
    }

    #[test]
    fn legacy_grants_use_verified_launch_fields_only() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let reg = Registry::new(paths.clone());
        let mut old = record(&paths, "old");
        old.sandbox.env.insert("TOKEN".into(), "from-launch".into());
        old.grants.writable.push(old.dir.clone());
        let mut json = serde_json::to_value(&old).unwrap();
        json["grants"].as_object_mut().unwrap().remove("harness");
        fs::create_dir_all(paths.agent(&old.id)).unwrap();
        fs::write(paths.record(&old.id), json.to_string()).unwrap();
        let projected = reg.get(&old.id).unwrap().unwrap().grants;
        assert_eq!(projected.harness, Some(atm_sandbox::HarnessKind::Claude));
        assert_eq!(projected.env, old.sandbox.env);

        json.as_object_mut().unwrap().remove("grants");
        fs::write(paths.record(&old.id), json.to_string()).unwrap();
        assert!(reg.get(&old.id).unwrap().unwrap().grants.harness.is_none());
    }

    #[test]
    fn remove_keeps_output() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let reg = Registry::new(paths.clone());
        reg.put(&record(&paths, "r")).unwrap();
        fs::write(paths.input(&agent_id("r")), "").unwrap();
        fs::write(paths.output(&agent_id("r")), "said things").unwrap();
        reg.remove(&agent_id("r")).unwrap();
        assert!(!paths.record(&agent_id("r")).exists());
        assert!(!paths.input(&agent_id("r")).exists());
        assert_eq!(
            fs::read_to_string(paths.output(&agent_id("r"))).unwrap(),
            "said things"
        );
        reg.remove(&agent_id("r")).unwrap();
        assert_eq!(reg.get(&agent_id("r")).unwrap(), None);
    }

    #[test]
    fn remove_drops_an_empty_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let reg = Registry::new(paths.clone());
        reg.put(&record(&paths, "r")).unwrap();
        reg.remove(&agent_id("r")).unwrap();
        assert!(!paths.agent(&agent_id("r")).exists());
        reg.remove(&agent_id("never")).unwrap();
    }

    #[test]
    fn old_record_with_prompt_still_loads() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let reg = Registry::new(paths.clone());
        let rec = record(&paths, "old");
        let mut json = serde_json::to_value(&rec).unwrap();
        json["prompt"] = "hello".into();
        fs::create_dir_all(paths.agent(&agent_id("old"))).unwrap();
        fs::write(paths.record(&agent_id("old")), json.to_string()).unwrap();
        assert_eq!(reg.get(&agent_id("old")).unwrap(), Some(rec));
    }

    #[test]
    fn mismatched_record_id_is_refused_on_get_and_enumeration() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let reg = Registry::new(paths.clone());
        let rec = record(&paths, "listed");
        reg.put(&rec).unwrap();
        let other = record(&paths, "other");
        fs::write(paths.record(&rec.id), serde_json::to_vec(&other).unwrap()).unwrap();
        assert_eq!(reg.get(&rec.id).unwrap_err().kind(), ErrorKind::InvalidData);
        assert!(reg.all()[0].is_err());
    }

    #[test]
    fn malformed_folder_with_a_record_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let reg = Registry::new(paths.clone());
        let dir = paths.agents().join(".bad-id");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("record.json"), "{}").unwrap();
        let (path, err) = reg.all().pop().unwrap().unwrap_err();
        assert_eq!(path, dir.join("record.json"));
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn stray_regular_files_in_agents_dir_are_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let reg = Registry::new(paths.clone());
        fs::create_dir_all(paths.agents()).unwrap();
        fs::write(paths.agents().join(".DS_Store"), b"junk").unwrap();
        fs::write(paths.agents().join("stray"), b"junk").unwrap();
        assert!(reg.all().is_empty());
        assert!(reg.get(&agent_id("stray")).unwrap().is_none());
    }

    #[test]
    fn all_reports_bad_records() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let reg = Registry::new(paths.clone());
        assert!(reg.all().is_empty());
        let good = record(&paths, "good");
        reg.put(&good).unwrap();
        fs::create_dir_all(paths.agent(&agent_id("bad"))).unwrap();
        fs::write(paths.record(&agent_id("bad")), "{").unwrap();
        // A stopped agent's folder keeps only its output: not an entry.
        fs::create_dir_all(paths.agent(&agent_id("gone"))).unwrap();
        fs::write(paths.output(&agent_id("gone")), "").unwrap();
        let all = reg.all();
        assert_eq!(all.len(), 2);
        let oks: Vec<_> = all.iter().filter_map(|r| r.as_ref().ok()).collect();
        let errs: Vec<_> = all.iter().filter_map(|r| r.as_ref().err()).collect();
        assert_eq!(oks, vec![&good]);
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].0, paths.record(&agent_id("bad")));
    }

    #[test]
    fn remove_preserves_record_when_input_unlink_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let reg = Registry::new(paths.clone());
        let rec = record(&paths, "stuck");
        reg.put(&rec).unwrap();
        // A directory at `in` causes `remove_file(in)` to fail on every uid (including root).
        fs::create_dir_all(paths.input(&rec.id).join("occupied")).unwrap();

        assert!(reg.remove(&rec.id).is_err());
        assert!(
            paths.record(&rec.id).is_file(),
            "record.json must stay intact when removing `in` fails"
        );
    }

    #[test]
    fn remove_succeeds_when_empty_agent_dir_rmdir_is_denied() {
        use std::os::unix::fs::PermissionsExt;

        struct RestoreMode(std::path::PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let reg = Registry::new(paths.clone());
        let rec = record(&paths, "locked-parent");
        reg.put(&rec).unwrap();
        fs::write(paths.input(&rec.id), "").unwrap();

        let agents_dir = paths.agents();
        fs::set_permissions(&agents_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let restore = RestoreMode(agents_dir.clone());
        let probe = agents_dir.join(".perm-probe");
        if fs::File::create(&probe).is_ok() {
            let _ = fs::remove_file(&probe);
            drop(restore);
            eprintln!("skipping remove_succeeds_when_empty_agent_dir_rmdir_is_denied: mode 0500 did not block writes");
            return;
        }

        // `agents/` is 0500 while `agents/<id>/` is writable: unlinking `in` and `record.json`
        // succeeds, and best-effort `rmdir(agents/<id>)` must not turn that into an error.
        reg.remove(&rec.id).unwrap();
        assert!(!paths.input(&rec.id).exists());
        assert!(!paths.record(&rec.id).exists());
        assert!(paths.agent(&rec.id).is_dir());
        drop(restore);
    }
}
