//! Panes of the owner's own: any program named `atm-chat-NAME` on PATH is run by `atm chat NAME` and can be opened
//! from the client. Such a program follows the window's selection with `atm chat focus`, the same tmux window
//! option the built-in parts use, and reads the daemon through the same commands anyone can run.

use super::tmux::Tmux;
use atm_core::paths::Paths;
use atm_protocol::{AgentStatus, StatusLine};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Names `atm chat` keeps for itself: a program named `atm-chat-talk` does not replace the talk part.
pub const BUILT_IN: [&str; 5] = ["agents", "talk", "trace", "profile", "focus"];
const PREFIX: &str = "atm-chat-";
/// How often `atm chat focus --follow` asks tmux for the selection.
const POLL: Duration = Duration::from_millis(300);

/// The programs on `path` (a PATH value) that `atm chat NAME` can run, by NAME, sorted; the first found wins.
pub fn programs(path: &OsStr) -> Vec<(String, PathBuf)> {
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for dir in std::env::split_paths(path) {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut here: Vec<(String, PathBuf)> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let file = e.file_name().into_string().ok()?;
                let name = file.strip_prefix(PREFIX)?.to_owned();
                (!name.is_empty() && !BUILT_IN.contains(&name.as_str()) && runnable(&e.path()))
                    .then_some((name, e.path()))
            })
            .collect();
        here.sort();
        for (name, exe) in here {
            if !found.iter().any(|(n, _)| *n == name) {
                found.push((name, exe));
            }
        }
    }
    found.sort();
    found
}

fn runnable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `atm chat NAME [ARGS]`: runs `atm-chat-NAME` from PATH in place of this process, with this environment.
pub fn run_named(args: &[OsString]) -> Result<(), String> {
    let Some((name, rest)) = args.split_first() else {
        return Err("atm chat: no pane named".into());
    };
    let name = name.to_string_lossy();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let Some((_, exe)) = programs(&path).into_iter().find(|(n, _)| *n == name) else {
        return Err(format!(
            "atm chat {name}: no program {PREFIX}{name} on PATH (built-in parts: agents, talk, trace, profile)"
        ));
    };
    let err = Command::new(&exe).args(rest).exec();
    Err(format!("cannot run {}: {err}", exe.display()))
}

/// `atm chat focus`: prints the agent selected in the caller's tmux window (its id, or with `json` its status as
/// one JSON object), and with `follow` again each time another is selected. `set`: select that agent instead.
pub fn focus(
    paths: &Paths,
    set: Option<String>,
    follow: bool,
    json: bool,
    out: &mut impl Write,
) -> Result<(), String> {
    let tmux = Tmux::here().ok_or("atm chat focus works in a tmux pane of an atm chat window")?;
    if let Some(id) = set {
        if !status(paths)?.agents.iter().any(|a| a.id == id) {
            return Err(format!("no running agent {id}"));
        }
        return tmux.set_focus(&id);
    }
    let mut shown: Option<String> = None;
    loop {
        let focus = tmux
            .poll()
            .ok_or("cannot ask tmux for the window's selection")?
            .focus;
        match focus {
            Some(id) if shown.as_ref() != Some(&id) => {
                let line = if json {
                    let agent = status(paths)?.agents.into_iter().find(|a| a.id == id);
                    focus_json(&id, agent.as_ref())?
                } else {
                    id.clone()
                };
                writeln!(out, "{line}")
                    .and_then(|()| out.flush())
                    .map_err(|e| format!("cannot print: {e}"))?;
                shown = Some(id);
            }
            None if !follow => return Err("no agent is selected in this window".into()),
            _ => {}
        }
        if !follow {
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
}

/// The selected agent as one JSON object: its status, or only its id when it is no longer running.
pub fn focus_json(id: &str, agent: Option<&AgentStatus>) -> Result<String, String> {
    match agent {
        Some(a) => serde_json::to_string(a).map_err(|e| e.to_string()),
        None => Ok(serde_json::json!({ "id": id }).to_string()),
    }
}

fn status(paths: &Paths) -> Result<StatusLine, String> {
    let value = crate::client::call(
        &paths.socket(),
        "status",
        serde_json::json!({}),
        Duration::from_secs(10),
    )
    .map_err(|e| e.to_string())?;
    serde_json::from_value(value).map_err(|e| format!("unexpected reply from atmd: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn program(dir: &Path, file: &str, mode: u32) {
        let path = dir.join(file);
        fs::write(&path, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn programs_are_found_by_name_and_built_ins_win() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        program(a.path(), "atm-chat-diff", 0o755);
        program(a.path(), "atm-chat-talk", 0o755);
        program(a.path(), "atm-chat-profile", 0o755);
        program(a.path(), "atm-chat-notes", 0o644);
        program(a.path(), "atm-chat-", 0o755);
        program(a.path(), "other", 0o755);
        program(b.path(), "atm-chat-diff", 0o755);
        program(b.path(), "atm-chat-prs", 0o755);
        let path = std::env::join_paths([a.path(), Path::new("/nowhere"), b.path()]).unwrap();
        assert_eq!(
            programs(&path),
            [
                ("diff".to_owned(), a.path().join("atm-chat-diff")),
                ("prs".to_owned(), b.path().join("atm-chat-prs")),
            ],
            "the first on PATH wins; built-in names, empty names and files that cannot run are left out"
        );
    }

    #[test]
    fn focus_json_carries_the_folder() {
        let agent = AgentStatus {
            id: "pi-1".into(),
            harness: "pi".into(),
            model: None,
            dir: Some("/home/ada/src/shop".into()),
            summary: String::new(),
            work: atm_protocol::Work::Idle,
            context: None,
            context_tokens: None,
            context_window: None,
            interrupt: true,
            hold: None,
            blocked: vec![],
            unseen: 0,
            untaken: Vec::new(),
            lead: None,
            manage: false,
        };
        let value: serde_json::Value =
            serde_json::from_str(&focus_json("pi-1", Some(&agent)).unwrap()).unwrap();
        assert_eq!(value["id"], "pi-1");
        assert_eq!(value["dir"], "/home/ada/src/shop");
        assert_eq!(value["harness"], "pi");
        assert_eq!(value["work"]["state"], "idle");
        // An agent no longer running: only its id.
        assert_eq!(focus_json("gone", None).unwrap(), r#"{"id":"gone"}"#);
    }
}
