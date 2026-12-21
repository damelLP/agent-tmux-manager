//! Prepare, create and start seats off the drawing thread.

use super::feed::Update;
use super::seat_edit;
use super::text::{clean, fit};
use super::tmux::{Launch, Tmux};
use crate::client::{self, CallError};
use atm_core::id::{AgentId, SeatName};
use atm_core::paths::Paths;
use atm_core::seat::{SeatConfig, SeatView};
use atm_protocol::{code, AgentStatus, HistoryLine, SeatNewParams, StatusLine};
use serde_json::{json, Value};
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

const SEAT_WAIT: Duration = Duration::from_secs(10);
const START_WAIT: Duration = Duration::from_secs(15);

const QUICK_RESPONSIBILITIES: &str = "A quick chat with the owner: answer what is asked, briefly. You run in a box: you can read the system's
files (such as /etc and /var/log) and write only in your own folder. You cannot see the owner's home folder,
running processes or services. When a question needs one of those, say so and say what the owner could paste.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub selected: AgentStatus,
    /// The head and drawn title of the section the new agent will join.
    pub section: Option<(AgentId, String)>,
    pub new_section: bool,
}

impl Source {
    pub fn title(&self) -> String {
        let prompt = self.prompt(usize::MAX);
        prompt.strip_suffix(": ").unwrap_or(&prompt).to_owned()
    }

