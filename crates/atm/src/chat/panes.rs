//! Panes of the owner's own: any program named `atm-chat-NAME` on PATH is run by `atm chat NAME` and can be opened
//! from the client. Such a program follows the window's selection with `atm chat focus`, the same tmux window
//! option the built-in parts use, and reads the daemon through the same commands anyone can run.

use super::tmux::Tmux;
use atm_core::paths::Paths;
use atm_protocol::{AgentStatus, StatusLine};
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Names `atm chat` keeps for itself: a program named `atm-chat-talk` does not replace the talk part. Every
/// command of `atm chat` is here, the hidden ones the popups run (`name-seat`, `choose`) and clap's own `help`
/// included: a test beside the commands fails when one is missing.
pub const BUILT_IN: [&str; 8] = [
    "agents",
    "talk",
    "trace",
    "profile",
    "focus",
    "name-seat",
    "choose",
    "help",
];
const PREFIX: &str = "atm-chat-";
/// How often `atm chat focus --follow` asks tmux for the selection.
const POLL: Duration = Duration::from_millis(300);
/// More than a settings file holds: a longer one is not read.
const CONFIG_MAX: u64 = 1 << 20;
const NOT_A_LIST: &str = r#"not a list of names, like ["files"]"#;

/// The panes named by `panes` under `[chat]` in ATM's resolved settings file, in the order named: his default
/// layout opens them. Names only: each is looked up among [`programs`], never run or joined to a folder.
pub fn named(paths: &Paths) -> Result<Vec<String>, String> {
    let text = match read_config(&paths.config()) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(Vec::new()),
        Err(why) => return Err(setting_fault(&format!("the file cannot be read: {why}"))),
    };
    let config: toml::Table = toml::from_str(&text)
        .map_err(|e| setting_fault(&format!("the file cannot be read: {}", e.message())))?;
    let listed = match config.get("chat") {
        None => return Ok(Vec::new()),
        Some(toml::Value::Table(chat)) => match chat.get("panes") {
            None => return Ok(Vec::new()),
            Some(toml::Value::Array(listed)) => listed,
            Some(_) => return Err(setting_fault(NOT_A_LIST)),
        },
        Some(_) => return Err(setting_fault(NOT_A_LIST)),
    };
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let mut names: Vec<String> = Vec::new();
    for name in listed {
        let name = name.as_str().ok_or_else(|| setting_fault(NOT_A_LIST))?;
        if BUILT_IN.contains(&name) {
            return Err(setting_fault(&format!(
                "'{name}' is a part of atm chat, not a pane of your own"
            )));
        }
        if name.is_empty() || !name.chars().all(plain) {
            return Err(setting_fault("a name has only letters, digits, - and _"));
        }
        if !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// The settings file's text, or None when there is none. This runs before the chat first draws and again at
/// `=`, so it never waits and never reads without end: the file is opened without blocking (a FIFO with no
/// writer would hold a plain open for ever), must be a regular file once open (a link to one is), and is read
/// whole or not at all.
fn read_config(path: &Path) -> Result<Option<String>, String> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("it is not a regular file".into());
    }
    let mut text = String::new();
    file.take(CONFIG_MAX + 1)
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    if text.len() as u64 > CONFIG_MAX {
        return Err("it is longer than 1 MiB".into());
    }
    Ok(Some(text))
}

