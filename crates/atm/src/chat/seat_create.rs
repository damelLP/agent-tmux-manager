//! Prepare the seat off the drawing thread, and only create and start it after confirmation.

use super::feed::Update;
use super::seat_edit;
use super::text::{clean, fit};
use super::tmux::{Launch, Tmux};
use crate::client::{self, CallError};
use atm_core::id::{AgentId, SeatName};
use atm_core::paths::Paths;
use atm_core::seat::{SeatConfig, SeatView};
use atm_protocol::{code, AgentStatus, SeatNewParams};
use serde_json::json;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

const SEAT_WAIT: Duration = Duration::from_secs(10);
const START_WAIT: Duration = Duration::from_secs(15);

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
            })();
            let _ = tx.send(Update::SeatCreated(result));
        })
        .map(drop)
}

// Send fields rather than installing the file directly: atmd validates and owns the seat store.
fn install(
    proposal: Proposal,
    mut call: impl FnMut(&str, serde_json::Value, Duration) -> Result<serde_json::Value, CallError>,
) -> Result<SeatName, String> {
    let Proposal {
        name,
        config,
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
        responsibilities: String::new(),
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
    let params =
        serde_json::to_value(new).map_err(|e| format!("cannot send seat defaults: {e}"))?;
    call("seat.new", params, SEAT_WAIT).map_err(|e| e.to_string())?;
    let not_started = |why: &str| format!("seat made but not started: {name}: {why}");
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
        Err(e) => Err(format!("seat made; start not confirmed: {name}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::fixtures::status;
    use atm_protocol::{WireError, Work};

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
                    assert_eq!(result.unwrap_err(), "test refusal");
                }
                Some("start") => {
                    assert_eq!(methods, ["seat.new", "start"]);
                    assert_eq!(
                        result.unwrap_err(),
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