    pub fn prompt(&self, room: usize) -> String {
        if self.new_section {
            fit("new section: ", room)
        } else if let Some((_, title)) = &self.section {
            let title = fit(title, room.saturating_sub("new agent in : ".len()));
            fit(&format!("new agent in {title}: "), room)
        } else {
            fit("new agent: ", room)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub name: SeatName,
    pub config: SeatConfig,
    pub responsibilities: String,
    pub section_title: Option<String>,
    pub start_dir: PathBuf,
}

impl Proposal {
    fn from_source(name: SeatName, source: Source, seat: Option<SeatView>) -> Result<Self, String> {
        let Source {
            selected,
            section,
            new_section,
        } = source;
        let start_dir = selected
            .dir
            .clone()
            .map_or_else(std::env::current_dir, Ok)
            .map_err(|e| format!("cannot find a folder for the new agent: {e}"))?;
        let mut config = match seat {
            Some(seat) => SeatConfig {
                harness: seat.harness,
                model: seat.model,
                effort: seat.effort,
                dir: seat.dir,
                sandbox: atm_core::sandbox::SandboxConfig {
                    logins: seat.sandbox.logins,
                    ..Default::default()
                },
                ..Default::default()
            },
            None => SeatConfig {
                harness: Some(selected.harness),
                model: selected.model,
                dir: selected.dir,
                ..Default::default()
            },
        };
        // A root is a new section; only an ordinary new agent joins an existing one.
        let section = section.filter(|_| !new_section);
        let section_title = section.map(|(head, title)| {
            config.lead = Some(head);
            title
        });
        config.manage = new_section;
        config.dir.get_or_insert_with(|| start_dir.clone());
        Ok(Self {
            name,
            config,
            responsibilities: String::new(),
            section_title,
            start_dir,
        })
    }

    pub fn details(&self) -> Vec<String> {
        let config = &self.config;
        let placement = if config.manage {
            "a new section, may manage".into()
        } else if let Some(section) = &self.section_title {
            format!("in {section}")
        } else {
            "no section".into()
        };
        let mut rows = vec![
            format!("{} · {placement}", self.name),
            format!("harness: {}", config.harness.as_deref().unwrap_or("claude")),
            format!("model: {}", config.model.as_deref().unwrap_or("default")),
        ];
        if let Some(effort) = &config.effort {
            rows.push(format!("effort: {effort}"));
        }
        let folder = config.dir.as_deref().unwrap_or(&self.start_dir);
        rows.push(format!("folder: {}", folder.display()));
        rows.into_iter().map(|line| clean(&line)).collect()
    }
}

pub fn load(
    socket: PathBuf,
    request: u64,
    name: SeatName,
    source: Source,
    tx: Sender<Update>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("seat defaults".into())
        .spawn(move || {
            let reply = defaults(&socket, name, source).map(Box::new);
            let _ = tx.send(Update::SeatDefaults(request, reply));
        })
        .map(drop)
}

fn defaults(socket: &Path, name: SeatName, source: Source) -> Result<Proposal, String> {
    let seat = match client::call(
        socket,
        "seat.show",
        json!({"name": source.selected.id}),
        SEAT_WAIT,
    ) {
        Ok(reply) => Some(
            serde_json::from_value::<SeatView>(reply)
                .map_err(|e| format!("cannot read atmd's seat reply: {e}"))?,
        ),
        Err(CallError::Daemon(e)) if e.code == code::NOT_FOUND => None,
        Err(e) => return Err(format!("cannot read seat defaults: {e}")),
    };
    Proposal::from_source(name, source, seat)
}

pub fn create(
    paths: Paths,
    socket: PathBuf,
    mut proposal: Proposal,
    editor: Option<(Tmux, Launch)>,
    tx: Sender<Update>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("create seat".into())
        .spawn(move || {
            let result = (|| {
                if let Some((tmux, launch)) = editor {
                    let Some(config) = seat_edit::new_config(
                        &paths,
                        &proposal.name,
                        &proposal.config,
                        &tmux,
                        &launch,
                    )?
                    else {
                        return Ok(None);
                    };
                    proposal.config = config;
                }
                install(proposal, |method, params, wait| {
                    client::call(&socket, method, params, wait)
                })
                .map(Some)
                .map_err(|e| e.to_string())
            })();
            let _ = tx.send(Update::SeatCreated(result));
        })
        .map(drop)
}

pub fn create_quick(
    socket: PathBuf,
    home: Option<PathBuf>,
    running: Vec<String>,
    tx: Sender<Update>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("quick chat".into())
        .spawn(move || {
            let _ = tx.send(Update::SeatCreated(
                quick(&socket, home.as_deref(), Some(running)).map(Some),
            ));
        })
        .map(drop)
}

pub fn quick(
    socket: &Path,
    home: Option<&Path>,
    running: Option<Vec<String>>,
) -> Result<SeatName, String> {
    quick_with(home, running, |method, params, wait| {
        client::call(socket, method, params, wait)
    })
}

fn quick_with(
    home: Option<&Path>,
    running: Option<Vec<String>>,
    mut call: impl FnMut(&str, Value, Duration) -> Result<Value, CallError>,
) -> Result<SeatName, String> {
    let base = home.ok_or("no home folder")?.join("atm-quick");
    match private_folder(&base) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(&base).map_err(|e| format!("atm-quick: {e}"))?;
            if !metadata.is_dir() {
                return Err("atm-quick not a folder".into());
            }
        }
        Err(e) => return Err(format!("atm-quick: {e}")),
    }
    // The drawing part already has a status snapshot; the shell command does not.
    let mut running = match running {
        Some(ids) => ids,
        None => running_agents(&mut call)?,
    };
    for number in 1..=u64::MAX {
        let name: SeatName = format!("quick-{number}")
            .parse()
            .map_err(|_| "invalid quick chat name")?;
        let is_running = |ids: &[String]| ids.iter().any(|id| id == name.as_str());
        if is_running(&running)
            || seat_exists(&name, &mut call).map_err(|e| format!("{name}: {e}"))?
        {
            continue;
        }
        let dir = base.join(&name);
        match fs::symlink_metadata(&dir) {
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(format!("{name} folder: {e}")),
        }
        let history_error = |why| format!("{name} history: {why}");
        let history = call("history", json!({"with": [name], "last": 1}), SEAT_WAIT)
            .map_err(|e| history_error(e.to_string()))?;
        match serde_json::from_value::<HistoryLine>(history)
            .map_err(|e| history_error(e.to_string()))?
        {
            HistoryLine::Message(_) => continue,
            HistoryLine::End(true) => (),
            HistoryLine::End(false) => return Err(history_error("incomplete reply".into())),
        }
        // mkdir is the reservation: two quick chats can both see the same unused name above.
        match private_folder(&dir) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{name} folder: {e}")),
        }
        let proposal = Proposal {
            name: name.clone(),
            config: SeatConfig {
                summary: "Quick chat".into(),
                dir: Some(dir.clone()),
                ..Default::default()
            },
            responsibilities: QUICK_RESPONSIBILITIES.into(),
            section_title: None,
            start_dir: dir.clone(),
        };
        match install(proposal, &mut call) {
            Err(InstallError::New(CallError::Daemon(e))) => {
                // Refused before start. Never remove someone else's work, even if it arrived mid-request.
                let _ = fs::remove_dir(&dir);
                // Conflicts can also mean that the name is busy, without anything claiming it yet.
                if e.code == code::CONFLICT {
                    if matches!(seat_exists(&name, &mut call), Ok(true)) {
                        continue;
                    }
                    if let Ok(ids) = running_agents(&mut call) {
                        running = ids;
                        if is_running(&running) {
                            continue;
                        }
                    }
                }
                return Err(e.message);
            }
            // A lost reply does not prove seat.new failed. Keep the folder in that case, and after start failure.
            result => return result.map_err(|e| e.to_string()),
        }
    }
    Err("no free quick chat name".into())
}