/// Why the setting was not followed, in words that say where it is.
pub fn setting_fault(why: &str) -> String {
    let why = why.lines().next().unwrap_or(why);
    format!("config.toml: [chat] panes: {why}")
}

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
        // The popups run as `atm chat choose` and `atm chat name-seat`, and `atm chat help` is clap's: a
        // program of such a name would never be reached.
        program(b.path(), "atm-chat-choose", 0o755);
        program(b.path(), "atm-chat-name-seat", 0o755);
        program(b.path(), "atm-chat-help", 0o755);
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

    fn named_in(config: &str) -> Result<Vec<String>, String> {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("config.toml"), config).unwrap();
        named(&Paths::at(dir.path()))
    }

    #[test]
    fn the_setting_names_panes_in_order_and_none_without_it() {
        let config =
            "[transcribe]\nurl = 'http://localhost'\n[chat]\npanes = ['files', 'diff', 'files']\n";
        assert_eq!(named_in(config).unwrap(), ["files", "diff"], "once each");
        assert_eq!(
            named_in("[chat]\npanes = [\"my-pane_2\"]").unwrap(),
            ["my-pane_2"]
        );
        let none: [&str; 0] = [];
        assert_eq!(
            named(&Paths::at(tempfile::tempdir().unwrap().path())).unwrap(),
            none
        );
        for config in [
            "",
            "[transcribe]\nurl = 'x'",
            "[chat]\nlater = 1",
            "[chat]\npanes = []",
        ] {
            assert_eq!(named_in(config).unwrap(), none, "{config}");
        }
    }

    #[test]
    fn the_setting_is_found_where_the_other_settings_are() {
        let dir = tempfile::tempdir().unwrap();
        let (home, xdg) = (dir.path().join("home"), dir.path().join("xdg"));
        let paths = Paths::resolve(None, Some(home.into()), Some(xdg.clone().into()));
        fs::create_dir_all(&paths.root).unwrap();
        fs::write(paths.root.join("config.toml"), "[chat]\npanes = ['state']").unwrap();
        assert_eq!(
            named(&paths).unwrap(),
            ["state"],
            "the state folder's, alone"
        );
        fs::create_dir_all(xdg.join("atm-core")).unwrap();
        fs::write(xdg.join("atm-core/config.toml"), "[chat]\npanes = ['xdg']").unwrap();
        assert_eq!(
            named(&paths).unwrap(),
            ["xdg"],
            "the config home's is preferred"
        );
    }

    #[test]
    fn a_setting_that_cannot_be_followed_says_why_and_where() {
        let list = r#"config.toml: [chat] panes: not a list of names, like ["files"]"#;
        let name = "config.toml: [chat] panes: a name has only letters, digits, - and _";
        for (config, why) in [
            ("[chat]\npanes = 'files'", list),
            ("[chat]\npanes = [['files']]", list),
            ("[chat]\npanes = ['files', 3]", list),
            ("chat = 'files'", list),
            // Never a path or a command: a name is only ever compared with the names found on PATH.
            ("[chat]\npanes = ['bin/files']", name),
            ("[chat]\npanes = ['../files']", name),
            ("[chat]\npanes = ['/usr/bin/vi']", name),
            ("[chat]\npanes = ['files --all']", name),
            ("[chat]\npanes = ['files;id']", name),
            ("[chat]\npanes = ['']", name),
            ("[chat]\npanes = ['diff', '.']", name),
            (
                "[chat]\npanes = ['diff', 'talk']",
                "config.toml: [chat] panes: 'talk' is a part of atm chat, not a pane of your own",
            ),
            (
                "[chat]\npanes = ['focus']",
                "config.toml: [chat] panes: 'focus' is a part of atm chat, not a pane of your own",
            ),
        ] {
            assert_eq!(named_in(config).unwrap_err(), why, "{config}");
        }
        // A file that is not TOML: one line, and no pane.
        let why = named_in("[chat\npanes = ['files']\nmore = [").unwrap_err();
        assert!(
            why.starts_with("config.toml: [chat] panes: the file cannot be read: "),
            "{why}"
        );
        assert!(!why.contains('\n'), "{why}");
    }

    #[test]
    fn a_settings_file_that_is_no_regular_file_is_refused_without_waiting() {
        let fault =
            |why: &str| format!("config.toml: [chat] panes: the file cannot be read: {why}");
        // A FIFO nobody writes to: reading it as a file would never return, and the chat would never draw.
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let made = Command::new("mkfifo").arg(&config).status().unwrap();
        assert!(made.success());
        assert_eq!(
            named(&Paths::at(dir.path())).unwrap_err(),
            fault("it is not a regular file")
        );
        // A folder is no file either.
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("config.toml")).unwrap();
        assert_eq!(
            named(&Paths::at(dir.path())).unwrap_err(),
            fault("it is not a regular file")
        );
        // A link to a regular file is how settings kept elsewhere are used: it is read.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("kept.toml"), "[chat]\npanes = ['files']").unwrap();
        std::os::unix::fs::symlink("kept.toml", dir.path().join("config.toml")).unwrap();
        assert_eq!(named(&Paths::at(dir.path())).unwrap(), ["files"]);
    }

    #[test]
    fn a_settings_file_is_read_whole_or_not_at_all() {
        // Cut short, this one would still be TOML, without its [chat] table: no pane and no word about it.
        let filler = "# filler\n".repeat(CONFIG_MAX as usize / 9 + 1);
        let why = named_in(&format!("{filler}[chat]\npanes = ['files']")).unwrap_err();
        assert_eq!(
            why,
            "config.toml: [chat] panes: the file cannot be read: it is longer than 1 MiB"
        );
        let filler = "# filler\n".repeat(CONFIG_MAX as usize / 9 - 3);
        assert_eq!(
            named_in(&format!("{filler}[chat]\npanes = ['files']")).unwrap(),
            ["files"]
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