fn seat_exists(
    name: &SeatName,
    mut call: impl FnMut(&str, Value, Duration) -> Result<Value, CallError>,
) -> Result<bool, CallError> {
    match call("seat.show", json!({"name": name}), SEAT_WAIT) {
        Ok(_) => Ok(true),
        Err(CallError::Daemon(e)) if e.code == code::NOT_FOUND => Ok(false),
        Err(e) => Err(e),
    }
}

fn running_agents(
    mut call: impl FnMut(&str, Value, Duration) -> Result<Value, CallError>,
) -> Result<Vec<String>, String> {
    let reply = call("status", json!({}), SEAT_WAIT)
        .map_err(|e| format!("cannot read running agents: {e}"))?;
    let status: StatusLine = serde_json::from_value(reply)
        .map_err(|e| format!("cannot read atmd's status reply: {e}"))?;
    Ok(status.agents.into_iter().map(|agent| agent.id).collect())
}

fn private_folder(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(dir)
}

#[derive(Debug, thiserror::Error)]
enum InstallError {
    #[error(transparent)]
    New(CallError),
    #[error("{0}")]
    Other(String),
}

// Send fields rather than installing the file directly: atmd validates and owns the seat store.
fn install(
    proposal: Proposal,
    mut call: impl FnMut(&str, Value, Duration) -> Result<Value, CallError>,
) -> Result<SeatName, InstallError> {
    let Proposal {
        name,
        config,
        responsibilities,
        start_dir,
        ..
    } = proposal;
    let SeatConfig {
        summary,
        lead,
        section,
        voice,
        harness,
        model,
        effort,
        dir,
        skills,
        mcps,
        manage,
        sandbox,
    } = config;
    let new = SeatNewParams {
        name: name.clone(),
        summary,
        lead,
        voice,
        responsibilities,
        soul: None,
        harness,
        model,
        effort,
        dir,
        skills,
        mcps,
        manage,
        sandbox,
    };
    let params = serde_json::to_value(new)
        .map_err(|e| InstallError::Other(format!("cannot send seat defaults: {e}")))?;
    call("seat.new", params, SEAT_WAIT).map_err(InstallError::New)?;
    let not_started =
        |why: &str| InstallError::Other(format!("seat made but not started: {name}: {why}"));
    // A section name is not a seat.new field, but the editor can add one.
    if let Some(section) = section {
        call(
            "seat.update",
            json!({"name": name, "section": section}),
            SEAT_WAIT,
        )
        .map_err(|e| not_started(&e.to_string()))?;
    }
    match call(
        "start",
        json!({"seat": name, "dir": start_dir, "dir_explicit": false}),
        START_WAIT,
    ) {
        Ok(_) => Ok(name),
        Err(CallError::Daemon(e)) => Err(not_started(&e.message)),
        Err(e) => Err(InstallError::Other(format!(
            "seat made; start not confirmed: {name}: {e}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::fixtures::{message, status};
    use atm_protocol::{WireError, Work};
    use std::os::unix::fs::PermissionsExt;

    fn refused(code: &str, message: &str) -> CallError {
        CallError::Daemon(WireError::new(code, message))
    }

    fn vacant(method: &str) -> Result<serde_json::Value, CallError> {
        match method {
            "seat.show" => Err(refused(code::NOT_FOUND, "no such seat")),
            "history" => Ok(json!({"end": true})),
            _ => panic!("unexpected request: {method}"),
        }
    }

    #[test]
    fn quick_skips_a_seat_a_folder_a_conversation_and_a_running_agent() {
        let home = tempfile::tempdir().unwrap();
        let base = home.path().join("atm-quick");
        fs::create_dir_all(base.join("quick-2")).unwrap();
        let mut checked = Vec::new();
        let running = Some(vec!["quick-4".into()]);
        let name = quick_with(
            Some(home.path()),
            running,
            |method, params, _| match method {
                "seat.show" => {
                    checked.push(params["name"].as_str().unwrap().to_owned());
                    if params["name"] == "quick-1" {
                        Ok(json!({"name": "quick-1"}))
                    } else {
                        vacant(method)
                    }
                }
                "history" if params["with"] == json!(["quick-3"]) => {
                    Ok(json!({"message": message("m1", "quick-3", "@me", "old chat")}))
                }
                "history" => vacant(method),
                "seat.new" => {
                    assert_eq!(params["name"], "quick-5");
                    Ok(json!({}))
                }
                "start" => Ok(json!({})),
                _ => panic!("unexpected request: {method}"),
            },
        )
        .unwrap();
        assert_eq!(name.as_str(), "quick-5");
        assert_eq!(checked, ["quick-1", "quick-2", "quick-3", "quick-5"]);
        assert!(!base.join("quick-1").exists());
        assert!(!base.join("quick-3").exists());
        assert!(!base.join("quick-4").exists());
    }

    #[test]
    fn quick_does_not_copy_defaults_and_reserves_a_private_empty_folder() {
        let home = tempfile::tempdir().unwrap();
        let base = home.path().join("atm-quick");
        let dir = base.join("quick-1");
        let name = quick_with(Some(home.path()), Some(Vec::new()), |method, params, _| match method {
            "history" => {
                assert_eq!(params, json!({"with": ["quick-1"], "last": 1}));
                vacant(method)
            }
            "seat.new" => {
                assert_eq!(
                    params,
                    serde_json::to_value(SeatNewParams {
                        name: "quick-1".parse().unwrap(),
                        summary: "Quick chat".into(),
                        lead: None,
                        voice: None,
                        responsibilities: "A quick chat with the owner: answer what is asked, briefly. You run in a box: you can read the system's\nfiles (such as /etc and /var/log) and write only in your own folder. You cannot see the owner's home folder,\nrunning processes or services. When a question needs one of those, say so and say what the owner could paste.".into(),
                        soul: None,
                        harness: None,
                        model: None,
                        effort: None,
                        dir: Some(dir.clone()),
                        skills: vec![],
                        mcps: vec![],
                        manage: false,
                        sandbox: Default::default(),
                    }).unwrap()
                );
                for folder in [&base, &dir] {
                    assert_eq!(fs::metadata(folder).unwrap().permissions().mode() & 0o777, 0o700);
                }
                assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
                Ok(json!({}))
            }
            "start" => {
                assert_eq!(params, json!({"seat": "quick-1", "dir": dir, "dir_explicit": false}));
                Ok(json!({}))
            }
            _ => vacant(method),
        })
        .unwrap();
        assert_eq!(name.as_str(), "quick-1");
    }

    #[test]
    fn quick_verifies_an_occupied_name_instead_of_reading_conflict_text() {
        for occupied in ["seat", "agent", "neither"] {
            let home = tempfile::tempdir().unwrap();
            let mut conflicted = false;
            let mut status_read = false;
            // If the name is available, even the old, familiar wording does not prove a collision.
            let conflict = if occupied == "neither" {
                "seat 'quick-1' already exists"
            } else {
                "test conflict with opaque wording"
            };
            let result =
                quick_with(
                    Some(home.path()),
                    Some(Vec::new()),
                    |method, params, _| match method {
                        "seat.show"
                            if params["name"] == "quick-1" && conflicted && occupied == "seat" =>
                        {
                            Ok(json!({"name": "quick-1"}))
                        }
                        "status" => {
                            assert!(conflicted, "the part already has a status snapshot");
                            assert!(!status_read);
                            status_read = true;
                            Ok(if occupied == "agent" {
                                json!({"agents": [status("quick-1", Work::Idle)]})
                            } else {
                                json!({"agents": []})
                            })
                        }
                        "seat.new" if params["name"] == "quick-1" => {
                            assert!(!conflicted);
                            conflicted = true;
                            Err(refused(code::CONFLICT, conflict))
                        }
                        "seat.new" | "start" => {
                            assert_ne!(occupied, "neither", "unverified conflict must stop");
                            assert_eq!(
                                params[if method == "start" { "seat" } else { "name" }],
                                "quick-2"
                            );
                            Ok(json!({}))
                        }
                        _ => vacant(method),
                    },
                );
            if occupied == "neither" {
                assert_eq!(result.unwrap_err(), conflict);
            } else {
                assert_eq!(result.unwrap().as_str(), "quick-2");
            }
            assert_eq!(status_read, occupied != "seat");
            assert!(!home.path().join("atm-quick/quick-1").exists());
        }
    }

    #[test]
    fn quick_reports_new_and_start_failures_and_only_cleans_up_refused_seats() {
        for (fails_at, error, reason, kept) in [
            (
                "seat.new",
                refused(code::REFUSED, "seat refused"),
                "seat refused",
                false,
            ),
            (
                "start",
                refused(code::REFUSED, "start refused"),
                "seat made but not started: quick-1: start refused",
                true,
            ),
            (
                "start",
                CallError::Timeout,
                "seat made; start not confirmed: quick-1: atmd did not answer in time",
                true,
            ),
        ] {
            let home = tempfile::tempdir().unwrap();
            let mut error = Some(error);
            let why = quick_with(Some(home.path()), Some(Vec::new()), |method, _, _| {
                if method == fails_at {
                    Err(error.take().unwrap())
                } else if method == "seat.new" {
                    Ok(json!({}))
                } else {
                    vacant(method)
                }
            })
            .unwrap_err();
            assert_eq!(why, reason);
            assert_eq!(home.path().join("atm-quick/quick-1").exists(), kept);
        }
    }

    #[test]
    fn quick_reports_missing_home_or_bad_base_without_calling_atmd() {
        let home = tempfile::tempdir().unwrap();
        fn cannot_call(
            _: &str,
            _: serde_json::Value,
            _: Duration,
        ) -> Result<serde_json::Value, CallError> {
            panic!("no daemon request without a usable folder base");
        }
        assert_eq!(
            quick_with(None, None, cannot_call).unwrap_err(),
            "no home folder"
        );
        fs::write(home.path().join("atm-quick"), "not a directory").unwrap();
        assert_eq!(
            quick_with(Some(home.path()), None, cannot_call).unwrap_err(),
            "atm-quick not a folder"
        );
    }

    fn source(root: bool) -> Source {
        Source {
            selected: status("reviewer", Work::Idle),
            section: (!root).then(|| ("core".parse().unwrap(), "Core work".into())),
            new_section: root,
        }
    }

    #[test]
    fn proposal_copies_login_choices_but_no_extra_access_or_briefs() {
        let seat = serde_json::from_value(json!({
            "name": "reviewer", "running": true, "summary": "Not copied", "lead": "old-lead",
            "section": "Old label", "voice": "voice-demo", "responsibilities": "Not copied", "soul_bytes": 24,
            "harness": "codex", "model": "gpt-demo", "effort": "high", "dir": "/work/review",
            "manage": true, "sandbox": {"logins": ["~/login-one", "~/login-two"], "ro": ["/shared"], "offline": true},
            "skills": [{"name": "sample", "dir": "/shared/skills", "source": "shared"}], "mcps": [],
        }))
        .unwrap();
        let proposal =
            Proposal::from_source("fresh".parse().unwrap(), source(false), Some(seat)).unwrap();
        assert_eq!(
            proposal.config,
            SeatConfig {
                harness: Some("codex".into()),
                model: Some("gpt-demo".into()),
                effort: Some("high".into()),
                dir: Some("/work/review".into()),
                lead: Some("core".parse().unwrap()),
                sandbox: atm_core::sandbox::SandboxConfig {
                    logins: Some(["~/login-one".into(), "~/login-two".into()].to_vec()),
                    ..Default::default()
                },
                ..Default::default()
            }
        );
        assert_eq!(
            proposal.details(),
            [
                "fresh · in Core work",
                "harness: codex",
                "model: gpt-demo",
                "effort: high",
                "folder: /work/review"
            ]
        );
    }

    #[test]
    fn a_source_without_a_seat_uses_status_and_a_new_section_is_a_root() {
        let source = source(true);
        let proposal =
            Proposal::from_source("fresh".parse().unwrap(), source.clone(), None).unwrap();
        assert!(proposal.config.manage);
        assert_eq!(proposal.config.lead, None);
        assert_eq!(proposal.config.harness, Some(source.selected.harness));
        assert_eq!(proposal.config.model, source.selected.model);
        assert_eq!(proposal.config.dir, source.selected.dir);
        assert_eq!(proposal.config.sandbox.logins, None);
        assert!(proposal
            .details()
            .contains(&"fresh · a new section, may manage".into()));
    }

    #[test]
    fn create_then_start_uses_the_seat_dir_and_reports_partial_success() {
        let proposal =
            Proposal::from_source("fresh".parse().unwrap(), source(false), None).unwrap();
        for failed in [None, Some("seat.new"), Some("start")] {
            let mut methods = Vec::new();
            let result = install(proposal.clone(), |method, params, _| {
                methods.push(method.to_owned());
                if method == "seat.new" {
                    assert_eq!(params["lead"], "core");
                } else {
                    assert_eq!(
                        params,
                        json!({"seat": "fresh", "dir": "/work/reviewer", "dir_explicit": false})
                    );
                }
                if failed == Some(method) {
                    Err(CallError::Daemon(WireError::new(
                        code::REFUSED,
                        "test refusal",
                    )))
                } else {
                    Ok(json!({}))
                }
            });
            match failed {
                Some("seat.new") => {
                    assert_eq!(methods, ["seat.new"]);
                    assert_eq!(result.unwrap_err().to_string(), "test refusal");
                }
                Some("start") => {
                    assert_eq!(methods, ["seat.new", "start"]);
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        "seat made but not started: fresh: test refusal"
                    );
                }
                _ => {
                    assert_eq!(methods, ["seat.new", "start"]);
                    assert_eq!(result.unwrap(), proposal.name);
                }
            }
        }
    }
}
