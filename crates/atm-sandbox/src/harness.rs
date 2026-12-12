//! Per-harness `auth_dir` setup, `.claude.json` seed and read-only hook/settings locks (Task s3).

use crate::paths::{check_config_dir, check_login_dir, overlaps};
use crate::{HarnessKind, SandboxError};
use atm_core::paths::{expand_tilde, Paths};
use serde_json::{json, Map, Value};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Claude rewrites these during token refresh and normal use; they stay writable. Known limit: MCP servers a box plants
/// in `.claude.json` reach a host session only when it uses that same folder as `CLAUDE_CONFIG_DIR` (e.g. `~/.claude-b`).
const CLAUDE_NEVER_LOCK: [&str; 3] = [".credentials.json", ".claude.json", ".oauth_refresh.lock"];
const CLAUDE_WORDS: Words = Words {
    env: "CLAUDE_CONFIG_DIR",
    never_lock: &CLAUDE_NEVER_LOCK,
    run: true,
    base: None,
};

/// The only folder (under `host_home`) that pi's `agent/auth.json` may link into: the owner's one shared box login.
/// Captured: `atm-sandbox-seat` v10–v11 and owner, 2026-12-01 ("one shared box login"); chief m689621, 2026-12-02.
pub(crate) const SHARED_PI_LOGIN: &str = ".local/share/atm-sandbox/shared/pi-auth";
/// Freehand writes these in normal use (the sign-in at each token refresh and its lock, the model list, the lock it
/// takes to save a setting, its sessions and their undo snapshots and traces, its MCP servers' sockets, its local
/// server's and its workbench's state); they stay writable whatever names them. A command inside one of the folders
/// is locked all the same (see [`Words::run`]).
const FREEHAND_NEVER_LOCK: [&str; 14] = [
    "auth.json",
    "auth.lock",
    "host_id",
    "models.json",
    "config.lock",
    "web.json",
    "copilot-status.json",
    "workbench.sqlite3",
    "history",
    "sessions",
    "snapshots",
    "trace",
    "mcp",
    "trash",
];

/// How the words of one harness's commands are locked (see [`command_paths`]).
#[derive(Clone, Copy)]
struct Words<'a> {
    /// The harness's own name for its login folder in a command.
    env: &'a str,
    /// Names in the login folder that stay writable whatever names them.
    never_lock: &'a [&'a str],
    /// Whether the words are run (a command line) or only handed to what is run. A word that is run is locked
    /// wherever it is, on an empty placeholder when it is missing, so the box cannot create it. One that is handed
    /// is locked only where it exists (a placeholder would put an empty file where a program expects to make its
    /// own folder), and not inside a `never_lock` folder (a session a hook's helper reads stays the box's to write).
    run: bool,
    /// The folder a relative word is read from, when that is known.
    base: Option<&'a Path>,
}

#[derive(Debug)]
pub(crate) struct HarnessMounts {
    pub active_login: PathBuf,
    /// `(host_src, sandbox_dst)`: login folders first, then each folder between one of them and a nested lock bound
    /// onto itself so it cannot be renamed away (see `pin_lock_parents`).
    pub rw_binds: Vec<(PathBuf, PathBuf)>,
    /// Applied AFTER `rw_binds`.
    pub ro_binds: Vec<(PathBuf, PathBuf)>,
    /// `(link_target, sandbox_dst)`: symlinks recreated inside a private tmpfs folder (such as a seat's
    /// `~/.gemini/config/`), preserving non-personal links without following their targets on the host.
    pub symlinks: Vec<(PathBuf, PathBuf)>,
    /// Private writable folders. Applied AFTER `rw_binds`.
    pub tmpfs_dirs: Vec<PathBuf>,
    /// A seat's hidden folders, each an empty tmpfs made read-only once every lock inside it is mounted (see
    /// `bwrap::prepare`): claude refills a writable one from the network (identity plan, i2's notes, claude 2.1.335).
    pub masks: Vec<PathBuf>,
    /// Writable again on top of a read-only lock: applied AFTER `ro_binds`.
    pub rw_after_ro: Vec<(PathBuf, PathBuf)>,
    /// Applied AFTER `rw_after_ro`, each directly inside one of them.
    pub ro_last: Vec<(PathBuf, PathBuf)>,
    /// `(sandbox_dst, text)`: a read-only file holding `text`, applied last, on a placeholder made on the host or an
    /// entry already there.
    pub ro_data: Vec<(PathBuf, &'static str)>,
    pub envs: Vec<(String, String)>,
}

/// Resolves the login source without creating placeholders.
pub(crate) fn mount_login(
    kind: HarnessKind,
    host_home: &Path,
    auth_override: Option<&Path>,
    paths: &Paths,
) -> Result<PathBuf, SandboxError> {
    if let Some(raw) = auth_override {
        return check_login_dir(raw, host_home, paths);
    }
    // Defaults bypass check_login_dir. Verify before creating login placeholders or mounting.
    let dir = default_auth_dir(kind, host_home)?;
    if overlaps(&dir, &paths.root)
        || fs::canonicalize(&paths.root).is_ok_and(|state| overlaps(&dir, &state))
    {
        return Err(SandboxError::AgentState("overlaps a harness mount"));
    }
    check_config_dir(&dir, paths)?;
    Ok(dir)
}

/// Sets up the checked, canonical login mount, with executable config and hooks re-mounted read-only.
/// Missing placeholders are created on the host first, so a boxed agent cannot create them after start.
/// `mask_personal` (a seat's box) hides the owner's own skills, plugins, extensions and instructions (see [`personal`]).
pub(crate) fn prepare_harness(
    kind: HarnessKind,
    host_home: &Path,
    auth_dir: &Path,
    dir: &Path,
    mask_personal: bool,
) -> Result<HarnessMounts, SandboxError> {
    let mut m = HarnessMounts {
        active_login: auth_dir.to_path_buf(),
        rw_binds: Vec::new(),
        ro_binds: Vec::new(),
        symlinks: Vec::new(),
        tmpfs_dirs: Vec::new(),
        masks: Vec::new(),
        rw_after_ro: Vec::new(),
        ro_last: Vec::new(),
        ro_data: Vec::new(),
        envs: Vec::new(),
    };
    match kind {
        HarnessKind::Claude => claude(&mut m, auth_dir, host_home, dir)?,
        HarnessKind::Pi => pi(&mut m, auth_dir, host_home)?,
        HarnessKind::Codex => codex(&mut m, auth_dir)?,
        HarnessKind::Agy => {
            // Captured: agy 1.5.22 defaults, sandbox design 2026-12-02. `brain/` and OAuth tokens stay writable.
            // UNVERIFIED against a real ~/.gemini (the owner's rule: never list or read it); Task s9 checks.
            m.rw_binds
                .push((auth_dir.to_path_buf(), auth_dir.to_path_buf()));
            // Plain boxes bind `~/.gemini/config` whole read-only. Seat boxes mount it as a private read-only
            // tmpfs in `hide_agy_personal` so host renames (e.g. `agy mcp add` replacing `mcp_config.json`)
            // cannot detach per-file seat masks or overlays.
            if !mask_personal {
                let config = host_home.join(".gemini/config");
                // Mounted from where it resolves: each lock is pinned by descriptor at its canonical path.
                if let Ok(found) = fs::canonicalize(&config) {
                    m.ro_binds.push((found, config));
                }
            }
            lock(
                &mut m,
                auth_dir,
                auth_dir,
                &["skills", "rules", "plugins"],
                &[("settings.json", "{}")],
                &["builtin"],
            )?;
        }
        HarnessKind::Freehand => freehand(&mut m, auth_dir, host_home)?,
    }
    if mask_personal {
        let boxed = boxed_login(kind, auth_dir, host_home);
        hide_personal(&mut m, auth_dir, &boxed, &personal(kind))?;
        if kind == HarnessKind::Agy {
            hide_agy_personal(&mut m, host_home)?;
        }
    }
    let mut seen = std::collections::HashSet::new();
    m.ro_binds.retain(|bind| seen.insert(bind.clone()));
    pin_lock_parents(&mut m);
    Ok(m)
}

/// What a seat's box hides of the owner's own harness setup (identity design goal 3: whatever adds skills, tools or
/// instructions to a session), named below the login folder. Folders and files are also locked, so each has a
/// placeholder on the host to mount on. agy keeps its own elsewhere (see [`AGY_PERSONAL`]).
struct Personal {
    /// Each given an empty read-only mask.
    folders: &'static [&'static str],
    /// Each bound read-only from `/dev/null`, on an empty placeholder when the file is missing.
    files: &'static [&'static str],
    /// Each locked, then bound read-only holding the given text: the empty form of a file the harness refuses to find
    /// empty.
    emptied: &'static [(&'static str, &'static str)],
}

/// pi's MCP server file with no servers.
/// Captured: pi 1.6.1 `docs/mcp.md`, 2026-12-03 — pi reads `~/.pi/agent/mcp.json` as `{"mcpServers": {...}}`.
const PI_NO_MCPS: &str = r#"{"mcpServers":{}}"#;

/// Captured: identity plan Task i5 and chief m691951 / m692144, 2026-12-03, on the lists `lock` keeps. pi 1.6.1 reads
/// an empty `mcp-auth.json` as no sign-ins (`parseStates` in `dist/extensions/mcp/oauth.js`). codex 0.167.0's
/// `plugins/` holds installed plugins (skills, MCP servers), its `packages/` only codex's own releases: still locked.
fn personal(kind: HarnessKind) -> Personal {
    match kind {
        HarnessKind::Claude => Personal {
            folders: &[
                "skills",
                "plugins",
                "agents",
                "commands",
                "rules",
                "workflows",
                "routines",
                "output-styles",
            ],
            files: &["CLAUDE.md"],
            emptied: &[],
        },
        HarnessKind::Pi => Personal {
            folders: &[
                "agent/skills",
                "agent/packages",
                "agent/extensions",
                "agent/prompts",
            ],
            files: &[
                "agent/APPEND_SYSTEM.md",
                "agent/AGENTS.md",
                "agent/mcp-auth.json",
            ],
            emptied: &[("agent/mcp.json", PI_NO_MCPS)],
        },
        HarnessKind::Codex => Personal {
            folders: &["skills", "rules", "plugins"],
            files: &["AGENTS.md", "instructions.md"],
            emptied: &[],
        },
        // Not the login folder's `skills`, `rules` or `plugins`, which agy does not read (i2): they stay locked as in
        // plain boxes.
        HarnessKind::Agy => Personal {
            folders: &[],
            files: &[],
            emptied: &[],
        },
        // Known gap: the owner's MCP servers and hooks are named in `config.json` beside the provider and model
        // settings a session needs, so a seat's Freehand still has them.
        // Seen: freehand 0.1.5 in a seat's box, 2026-12-12: `AGENTS.md` is `/dev/null` there, and turns run.
        HarnessKind::Freehand => Personal {
            folders: &["skills", "commands"],
            files: &["AGENTS.md"],
            emptied: &[],
        },
    }
}

/// agy's personal entries in its own customization folder `~/.gemini/config/` (skills, rules and instructions, plugins,
/// subagents, MCP servers, hooks, workflows), which every agy box binds whole and read-only, each with the empty form a
/// seat's box sees in its place when it is a file (a folder becomes an empty read-only folder). `config/` itself cannot
/// be hidden whole: agy creates `config/projects/` and stops without it.
/// Captured: agy 1.5.22, 2026-12-03, from i2's notes (identity plan) and the docs embedded in the agy 1.5.22 binary
/// (`strings`), which name `rules/`, `GEMINI.md`, `AGENTS.md`, `rules.json`, `agents.json` and `workflows.json` there
/// too (chief m692650). Empty forms: i2 captured `mcp_config.json` as `{"mcpServers": {...}}`; the docs give the
/// `*.json` manifests as objects whose fields are all optional, and `hooks.json` as an object of named hooks.
const AGY_PERSONAL: [(&str, &str); 14] = [
    ("skills", ""),
    ("skills.json", "{}"),
    ("rules", ""),
    ("rules.json", "{}"),
    ("GEMINI.md", ""),
    ("AGENTS.md", ""),
    ("plugins", ""),
    ("plugins.json", "{}"),
    ("agents.json", "{}"),
    ("mcp_config.json", r#"{"mcpServers":{}}"#),
    ("hooks.json", "{}"),
    ("workflows", ""),
    ("workflows.json", "{}"),
    ("global_workflows", ""),
];

/// In a seat's agy box, mounts `~/.gemini/config/` as a private read-only tmpfs (rather than binding the host
/// directory directly) with every non-personal entry bound read-only and every present entry of [`AGY_PERSONAL`]
/// replaced by an empty read-only mask or empty-form file, plus `~/.gemini/GEMINI.md` on the box's home tmpfs.
/// Mounting `config/` as a private tmpfs prevents a host rename (such as `agy mcp add` atomically replacing
/// `mcp_config.json`) from detaching a seat's per-file mask or MCP overlay, while writing nothing under `~/.gemini`.
/// A link at a personal name refuses the start; a non-personal link is recreated verbatim without following it.
fn hide_agy_personal(m: &mut HarnessMounts, host_home: &Path) -> Result<(), SandboxError> {
    let config = host_home.join(".gemini/config");
    if let Ok(found) = fs::canonicalize(&config) {
        if found.is_dir() {
            m.masks.push(config.clone());
            let mut entries: Vec<(std::ffi::OsString, PathBuf)> = fs::read_dir(&found)
                .map_err(|err| io_err(&found, err))?
                .map(|entry| {
                    let entry = entry.map_err(|err| io_err(&found, err))?;
                    Ok((entry.file_name(), entry.path()))
                })
                .collect::<Result<_, SandboxError>>()?;
            entries.sort_by(|(a, _), (b, _)| a.cmp(b));
            for (name, host_path) in entries {
                let dst = config.join(&name);
                let meta =
                    fs::symlink_metadata(&host_path).map_err(|err| io_err(&host_path, err))?;
                if let Some((_, text)) = AGY_PERSONAL
                    .iter()
                    .find(|(personal, _)| name == std::ffi::OsStr::new(personal))
                {
                    if meta.file_type().is_symlink() {
                        return Err(SandboxError::ForbiddenPath {
                            path: dst,
                            why: "is a link, which a seat's box cannot hide".into(),
                        });
                    }
                    if meta.is_dir() {
                        m.masks.push(dst);
                    } else {
                        m.ro_data.push((dst, text));
                    }
                } else if meta.file_type().is_symlink() {
                    let target =
                        fs::read_link(&host_path).map_err(|err| io_err(&host_path, err))?;
                    m.symlinks.push((target, dst));
                } else if meta.is_dir() || meta.is_file() {
                    m.ro_binds.push((host_path, dst));
                }
            }
        }
    }
    let gemini_md = host_home.join(".gemini/GEMINI.md");
    if let Ok(meta) = fs::symlink_metadata(&gemini_md) {
        if meta.file_type().is_symlink() {
            return Err(SandboxError::ForbiddenPath {
                path: gemini_md,
                why: "is a link, which a seat's box cannot hide".into(),
            });
        }
        if meta.is_dir() {
            m.masks.push(gemini_md);
        } else {
            m.ro_data.push((gemini_md, ""));
        }
    }
    Ok(())
}

/// Swaps the read-only locks of `p.folders` for empty read-only masks and the sources of `p.files` for `/dev/null`, and
/// gives each of `p.emptied` its empty form, so the box sees none of the owner's copies. `auth_dir` is mounted at
/// `boxed`. A file not locked already gets an empty placeholder on the host first (one each harness reads as empty), so
/// the box finds a mount point rather than creating the file on the host.
fn hide_personal(
    m: &mut HarnessMounts,
    auth_dir: &Path,
    boxed: &Path,
    p: &Personal,
) -> Result<(), SandboxError> {
    for name in p.folders {
        let dst = boxed.join(name);
        m.ro_binds.retain(|(_, locked)| *locked != dst);
        m.masks.push(dst);
    }
    let null = PathBuf::from("/dev/null");
    for name in p.files {
        let dst = boxed.join(name);
        m.ro_binds.retain(|(_, locked)| *locked != dst);
        let src = auth_dir.join(name);
        ensure(&src, Some(""))?;
        confined(&src, auth_dir)?;
        m.ro_binds.push((null.clone(), dst));
    }
    for (name, text) in p.emptied {
        let dst = boxed.join(name);
        m.ro_binds.retain(|(_, locked)| *locked != dst);
        m.ro_data.push((dst, text));
    }
    Ok(())
}

/// A read-only lock nested below a writable mount can be bypassed by renaming one of its writable parent folders away
/// and creating a fresh one. Every folder between a writable mount and a lock is therefore bound onto itself (still
/// writable), shallowest first: a mount point cannot be renamed or removed (`EBUSY`).
/// Captured: bubblewrap 0.13.1 on Linux 7.3, 2026-12-02.
fn pin_lock_parents(m: &mut HarnessMounts) {
    let mut pins = Vec::new();
    for (root_src, root_dst) in &m.rw_binds {
        for (lock_src, _) in &m.ro_binds {
            let Ok(rel) = lock_src.strip_prefix(root_src) else {
                continue;
            };
            let mut prefix = PathBuf::new();
            let mut parts = rel.components().peekable();
            while let Some(part) = parts.next() {
                if parts.peek().is_none() {
                    break;
                }
                prefix.push(part);
                let pin = (root_src.join(&prefix), root_dst.join(&prefix));
                if !pins.contains(&pin) {
                    pins.push(pin);
                }
            }
        }
    }
    m.rw_binds.extend(pins);
}

/// Captured: claude 2.1.334, 2026-12-02 (`atm-sandbox-seat` v10–v11); lists checked against the names in this host's
/// `~/.claude` on 2026-12-02.
fn claude(
    m: &mut HarnessMounts,
    auth_dir: &Path,
    host_home: &Path,
    dir: &Path,
) -> Result<(), SandboxError> {
    seed_claude_json(auth_dir, host_home)?;
    m.rw_binds
        .push((auth_dir.to_path_buf(), auth_dir.to_path_buf()));
    // Unboxed sessions source their shell snapshot and session env from these: the box gets private empty ones.
    for name in ["shell-snapshots", "session-env"] {
        let dir = auth_dir.join(name);
        ensure(&dir, None)?;
        m.tmpfs_dirs.push(dir);
    }
    let dirs = [
        "plugins",
        "skills",
        "hooks",
        "agents",
        "commands",
        "output-styles",
        "rules",
        "workflows",
        "routines",
        "themes",
    ];
    let files = [
        ("CLAUDE.md", ""),
        ("settings.json", "{}"),
        ("settings.local.json", "{}"),
    ];
    // `local/` holds a local install's `claude` binary; `security/agent-sdk-venv` is a plugin's Python venv that host
    // hooks run. Neither is created as a placeholder: an empty one would break the host's own install or plugin.
    let optional = [
        "keybindings.json",
        "daemon.json",
        "local",
        "security/agent-sdk-venv",
    ];
    lock(m, auth_dir, auth_dir, &dirs, &files, &optional)?;
    lock_top_level(m, auth_dir, &[".sh", ".py", ".js"])?;
    lock_projects(m, auth_dir, dir)?;

    let mut scripts = Vec::new();

    // Whatever settings can execute: every word of the statusLine and hook commands naming a path inside auth_dir.
    // Inline shell in those commands is covered by the read-only settings files themselves.
    for file in ["settings.json", "settings.local.json"] {
        let Ok(text) = fs::read_to_string(auth_dir.join(file)) else {
            continue;
        };
        let Ok(settings) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        for command in settings_commands(&settings) {
            scripts.extend(command_paths(command, auth_dir, host_home, CLAUDE_WORDS)?);
        }
    }
    m.ro_binds
        .extend(scripts.into_iter().map(|p| (p.clone(), p)));

    m.envs
        .push(("CLAUDE_CONFIG_DIR".into(), path_env(auth_dir)));
    m.envs.push(("DISABLE_AUTOUPDATER".into(), "1".into()));
    Ok(())
}

/// Claude loads `projects/<encoded dir>/memory` into later sessions of that project, the owner's and the chief's
/// included. So `projects/` is locked whole, the box's own project folder is mounted writable again on top (its
/// transcripts), and that folder's `memory/`, created first so the box cannot start one, is locked on top of that
/// (owner via chief m689933; s3's option B, chief m690166). Encoding: every character other than an ASCII letter or
/// digit becomes `-`.
/// Captured: claude 2.1.334, the 477 folder names in this host's `~/.claude/projects`, 2026-12-02. UNVERIFIED that a
/// boxed claude writes transcripts only under its own launch folder's project; Task s9 checks.
fn lock_projects(m: &mut HarnessMounts, auth_dir: &Path, dir: &Path) -> Result<(), SandboxError> {
    let encoded: String = dir
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    // One level at a time, checking each, so a planted link never makes us create folders outside auth_dir.
    let mut path = auth_dir.to_path_buf();
    let mut level = |part: &Path| {
        path.push(part);
        ensure(&path, None)?;
        confined(&path, auth_dir)
    };
    let projects = level(Path::new("projects"))?;
    let own = level(Path::new(&encoded))?;
    let memory = level(Path::new("memory"))?;
    m.ro_binds.push((projects.clone(), projects));
    m.rw_after_ro.push((own.clone(), own));
    m.ro_last.push((memory.clone(), memory));
    Ok(())
}

/// With `CLAUDE_CONFIG_DIR` set, Claude keeps global state in `<auth_dir>/.claude.json`; without onboarding done and
/// project trust accepted there, every boxed start halts on the onboarding screen.
fn seed_claude_json(auth_dir: &Path, host_home: &Path) -> Result<(), SandboxError> {
    let target = auth_dir.join(".claude.json");
    if target.exists() {
        return Ok(());
    }
    let mut seed = Map::new();
    seed.insert("hasCompletedOnboarding".into(), Value::Bool(true));
    let host_state = fs::read_to_string(host_home.join(".claude.json")).ok();
    if let Some(Ok(Value::Object(host))) = host_state.map(|t| serde_json::from_str::<Value>(&t)) {
        let trusted: Map<String, Value> = host
            .get("projects")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(_, p)| p.get("hasTrustDialogAccepted") == Some(&Value::Bool(true)))
            .map(|(k, _)| (k.clone(), json!({"hasTrustDialogAccepted": true})))
            .collect();
        seed.insert("projects".into(), Value::Object(trusted));
    }
    // Never write through whatever (perhaps a planted link) already sits at the temp name.
    let tmp = auth_dir.join(".claude.json.atm-seed");
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(io_err(&tmp, e)),
        _ => {}
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| io_err(&tmp, e))?;
    let seed = Value::Object(seed).to_string();
    io::Write::write_all(&mut file, seed.as_bytes()).map_err(|e| io_err(&tmp, e))?;
    fs::rename(&tmp, &target).map_err(|e| io_err(&target, e))
}

/// `.statusLine.command` and `.hooks[][].hooks[].command`.
fn settings_commands(settings: &Value) -> Vec<&str> {
    let mut commands: Vec<&str> = settings
        .pointer("/statusLine/command")
        .and_then(Value::as_str)
        .into_iter()
        .collect();
    let events = settings.get("hooks").and_then(Value::as_object);
    for group in events.into_iter().flat_map(|e| e.values()) {
        for matcher in group.as_array().into_iter().flatten() {
            let hooks = matcher.get("hooks").and_then(Value::as_array);
            for hook in hooks.into_iter().flatten() {
                commands.extend(hook.get("command").and_then(Value::as_str));
            }
        }
    }
    commands
}

/// Words of `command` (split at whitespace and shell punctuation `;|&()<>`, backtick and `=`), unquoted and with `~/`,
/// `$HOME`, `${HOME}` and the harness's own name for `auth_dir` (`words.env`, as `$CLAUDE_CONFIG_DIR` and
/// `${CLAUDE_CONFIG_DIR}`) expanded, that name a path strictly inside `auth_dir`, each as the canonical path to lock
/// (see [`command_lock`]). A relative word is read from `words.base`, when there is one. A `command` that is one
/// path as it stands (a name with a space in it) is that path, and is not split.
fn command_paths(
    command: &str,
    auth_dir: &Path,
    host_home: &Path,
    words: Words,
) -> Result<Vec<PathBuf>, SandboxError> {
    let home = host_home.to_string_lossy();
    let config = auth_dir.to_string_lossy();
    let path = |word: &str| {
        let word: String = word.chars().filter(|c| !matches!(c, '"' | '\'')).collect();
        let word = expand_tilde(Path::new(&word), host_home)
            .to_string_lossy()
            .into_owned();
        let word = word
            .replace("${HOME}", &home)
            .replace("$HOME", &home)
            .replace(&format!("${{{}}}", words.env), &config)
            .replace(&format!("${}", words.env), &config);
        let path = match words.base {
            Some(base) if !word.is_empty() => base.join(&word),
            _ => PathBuf::from(&word),
        };
        path.is_absolute().then_some(path)
    };
    if let Some(whole) = path(command).filter(|whole| fs::symlink_metadata(whole).is_ok()) {
        return Ok(command_lock(&whole, auth_dir, words)?.into_iter().collect());
    }
    let mut locks = Vec::new();
    for word in command.split(|c: char| c.is_whitespace() || ";|&()<>`=".contains(c)) {
        if let Some(path) = path(word) {
            locks.extend(command_lock(&path, auth_dir, words)?);
        }
    }
    Ok(locks)
}

/// The path to lock for one command word, or `None` when the word does not reach into `auth_dir`, names what must
/// stay writable (one of `words.never_lock`; for a word that is only handed over, also what is inside one), or is
/// handed over and missing. Below the point where the word as written enters `auth_dir`, no component may be a link
/// and the word may hold no `..`: the box can repoint any link there after the start, and an unlockable link would
/// let it aim an owner's hook at a file it writes. Such words refuse the start. A word that is run and missing at
/// start gets an empty placeholder file, plus any missing folders above it, so the box cannot create it either
/// (chief m689865).
fn command_lock(
    path: &Path,
    auth_dir: &Path,
    words: Words,
) -> Result<Option<PathBuf>, SandboxError> {
    let refuse = |why: &str| {
        Err(SandboxError::ForbiddenPath {
            path: path.to_path_buf(),
            why: format!("hook command path {why} inside {}", auth_dir.display()),
        })
    };
    let parts: Vec<Component> = path.components().collect();
    let entry = (1..=parts.len()).find(|&n| {
        let prefix: PathBuf = parts.iter().take(n).collect();
        fs::canonicalize(prefix).is_ok_and(|p| p == auth_dir)
    });
    let Some(entry) = entry else {
        // Not spelled through auth_dir: lock where it lands, if that is inside (the link is out of the box's reach).
        if parts.contains(&Component::ParentDir) {
            let lands = fs::canonicalize(path).is_ok_and(|p| p.starts_with(auth_dir));
            return if lands {
                refuse("uses `..` to land")
            } else {
                Ok(None)
            };
        }
        return match fs::canonicalize(path) {
            Ok(full) if full.starts_with(auth_dir) && full != auth_dir => {
                command_lock(&full, auth_dir, words)
            }
            _ => Ok(None),
        };
    };
    let mut full = auth_dir.to_path_buf();
    let mut missing = false;
    for part in parts.iter().skip(entry) {
        let Component::Normal(name) = part else {
            return refuse("uses `..`");
        };
        full.push(name);
        if missing {
            continue;
        }
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_symlink() => return refuse("passes through a link"),
            Ok(_) => {}
            Err(_) => missing = true,
        }
    }
    let kept = |name: &&str| {
        let kept = auth_dir.join(name);
        full == kept || (!words.run && full.starts_with(kept))
    };
    if full == auth_dir || words.never_lock.iter().any(kept) || (missing && !words.run) {
        return Ok(None);
    }
    if missing {
        let parent = full.parent().unwrap_or(auth_dir);
        fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
        ensure(&full, Some(""))?;
    }
    confined(&full, auth_dir).map(Some)
}

/// Lists checked against the names in this host's `~/.codex` on 2026-12-02 (chief m689782). Known gap: codex writes
/// `memories_*.sqlite`, which carries content into later sessions, so it cannot be locked.
fn codex(m: &mut HarnessMounts, auth_dir: &Path) -> Result<(), SandboxError> {
    m.rw_binds
        .push((auth_dir.to_path_buf(), auth_dir.to_path_buf()));
    // As for claude: unboxed sessions source their shell snapshots, so the box gets private empty ones.
    let snapshots = auth_dir.join("shell_snapshots");
    ensure(&snapshots, None)?;
    m.tmpfs_dirs.push(snapshots);
    let files = [
        ("AGENTS.md", ""),
        ("instructions.md", ""),
        ("config.toml", ""),
        ("hooks.json", r#"{"hooks":{}}"#),
    ];
    let dirs = ["skills", "rules", "plugins", "packages"];
    lock(m, auth_dir, auth_dir, &dirs, &files, &[])?;
    // Top-level config profiles (e.g. `<name>.config.toml`) can name commands too.
    lock_top_level(m, auth_dir, &[".toml"])?;
    m.envs.push(("CODEX_HOME".into(), path_env(auth_dir)));
    Ok(())
}

/// The login is the owner's own `~/.freehand` (or the folder a seat names), writable as Claude's is: the sign-in
/// (`auth.json`) is replaced by rename at each token refresh, and sessions are written beside it. `FREEHAND_HOME`
/// names it. Locked is what Freehand reads from it as settings or instructions, or runs.
/// From freehand 0.1.5's source (`session.py`, `hooks.py`, `mcp.py`, `usercommands.py`, `workbench.py`) and docs,
/// 2026-12-12. Seen with a login that day: seven turns in a seat's box, none failed on a lock. Not seen: a sign-in
/// refresh in a box, or what each locked file does to a session.
/// - `config.json`: the commands of `hooks`, `mcp_servers` and `project_scripts`, the folders trusted to add skills
///   and commands (`projects`), and where model requests go (`gateway`, `api_base`);
/// - what those commands name inside the folder (see [`freehand_locks`]), as for Claude's hooks;
/// - `hooks/`: where its docs keep hook scripts;
/// - `AGENTS.md`: instructions for every session;
/// - `skills/` and `commands/`: skills and slash commands for every session.
///
/// Known gaps. The rest must stay writable for the box's own Freehand, and some of it can make the owner's own
/// Freehand run something:
/// - `sessions/<id>/config.json`: its `shell_environment_policy.set` (`PATH`, `LD_PRELOAD`) is applied when that
///   session is started again, and `freehand -c` picks the newest session of a folder; the session's `prompt.md`
///   and transcript are what the model is given then;
/// - `trash/`: a session restored from it comes back with its `config.json`;
/// - `snapshots/<folder>-<hash>`: a git repository per work folder, committed to before every turn, so a filter
///   set in its config runs then;
/// - `worktrees/<repository>/<branch>`: a work tree its workbench makes, trusted as the project is, so its
///   `AGENTS.md` and `.freehand/skills` and `commands` are loaded; and its `.git` file can be pointed at a git
///   folder the box wrote, whose filter (with a `.gitattributes`) runs when the workbench asks git for its state;
/// - `workspaces/<session>`: the folder of a session started without one, open to the same git filter;
/// - `mcp/*.sock`: the sockets of its running MCP servers, to call or to take the place of;
/// - `web.json`: the address and token of a running `freehand web`;
/// - `copilot-sdk/`: handed to the Copilot runtime as its home; what that runs from it is unread;
/// - a folder an MCP server's `env` names in a search list (`PATH`, `NODE_PATH`, `PYTHONPATH`,
///   `LD_LIBRARY_PATH`) and that is not there yet: the box can make it, and the server then runs or loads from it;
/// - the folder itself: Freehand writes the sign-in through a temporary file beside it
///   (`.auth.json.<pid>.tmp`, opened with `O_CREAT | O_TRUNC` and no `O_NOFOLLOW`; `runtime/auth.py`), and opens
///   `auth.lock` and `config.lock` for appending, so a link the box plants at one of those names makes the owner's
///   own Freehand overwrite, at its next token refresh, the file the link names.
///
/// And when a process outside the box renames another file over a locked file (such as Freehand's `save_setting`
/// replacing `config.json`), the kernel detaches the single-file read-only bind. `atm-launcher` watches the parent
/// directory with `inotify`, `SIGKILL`s the box on detach or queue overflow, and `atmd` notifies the owner to check
/// the replaced file. Residual race: because `inotify` is asynchronous, a microsecond scheduling window remains
/// between the host rename and `SIGKILL` landing in which a box racing that path could write the replacement.
/// Captured: bubblewrap 0.13.1 on Linux 7.3, 2026-12-11.
fn freehand(m: &mut HarnessMounts, auth_dir: &Path, host_home: &Path) -> Result<(), SandboxError> {
    m.rw_binds
        .push((auth_dir.to_path_buf(), auth_dir.to_path_buf()));
    let files = [("config.json", "{}"), ("AGENTS.md", "")];
    let dirs = ["skills", "commands", "hooks"];
    lock(m, auth_dir, auth_dir, &dirs, &files, &[])?;
    let settings = fs::read_to_string(auth_dir.join("config.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    if let Some(settings) = settings {
        let scripts = freehand_locks(&settings, auth_dir, host_home)?;
        m.ro_binds
            .extend(scripts.into_iter().map(|p| (p.clone(), p)));
    }
    m.envs.push(("FREEHAND_HOME".into(), path_env(auth_dir)));
    Ok(())
}

/// The paths inside `auth_dir` that `config.json` has Freehand run or hand to what it runs.
/// Run, so locked even when missing: each word of a `hooks` event's command lines (a string or an object with
/// `command`, alone or in a list) and of a `project_scripts` command, and an `mcp_servers` entry's `command`.
/// Handed to a server, so locked where they exist: its `args`, its `env` values (each part of a `:` list) and its
/// `cwd`. A server is started in its `cwd`, so its relative arguments, and a relative command holding a `/`, are
/// read from there. In all of these only `~/`, `$HOME` and `$FREEHAND_HOME` are expanded: Freehand puts any
/// `${NAME}` of its own environment into an `env` value, and a path spelled through another name is not seen.
/// From freehand 0.1.5's `hooks.py`, `workbench.py` and `mcp.py` (`Popen(argv, env=, cwd=)`), 2026-12-12.
fn freehand_locks(
    settings: &Value,
    auth_dir: &Path,
    host_home: &Path,
) -> Result<Vec<PathBuf>, SandboxError> {
    fn command(entry: &Value) -> Option<&str> {
        entry.as_str().or_else(|| entry.get("command")?.as_str())
    }
    fn each<'a>(settings: &'a Value, key: &str) -> Vec<&'a Value> {
        let entries = settings.get(key).and_then(Value::as_object);
        entries.into_iter().flat_map(|e| e.values()).collect()
    }
    let handed = Words {
        env: "FREEHAND_HOME",
        never_lock: &FREEHAND_NEVER_LOCK,
        run: false,
        base: None,
    };
    let run = Words {
        run: true,
        ..handed
    };
    let mut lines = Vec::new();
    for event in each(settings, "hooks") {
        match event.as_array() {
            Some(entries) => lines.extend(entries.iter().filter_map(command)),
            None => lines.extend(command(event)),
        }
    }
    for scripts in each(settings, "project_scripts") {
        let scripts = scripts.as_array().into_iter().flatten();
        lines.extend(scripts.filter_map(|script| script.get("command")?.as_str()));
    }
    let mut locks = Vec::new();
    for line in lines {
        locks.extend(command_paths(line, auth_dir, host_home, run)?);
    }
    for server in each(settings, "mcp_servers") {
        let text = |key: &str| server.get(key).and_then(Value::as_str);
        let cwd = text("cwd").map(Path::new).filter(|cwd| cwd.is_absolute());
        if let Some(command) = text("command") {
            // Without a `/` it is looked for on `PATH`, not in `cwd`.
            let base = cwd.filter(|_| command.contains('/'));
            let words = Words { base, ..run };
            locks.extend(command_paths(command, auth_dir, host_home, words)?);
        }
        let args = server.get("args").and_then(Value::as_array);
        for arg in args.into_iter().flatten().filter_map(Value::as_str) {
            let words = Words {
                base: cwd,
                ..handed
            };
            locks.extend(command_paths(arg, auth_dir, host_home, words)?);
        }
        let env = server.get("env").and_then(Value::as_object);
        let env = env.into_iter().flat_map(|env| env.values());
        let env = env
            .filter_map(Value::as_str)
            .flat_map(|value| value.split(':'));
        for word in env.chain(text("cwd")) {
            locks.extend(command_paths(word, auth_dir, host_home, handed)?);
        }
    }
    Ok(locks)
}

/// Captured: pi 1.6.1, 2026-12-02 (`atm-sandbox-seat` v10–v11); lists checked against the names in this host's
/// `~/.pi/agent` on 2026-12-02. `auth_dir` is always mounted at `~/.pi`. `bin` holds downloaded tools and `git` holds
/// packages installed from git. `SYSTEM.md` and `models.json` get no placeholder: an empty one would change the host's
/// own system prompt or model list. `mcp.json` names commands the owner's own pi runs (chief m692144), so its
/// placeholder holds the empty form, which pi reads as no servers.
/// Known limits (pi 1.6.1 `docs/configuration.md`, `docs/providers.md`, `docs/models-configuration.md`, 2026-12-03):
/// `auth.json` stays writable for token refresh, though a key in it may be a `"!command"` pi runs; a missing
/// `models.json` can be created by the box, and its `apiKey` may be a `"!command"` too; `mcp-auth.json` (MCP sign-in
/// tokens) stays readable and writable outside seats.
fn pi(m: &mut HarnessMounts, auth_dir: &Path, host_home: &Path) -> Result<(), SandboxError> {
    let agent = auth_dir.join("agent");
    ensure(&agent, None)?;
    let agent = confined(&agent, auth_dir)?;
    let pi_home = host_home.join(".pi");
    m.rw_binds.push((auth_dir.to_path_buf(), pi_home.clone()));
    if let Some(shared) = shared_login_dir(&agent, host_home)? {
        m.rw_binds.push((shared.clone(), shared));
    }
    lock(
        m,
        &agent,
        &pi_home.join("agent"),
        &[
            "packages",
            "skills",
            "extensions",
            "bin",
            "git",
            "npm", // Pi installs executable extension code here too.
            "prompts",
            "themes",
        ],
        &[
            ("APPEND_SYSTEM.md", ""),
            ("AGENTS.md", ""),
            ("settings.json", "{}"),
            ("trust.json", "{}"),
            ("mcp.json", PI_NO_MCPS),
        ],
        &["models-store.json", "models.json", "SYSTEM.md"],
    )?;
    let versions = host_home.join(".local/share/pi-versions");
    if let Ok(found) = fs::canonicalize(&versions) {
        m.ro_binds.push((found, versions));
    }
    Ok(())
}

/// When `agent/auth.json` is a link, pi's lock and token refresh need its folder writable too. The box can rewrite
/// that link, so it may only lead (after every hop) into [`SHARED_PI_LOGIN`]; anything else refuses the start, so
/// tampering is seen rather than skipped. `None` when `auth.json` is not a link.
fn shared_login_dir(agent: &Path, host_home: &Path) -> Result<Option<PathBuf>, SandboxError> {
    let link = agent.join("auth.json");
    let is_link = fs::symlink_metadata(&link).is_ok_and(|meta| meta.file_type().is_symlink());
    if !is_link {
        return Ok(None);
    }
    let hop = agent.join(fs::read_link(&link).map_err(|e| io_err(&link, e))?);
    let target = match fs::canonicalize(&link) {
        Ok(target) => Some(target),
        // Not logged in yet: the link names a file pi will create. A dangling chain is never followed.
        Err(_) if fs::symlink_metadata(&hop).is_err() => {
            let parent = hop.parent().and_then(|p| fs::canonicalize(p).ok());
            parent.map(|p| p.join(hop.file_name().unwrap_or_default()))
        }
        Err(_) => None,
    };
    let root = fs::canonicalize(host_home.join(SHARED_PI_LOGIN)).ok();
    let parent = target.as_deref().and_then(Path::parent);
    match parent {
        Some(parent) if root.as_deref() == Some(parent) => Ok(Some(parent.to_path_buf())),
        _ => Err(SandboxError::ForbiddenPath {
            path: link,
            why: format!(
                "pi login link points to {}; it may only point into ~/{SHARED_PI_LOGIN}",
                target.as_deref().unwrap_or(&hop).display()
            ),
        }),
    }
}

/// Creates missing `dirs`, and `files` with their placeholder text, under `src`, then locks them plus whichever
/// `optional` entries exist,
/// each mounted at the same name under `dst`. A dangling link counts as present, so it is refused, not skipped.
fn lock(
    m: &mut HarnessMounts,
    src: &Path,
    dst: &Path,
    dirs: &[&str],
    files: &[(&str, &str)],
    optional: &[&str],
) -> Result<(), SandboxError> {
    for name in dirs {
        ensure(&src.join(name), None)?;
    }
    for (name, text) in files {
        ensure(&src.join(name), Some(text))?;
    }
    let present = optional
        .iter()
        .filter(|name| fs::symlink_metadata(src.join(name)).is_ok());
    let files = files.iter().map(|(name, _)| name);
    for name in dirs.iter().chain(files).chain(present) {
        // Mount the path that was checked, not one a link swapped in since.
        let checked = confined(&src.join(name), src)?;
        m.ro_binds.push((checked, dst.join(name)));
    }
    Ok(())
}

/// Locks every top-level non-dot entry of `dir` ending in one of `exts`, matching a shell glob.
fn lock_top_level(m: &mut HarnessMounts, dir: &Path, exts: &[&str]) -> Result<(), SandboxError> {
    let entries = fs::read_dir(dir).map_err(|e| io_err(dir, e))?;
    let mut found: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            !name.starts_with('.') && exts.iter().any(|ext| name.ends_with(ext))
        })
        .collect();
    found.sort();
    for path in found {
        let checked = confined(&path, dir)?;
        m.ro_binds.push((checked, path));
    }
    Ok(())
}

/// `path` (spelled below canonical `root`) itself, refusing it when it is or passes through a link (even a dangling
/// one, or one that stays inside `root`). `root`'s contents are writable by the boxed agent: a link out could mount
/// host secrets into its next box, and any link could be repointed after the start, since only its target is locked.
fn confined(path: &Path, root: &Path) -> Result<PathBuf, SandboxError> {
    let refuse = |why: String| SandboxError::ForbiddenPath {
        path: path.to_path_buf(),
        why,
    };
    let canonical =
        fs::canonicalize(path).map_err(|e| refuse(format!("unresolvable link: {e}")))?;
    if canonical != path || !canonical.starts_with(root) {
        let why = format!("is or passes through a link (to {})", canonical.display());
        return Err(refuse(why));
    }
    Ok(canonical)
}

/// Creates an empty dir (`None`) or a file holding `text` unless something (even a dangling link) is already there.
fn ensure(path: &Path, file: Option<&str>) -> Result<(), SandboxError> {
    if fs::symlink_metadata(path).is_ok() {
        return Ok(());
    }
    let made = match file {
        None => fs::create_dir(path),
        Some(text) => fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .and_then(|mut f| io::Write::write_all(&mut f, text.as_bytes())),
    };
    match made {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(io_err(path, e)),
        _ => Ok(()),
    }
}

/// Where a box sees its login folder: pi's at `~/.pi` whatever its host path; the others where they are.
pub(crate) fn boxed_login(kind: HarnessKind, auth_dir: &Path, host_home: &Path) -> PathBuf {
    match kind {
        HarnessKind::Pi => host_home.join(".pi"),
        _ => auth_dir.to_path_buf(),
    }
}

pub fn default_auth_dir(kind: HarnessKind, host_home: &Path) -> Result<PathBuf, SandboxError> {
    canonical_dir(&default_auth_path(kind, host_home))
}

pub(crate) fn default_auth_path(kind: HarnessKind, host_home: &Path) -> PathBuf {
    host_home.join(match kind {
        HarnessKind::Claude => ".claude",
        HarnessKind::Pi => ".pi",
        HarnessKind::Codex => ".codex",
        HarnessKind::Agy => ".gemini/antigravity-cli",
        HarnessKind::Freehand => ".freehand",
    })
}

fn canonical_dir(path: &Path) -> Result<PathBuf, SandboxError> {
    let missing = |why: String| SandboxError::MissingDir {
        path: path.to_path_buf(),
        why,
    };
    let dir = fs::canonicalize(path).map_err(|e| missing(e.to_string()))?;
    if !dir.is_dir() {
        return Err(missing("not a directory".into()));
    }
    Ok(dir)
}

fn path_env(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn io_err(path: &Path, e: io::Error) -> SandboxError {
    SandboxError::io(path, e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::fs;
    use std::os::unix::fs::symlink;

    /// A temp root under `target/`, not `/tmp`: auth dirs under `/tmp` are refused.
    struct Env {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        home: PathBuf,
        state: PathBuf,
        work: PathBuf,
    }

    fn env() -> Env {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/harness-tests");
        fs::create_dir_all(&base).unwrap();
        let tmp = tempfile::tempdir_in(&base).unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let home = root.join("home");
        let state = root.join("state");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(state.join("run")).unwrap();
        let work = root.join("work.d/my_proj");
        fs::create_dir_all(&work).unwrap();
        Env {
            _tmp: tmp,
            root,
            home,
            state,
            work,
        }
    }

    // Ordinary harness fixtures keep their settings in the state folder.
    fn prepare_harness(
        kind: HarnessKind,
        home: &Path,
        auth_override: Option<&Path>,
        state: &Path,
        dir: &Path,
        mask_personal: bool,
    ) -> Result<HarnessMounts, SandboxError> {
        let login = mount_login(kind, home, auth_override, &Paths::at(state))?;
        super::prepare_harness(kind, home, &login, dir, mask_personal)
    }

    #[test]
    fn default_login_may_not_contain_atm_config() {
        let e = env();
        let login = e.home.join(".claude");
        fs::create_dir(&login).unwrap();
        let paths = Paths::resolve(None, Some(e.home.clone().into()), Some(login.into()));
        let err = mount_login(HarnessKind::Claude, &e.home, None, &paths).unwrap_err();
        assert!(err.to_string().contains("atm config folder"), "{err}");
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn ro_dsts(m: &HarnessMounts) -> Vec<PathBuf> {
        m.ro_binds.iter().map(|(_, dst)| dst.clone()).collect()
    }

    fn all_paths(m: &HarnessMounts) -> Vec<PathBuf> {
        let binds = m.rw_binds.iter().chain(&m.ro_binds);
        binds
            .flat_map(|(src, dst)| [src.clone(), dst.clone()])
            .chain(m.tmpfs_dirs.iter().cloned())
            .collect()
    }

    fn env_var<'a>(m: &'a HarnessMounts, key: &str) -> Option<&'a str> {
        let mut found = m.envs.iter().filter(|(k, _)| k == key);
        found.next().map(|(_, v)| v.as_str())
    }

    #[test]
    fn claude_seeds_onboarding_creates_placeholders_and_locks_hook_scripts() {
        let e = env();
        let cdir = e.home.join(".claude");
        write(
            &e.home.join(".claude.json"),
            &json!({
                "oauthAccount": {"emailAddress": "someone@example.com"},
                "projects": {
                    "/trusted": {"hasTrustDialogAccepted": true, "history": ["x"]},
                    "/untrusted": {"hasTrustDialogAccepted": false},
                    "/unknown": {}
                }
            })
            .to_string(),
        );
        write(
            &cdir.join("settings.json"),
            &json!({
                "statusLine": {"type": "command", "command": "bash \"$CLAUDE_CONFIG_DIR/my-status.sh\""},
                "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [
                    {"type": "command", "command": "'~/.claude/bin/guard' --strict /etc/passwd"},
                    {"type": "command", "command": "cat ${HOME}/.claude/.credentials.json ${CLAUDE_CONFIG_DIR}/.claude.json"},
                    {"type": "command", "command": "true;$CLAUDE_CONFIG_DIR/bin/semi&&X=~/.claude/bin/assigned"}
                ]}]}
            })
            .to_string(),
        );
        write(
            &cdir.join("settings.local.json"),
            &json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "$HOME/.claude/local-hook"}]}]}})
                .to_string(),
        );
        write(&cdir.join("my-status.sh"), "#!/bin/sh\n");
        write(&cdir.join("bin/guard"), "#!/bin/sh\n");
        write(&cdir.join("local-hook"), "#!/bin/sh\n");
        write(&cdir.join("notify.py"), "");
        write(&cdir.join(".hidden.sh"), "");
        write(&cdir.join(".credentials.json"), "{}");
        write(&cdir.join("bin/semi"), "");
        write(&cdir.join("bin/assigned"), "");
        write(&cdir.join("local/claude"), "");
        write(&cdir.join("security/agent-sdk-venv/bin/python"), "");
        write(&cdir.join("security/log.txt"), "");

        let m =
            prepare_harness(HarnessKind::Claude, &e.home, None, &e.state, &e.work, false).unwrap();

        let seeded: Value =
            serde_json::from_str(&fs::read_to_string(cdir.join(".claude.json")).unwrap()).unwrap();
        assert_eq!(
            seeded,
            json!({"hasCompletedOnboarding": true, "projects": {"/trusted": {"hasTrustDialogAccepted": true}}})
        );
        assert!(!cdir.join(".claude.json.atm-seed").exists());

        let placeholders = [
            "plugins",
            "skills",
            "hooks",
            "agents",
            "commands",
            "output-styles",
            "rules",
            "workflows",
            "routines",
            "themes",
        ];
        for d in placeholders {
            assert!(cdir.join(d).is_dir(), "{d} placeholder");
        }
        assert!(cdir.join("CLAUDE.md").is_file());

        let ro = ro_dsts(&m);
        let locked = placeholders.iter().chain(&[
            "CLAUDE.md",
            "settings.json",
            "settings.local.json",
            "my-status.sh",
            "notify.py",
            "bin/guard",
            "local-hook",
            "bin/semi",
            "local",
            "security/agent-sdk-venv",
        ]);
        for name in locked {
            assert!(ro.contains(&cdir.join(name)), "{name} locked: {ro:?}");
        }
        assert!(ro.contains(&cdir.join("bin/assigned")), "word after =");
        assert!(
            !ro.contains(&cdir.join("security")),
            "plugin logs stay writable"
        );
        for name in [".credentials.json", ".claude.json", ".hidden.sh"] {
            assert!(!ro.contains(&cdir.join(name)), "{name} must stay writable");
        }
        assert!(!ro.contains(&PathBuf::from("/etc/passwd")));
        assert!(m.ro_binds.iter().all(|(src, dst)| src == dst));
        let mut sorted = ro.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), ro.len(), "no duplicate locks");

        // Folders holding nested locks are pinned so they cannot be renamed away.
        let pins = [cdir.clone(), cdir.join("security"), cdir.join("bin")];
        let rw = m
            .rw_binds
            .iter()
            .filter(|(src, _)| !src.starts_with(cdir.join("projects")));
        assert_eq!(
            rw.cloned().collect::<Vec<_>>(),
            pins.map(|p| (p.clone(), p))
        );
        assert_eq!(
            m.tmpfs_dirs,
            vec![cdir.join("shell-snapshots"), cdir.join("session-env")]
        );
        assert!(m.tmpfs_dirs.iter().all(|d| d.is_dir()));
        assert_eq!(env_var(&m, "CLAUDE_CONFIG_DIR"), cdir.to_str());
        assert_eq!(env_var(&m, "DISABLE_AUTOUPDATER"), Some("1"));
        assert_eq!(m.active_login, cdir);

        // An existing `.claude.json` is never replaced.
        write(&cdir.join(".claude.json"), r#"{"mine":1}"#);
        prepare_harness(HarnessKind::Claude, &e.home, None, &e.state, &e.work, false).unwrap();
        assert_eq!(
            fs::read_to_string(cdir.join(".claude.json")).unwrap(),
            r#"{"mine":1}"#
        );
    }

    #[test]
    fn claude_seed_without_readable_home_state_is_onboarding_only() {
        let e = env();
        fs::create_dir(e.home.join(".claude")).unwrap();
        prepare_harness(HarnessKind::Claude, &e.home, None, &e.state, &e.work, false).unwrap();
        let text = fs::read_to_string(e.home.join(".claude/.claude.json")).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({"hasCompletedOnboarding": true})
        );
        // Absent settings get `{}` placeholders, locked so the box cannot plant hooks in them later.
        let m =
            prepare_harness(HarnessKind::Claude, &e.home, None, &e.state, &e.work, false).unwrap();
        for name in ["settings.json", "settings.local.json"] {
            let p = e.home.join(".claude").join(name);
            assert_eq!(fs::read_to_string(&p).unwrap(), "{}", "{name}");
            assert!(ro_dsts(&m).contains(&p), "{name}");
        }
    }

    #[test]
    fn claude_rollover_auth_dir_sets_claude_config_dir_and_custom_grant() {
        let e = env();
        fs::create_dir(e.home.join(".claude")).unwrap();
        let b = e.home.join(".claude-b");
        write(&b.join("settings.json"), "{}");

        let m = prepare_harness(
            HarnessKind::Claude,
            &e.home,
            Some(Path::new("~/.claude-b")),
            &e.state,
            &e.work,
            false,
        )
        .unwrap();

        assert_eq!(m.active_login, b);
        assert_eq!(m.rw_binds[0], (b.clone(), b.clone()));
        assert_eq!(env_var(&m, "CLAUDE_CONFIG_DIR"), b.to_str());
        assert!(ro_dsts(&m).contains(&b.join("settings.json")));
        assert!(all_paths(&m).iter().all(|p| p.starts_with(&b)), "{m:?}");
        assert!(b.join(".claude.json").is_file());
        assert!(!e.home.join(".claude/.claude.json").exists());

        // The same folder given as an absolute path through a symlink is the same canonical grant.
        symlink(&b, e.root.join("b-link")).unwrap();
        let m = prepare_harness(
            HarnessKind::Claude,
            &e.home,
            Some(&e.root.join("b-link")),
            &e.state,
            &e.work,
            false,
        )
        .unwrap();
        assert_eq!(m.active_login, b);

        for missing in ["~/.claude-c", "~/.claude-b/settings.json"] {
            let err = prepare_harness(
                HarnessKind::Claude,
                &e.home,
                Some(Path::new(missing)),
                &e.state,
                &e.work,
                false,
            )
            .unwrap_err();
            assert!(
                matches!(err, SandboxError::MissingDir { .. }),
                "{missing}: {err}"
            );
        }
    }

    #[test]
    fn pi_follows_symlinked_auth_json_parent_and_locks_extensions_and_settings() {
        let e = env();
        let pi = e.home.join(".pi");
        let agent = pi.join("agent");
        write(&agent.join("settings.json"), "{}");
        fs::create_dir(agent.join("extensions")).unwrap();
        let shared = e.home.join(".local/share/atm-sandbox/shared/pi-auth");
        write(&shared.join("auth.json"), "{}");
        symlink(shared.join("auth.json"), agent.join("auth.json")).unwrap();
        let versions = e.home.join(".local/share/pi-versions");
        fs::create_dir_all(&versions).unwrap();

        let m = prepare_harness(HarnessKind::Pi, &e.home, None, &e.state, &e.work, false).unwrap();

        assert_eq!(
            m.rw_binds,
            vec![
                (pi.clone(), pi.clone()),
                (shared.clone(), shared.clone()),
                (agent.clone(), agent.clone()), // pinned: every pi lock sits below it
            ]
        );
        for d in ["packages", "skills", "extensions"] {
            assert!(agent.join(d).is_dir(), "{d} placeholder");
        }
        assert!(agent.join("APPEND_SYSTEM.md").is_file());
        assert_eq!(fs::read_to_string(agent.join("trust.json")).unwrap(), "{}");
        // Every pi box, seat or not: the box can neither plant MCP servers nor change the owner's (chief m692144).
        assert_eq!(
            fs::read_to_string(agent.join("mcp.json")).unwrap(),
            r#"{"mcpServers":{}}"#
        );
        assert!(!agent.join("mcp-auth.json").exists(), "a seat-only mask");
        assert_eq!(fs::read_to_string(agent.join("AGENTS.md")).unwrap(), "");
        for name in [
            "settings.json",
            "APPEND_SYSTEM.md",
            "AGENTS.md",
            "trust.json",
            "mcp.json",
            "packages",
            "skills",
            "extensions",
            "bin",
            "git",
            "npm",
            "prompts",
            "themes",
        ] {
            assert!(agent.join(name).exists(), "{name} placeholder");
            let p = agent.join(name);
            assert!(m.ro_binds.contains(&(p.clone(), p)), "{name}: {m:?}");
        }
        for absent in ["models-store.json", "models.json", "SYSTEM.md"] {
            assert!(!agent.join(absent).exists(), "{absent}: no placeholder");
            assert!(!ro_dsts(&m).contains(&agent.join(absent)), "{absent}");
        }
        assert!(!ro_dsts(&m).contains(&agent.join("auth.json")));
        assert!(m.ro_binds.contains(&(versions.clone(), versions.clone())));
        assert!(m.tmpfs_dirs.is_empty() && m.envs.is_empty());

        // A rollover profile is mounted at ~/.pi, and its locks map to their ~/.pi paths.
        let b = e.home.join("profiles/pi-b");
        write(&b.join("agent/models-store.json"), "{}");
        write(&b.join("agent/auth.json"), "{}");
        let m =
            prepare_harness(HarnessKind::Pi, &e.home, Some(&b), &e.state, &e.work, false).unwrap();
        assert_eq!(m.active_login, b);
        let pinned = (b.join("agent"), agent.clone());
        assert_eq!(
            m.rw_binds,
            vec![(b.clone(), pi.clone()), pinned],
            "plain auth.json"
        );
        for name in ["models-store.json", "extensions", "APPEND_SYSTEM.md"] {
            let pair = (b.join("agent").join(name), agent.join(name));
            assert!(m.ro_binds.contains(&pair), "{name}: {m:?}");
        }

        // Not logged in yet: a dangling link straight into the shared login still mounts it.
        let c = e.home.join("profiles/pi-c");
        fs::create_dir_all(c.join("agent")).unwrap();
        symlink(shared.join("new.json"), c.join("agent/auth.json")).unwrap();
        let m =
            prepare_harness(HarnessKind::Pi, &e.home, Some(&c), &e.state, &e.work, false).unwrap();
        assert_eq!(m.rw_binds[1], (shared.clone(), shared.clone()));
        assert!(
            c.join("agent/settings.json").is_file(),
            "settings placeholder"
        );
        assert_eq!(
            fs::read_to_string(c.join("agent/settings.json")).unwrap(),
            "{}"
        );

        // Any other link target refuses the start, naming where it points.
        write(&e.home.join(".ssh/auth.json"), "{}");
        write(&b.join("agent/real-auth.json"), "{}");
        symlink(e.home.join(".ssh/auth.json"), shared.join("hop.json")).unwrap();
        symlink(
            e.home.join("gone/auth.json"),
            shared.join("dangling-hop.json"),
        )
        .unwrap();
        let refused = [
            e.home.join(".ssh/auth.json"),    // a forbidden folder
            e.home.join("git/auth.json"),     // anywhere else, even dangling
            shared.join("hop.json"),          // inside pi-auth, then out again
            shared.join("dangling-hop.json"), // a dangling chain out of pi-auth
            b.join("agent/real-auth.json"),   // inside its own auth_dir
        ];
        for (i, target) in refused.iter().enumerate() {
            let d = e.home.join(format!("profiles/pi-refused-{i}"));
            fs::create_dir_all(d.join("agent")).unwrap();
            symlink(target, d.join("agent/auth.json")).unwrap();
            let err = prepare_harness(HarnessKind::Pi, &e.home, Some(&d), &e.state, &e.work, false)
                .unwrap_err();
            let SandboxError::ForbiddenPath { path, why } = err else {
                panic!("{}: {err}", target.display())
            };
            assert_eq!(path, d.join("agent/auth.json"));
            assert!(why.contains("pi-auth"), "{why}");
        }

        // No shared login folder on this host: a link cannot be honoured.
        fs::remove_dir_all(e.home.join(".local/share/atm-sandbox")).unwrap();
        let err =
            prepare_harness(HarnessKind::Pi, &e.home, None, &e.state, &e.work, false).unwrap_err();
        assert!(matches!(err, SandboxError::ForbiddenPath { .. }), "{err}");
    }

    #[test]
    fn auth_override_refuses_ssh_and_state_root() {
        let e = env();
        fs::create_dir(e.home.join(".claude")).unwrap();
        for d in [".ssh", ".config/gh", ".local/state/atm", ".cargo"] {
            fs::create_dir_all(e.home.join(d)).unwrap();
        }
        fs::create_dir_all(e.state.join("agents")).unwrap();
        symlink(e.home.join(".ssh"), e.home.join("work")).unwrap();

        let refused = [
            PathBuf::from("~/.ssh"),
            PathBuf::from("~/work"),
            PathBuf::from("~/.config/gh"),
            PathBuf::from("~/.config"),
            PathBuf::from("~/.local/state/atm"),
            PathBuf::from("~/.cargo"),
            PathBuf::from("~"),
            e.home.clone(),
            e.root.clone(),
            e.state.clone(),
            e.state.join("agents"),
            e.state.join("run"),
            PathBuf::from("/"),
            PathBuf::from("/tmp"),
            PathBuf::from("/var/tmp"),
            PathBuf::from("relative/dir"),
        ];
        for path in refused {
            let err = prepare_harness(
                HarnessKind::Claude,
                &e.home,
                Some(&path),
                &e.state,
                &e.work,
                false,
            )
            .unwrap_err();
            assert!(
                matches!(err, SandboxError::ForbiddenPath { .. }),
                "{}: {err}",
                path.display()
            );
        }
        assert!(!e.home.join(".ssh/.claude.json").exists());
        assert!(!e.home.join(".ssh/hooks").exists());
    }

    #[test]
    fn freehand_locks_settings_and_what_they_run_while_keeping_the_login_rw() {
        let e = env();
        let err = prepare_harness(
            HarnessKind::Freehand,
            &e.home,
            None,
            &e.state,
            &e.work,
            false,
        )
        .unwrap_err();
        assert!(matches!(err, SandboxError::MissingDir { .. }));

        // The default login is the owner's own folder, as for Claude.
        let login = e.home.join(".freehand");
        write(&login.join("auth.json"), "{}");
        write(&login.join("sessions/s1/config.json"), "{}");
        write(&login.join("bin/check.sh"), "#!/bin/sh\n");
        write(&login.join("servers/files.js"), "");
        write(&login.join("servers/notes/conf/notes.json"), "{}");
        write(&login.join("servers/lib/index.js"), "");
        write(&login.join("My Tools/server"), "");
        write(&login.join("unnamed.sh"), "");
        let settings = json!({
            "model": "m",
            "hooks": {
                "pre_bash": [{"command": "~/.freehand/bin/check.sh --strict /etc/passwd", "timeout_s": 10}],
                "post_bash": [
                    "sh $FREEHAND_HOME/later.sh; cat ${FREEHAND_HOME}/auth.json",
                    "ls ~/.freehand/sessions"
                ],
                "post_turn": "$HOME/.freehand/notify/done.py",
                "on_session_start": {"command": "~/elsewhere.sh"}
            },
            "mcp_servers": {
                "files": {
                    "command": "node",
                    "args": [
                        login.join("servers/files.js"),
                        "--root",
                        "/srv",
                        login.join("servers/data"),
                        login.join("sessions/s1/config.json"),
                        login.join("trash/s0")
                    ],
                    "env": {
                        "NODE_PATH": format!("/usr/lib/node:{}", login.join("servers/lib").display()),
                        "CACHE": login.join("servers/cache"),
                        "LEVEL": 3
                    }
                },
                // Started in its folder: its command and its arguments are read from there.
                "notes": {
                    "command": "./bin/notes",
                    "args": ["--config=conf/notes.json", "state"],
                    "cwd": login.join("servers/notes")
                },
                "search": {"command": "npx", "args": ["-y", "search"], "cwd": login.join("servers/notes")},
                // A command in a folder Freehand writes, and one whose name holds a space.
                "socket": {"command": login.join("mcp/srv.py")},
                "tools": {"command": login.join("My Tools/server")},
                "docs": {"url": "https://example.com/mcp"}
            },
            "project_scripts": {"/proj": [{"name": "test", "command": "~/.freehand/run/test.sh", "setup": false}]}
        })
        .to_string();
        write(&login.join("config.json"), &settings);
        let m = prepare_harness(
            HarnessKind::Freehand,
            &e.home,
            None,
            &e.state,
            &e.work,
            false,
        )
        .unwrap();
        assert_eq!(env_var(&m, "FREEHAND_HOME"), login.to_str());
        assert_eq!(m.active_login, login);
        let ro = ro_dsts(&m);
        for name in ["config.json", "AGENTS.md", "skills", "commands", "hooks"] {
            assert!(login.join(name).exists(), "{name} placeholder");
            assert!(ro.contains(&login.join(name)), "{name}");
        }
        assert_eq!(
            fs::read_to_string(login.join("config.json")).unwrap(),
            settings,
            "the settings there are locked as they are"
        );
        assert_eq!(fs::read_to_string(login.join("AGENTS.md")).unwrap(), "");
        // What the settings run inside the folder: a hook as an object, in a list and alone, a project script and an
        // MCP server's command: read from the server's folder, in a folder Freehand writes, or one path though its
        // name holds a space. A missing one gets a locked placeholder.
        let run = [
            "bin/check.sh",
            "later.sh",
            "notify/done.py",
            "run/test.sh",
            "servers/notes/bin/notes",
            "mcp/srv.py",
            "My Tools/server",
        ];
        for name in run {
            assert!(login.join(name).is_file(), "{name} placeholder");
            assert!(ro.contains(&login.join(name)), "{name}: {ro:?}");
        }
        // What a server is handed and is there: an argument, one read from its folder, a part of a `:` list in its
        // environment, and its folder.
        let handed = [
            "servers/files.js",
            "servers/notes/conf/notes.json",
            "servers/lib",
            "servers/notes",
        ];
        for name in handed {
            assert!(ro.contains(&login.join(name)), "{name}: {ro:?}");
        }
        assert_eq!(ro.len(), 5 + run.len() + handed.len(), "{ro:?}");
        assert!(m.ro_binds.iter().all(|(src, dst)| src == dst));
        // What a server is handed and is not there yet is left for it to make.
        for name in ["servers/data", "servers/cache", "servers/notes/state"] {
            assert!(!login.join(name).exists(), "{name} is not created");
        }
        let on_path = login.join("servers/notes/npx");
        assert!(
            !on_path.exists(),
            "a command found on PATH is not in the server's folder"
        );
        // What Freehand itself writes stays writable, with all inside it, whatever names it.
        let kept = [
            "auth.json",
            "sessions",
            "sessions/s1/config.json",
            "unnamed.sh",
        ];
        for name in kept {
            assert!(!ro.contains(&login.join(name)), "{name} stays writable");
        }
        assert!(!login.join("trash").exists(), "nothing is created there");
        assert!(
            !login.join("My").exists(),
            "a name with a space is not cut in two"
        );
        assert!(!e.home.join("elsewhere.sh").exists());
        // Folders holding nested locks are pinned so they cannot be renamed away.
        let pins = [
            "",
            "bin",
            "notify",
            "run",
            "servers",
            "servers/notes",
            "servers/notes/bin",
            "servers/notes/conf",
            "mcp",
            "My Tools",
        ]
        .map(|name| login.join(name));
        let mut rw: Vec<PathBuf> = m.rw_binds.iter().map(|(src, _)| src.clone()).collect();
        rw.sort();
        let mut pins = pins.to_vec();
        pins.sort();
        assert_eq!(rw, pins);
        assert!(m.tmpfs_dirs.is_empty() && m.masks.is_empty());

        // Another login folder is found through FREEHAND_HOME, and a missing settings file reads as none.
        let other = e.home.join(".freehand-b");
        fs::create_dir_all(&other).unwrap();
        let m = prepare_harness(
            HarnessKind::Freehand,
            &e.home,
            Some(&other),
            &e.state,
            &e.work,
            false,
        )
        .unwrap();
        assert_eq!(m.rw_binds, vec![(other.clone(), other.clone())]);
        assert_eq!(env_var(&m, "FREEHAND_HOME"), other.to_str());
        assert_eq!(fs::read_to_string(other.join("config.json")).unwrap(), "{}");
        assert_eq!(ro_dsts(&m).len(), 5);

        // A command path behind a link inside the folder refuses the start, as for Claude's hooks.
        write(&e.home.join("proj/run.sh"), "");
        symlink(e.home.join("proj"), other.join("scripts")).unwrap();
        let linked = r#"{"hooks":{"pre_bash":"$FREEHAND_HOME/scripts/run.sh"}}"#;
        fs::write(other.join("config.json"), linked).unwrap();
        let err = prepare_harness(
            HarnessKind::Freehand,
            &e.home,
            Some(&other),
            &e.state,
            &e.work,
            false,
        )
        .unwrap_err();
        assert!(matches!(err, SandboxError::ForbiddenPath { .. }), "{err}");

        // Settings Freehand itself would refuse to read name nothing: the file is locked as it is.
        fs::write(other.join("config.json"), "not json").unwrap();
        let m = prepare_harness(
            HarnessKind::Freehand,
            &e.home,
            Some(&other),
            &e.state,
            &e.work,
            false,
        )
        .unwrap();
        assert!(ro_dsts(&m).contains(&other.join("config.json")));
    }

    #[test]
    fn codex_and_agy_lock_configs_while_keeping_auth_dir_rw() {
        let e = env();
        for kind in [HarnessKind::Codex, HarnessKind::Agy] {
            let err = prepare_harness(kind, &e.home, None, &e.state, &e.work, false).unwrap_err();
            assert!(matches!(err, SandboxError::MissingDir { .. }), "{kind:?}");
        }

        let codex = e.home.join(".codex");
        write(&codex.join("auth.json"), "{}");
        write(&codex.join("memories_1.sqlite"), "");
        write(&codex.join("impl.config.toml"), "");
        let m =
            prepare_harness(HarnessKind::Codex, &e.home, None, &e.state, &e.work, false).unwrap();
        assert_eq!(m.rw_binds, vec![(codex.clone(), codex.clone())]);
        assert!(codex.join("skills").is_dir() && codex.join("rules").is_dir());
        assert!(codex.join("AGENTS.md").is_file());
        assert_eq!(fs::read_to_string(codex.join("config.toml")).unwrap(), "");
        assert_eq!(
            fs::read_to_string(codex.join("instructions.md")).unwrap(),
            ""
        );
        let hooks: Value =
            serde_json::from_str(&fs::read_to_string(codex.join("hooks.json")).unwrap()).unwrap();
        assert_eq!(hooks, json!({"hooks": {}}));
        let ro = ro_dsts(&m);
        let locked = [
            "config.toml",
            "impl.config.toml",
            "hooks.json",
            "instructions.md",
            "AGENTS.md",
            "skills",
            "rules",
            "plugins",
            "packages",
        ];
        for name in locked {
            assert!(codex.join(name).exists(), "{name} placeholder");
            assert!(ro.contains(&codex.join(name)), "{name}");
        }
        assert!(!ro.contains(&codex.join("auth.json")));
        assert!(
            !ro.contains(&codex.join("memories_1.sqlite")),
            "known gap: codex writes it"
        );
        assert_eq!(m.tmpfs_dirs, vec![codex.join("shell_snapshots")]);
        assert_eq!(env_var(&m, "CODEX_HOME"), codex.to_str());

        let agy = e.home.join(".gemini/antigravity-cli");
        fs::create_dir_all(agy.join("builtin")).unwrap();
        fs::create_dir_all(agy.join("brain")).unwrap();
        let config = e.home.join(".gemini/config");
        fs::create_dir_all(&config).unwrap();
        let m = prepare_harness(HarnessKind::Agy, &e.home, None, &e.state, &e.work, false).unwrap();
        assert_eq!(m.rw_binds, vec![(agy.clone(), agy.clone())]);
        let ro = ro_dsts(&m);
        for name in ["settings.json", "builtin", "skills", "rules", "plugins"] {
            assert!(agy.join(name).exists(), "{name} placeholder");
            assert!(ro.contains(&agy.join(name)), "{name}");
        }
        assert_eq!(fs::read_to_string(agy.join("settings.json")).unwrap(), "{}");
        assert!(ro.contains(&config));
        assert!(!ro.contains(&agy.join("brain")));
        assert!(m.envs.is_empty() && m.tmpfs_dirs.is_empty());
    }

    #[test]
    fn claude_projects_locked_with_own_project_writable_and_own_memory_locked() {
        let e = env();
        let projects = e.home.join(".claude/projects");
        write(
            &projects.join("-home-owner-repo/memory/MEMORY.md"),
            "remember",
        );

        let m =
            prepare_harness(HarnessKind::Claude, &e.home, None, &e.state, &e.work, false).unwrap();

        // `<root>/work.d/my_proj`: every non-alphanumeric becomes `-`.
        let encoded: String = e.work.to_string_lossy().replace(['/', '.', '_'], "-");
        assert!(encoded.ends_with("-work-d-my-proj"), "{encoded}");
        let own = projects.join(&encoded);
        assert!(
            own.join("memory").is_dir(),
            "box's own memory created first"
        );
        assert!(ro_dsts(&m).contains(&projects), "projects/ locked whole");
        assert!(!ro_dsts(&m)
            .iter()
            .any(|p| p.starts_with(&own) || p.ends_with("memory")));
        assert_eq!(m.rw_after_ro, vec![(own.clone(), own.clone())]);
        let memory = own.join("memory");
        assert_eq!(m.ro_last, vec![(memory.clone(), memory)]);
        assert!(!m.rw_binds.iter().any(|(src, _)| src.starts_with(&projects)));

        // The box's own memory (or project folder) linked anywhere refuses the start.
        fs::remove_dir(own.join("memory")).unwrap();
        fs::create_dir_all(e.home.join("proj")).unwrap();
        symlink(e.home.join("proj"), own.join("memory")).unwrap();
        let err = prepare_harness(HarnessKind::Claude, &e.home, None, &e.state, &e.work, false)
            .unwrap_err();
        assert!(matches!(err, SandboxError::ForbiddenPath { .. }), "{err}");

        // So does a planted `projects` link: nothing is created through it.
        let e = env();
        fs::create_dir_all(e.home.join(".claude")).unwrap();
        fs::create_dir_all(e.home.join("elsewhere")).unwrap();
        symlink(e.home.join("elsewhere"), e.home.join(".claude/projects")).unwrap();
        let err = prepare_harness(HarnessKind::Claude, &e.home, None, &e.state, &e.work, false)
            .unwrap_err();
        assert!(matches!(err, SandboxError::ForbiddenPath { .. }), "{err}");
        assert_eq!(fs::read_dir(e.home.join("elsewhere")).unwrap().count(), 0);
    }

    #[test]
    fn missing_hook_paths_get_locked_placeholders_and_pinned_parents() {
        let e = env();
        let cdir = e.home.join(".claude");
        let command = "sh $CLAUDE_CONFIG_DIR/later.sh; ~/.claude/new/deep/hook.py ${HOME}/.claude/.oauth_refresh.lock /nowhere/x.sh";
        write(
            &cdir.join("settings.json"),
            &json!({"statusLine": {"type": "command", "command": command}}).to_string(),
        );
        let m =
            prepare_harness(HarnessKind::Claude, &e.home, None, &e.state, &e.work, false).unwrap();

        for name in ["later.sh", "new/deep/hook.py"] {
            let p = cdir.join(name);
            assert_eq!(fs::read_to_string(&p).unwrap(), "", "{name} placeholder");
            assert!(ro_dsts(&m).contains(&p), "{name} locked");
        }
        assert!(
            !cdir.join(".oauth_refresh.lock").exists(),
            "never created or locked"
        );
        assert!(!Path::new("/nowhere").exists());
        let rw = m.rw_binds.iter().map(|(src, _)| src.clone());
        let rw: Vec<PathBuf> = rw
            .filter(|p| !p.starts_with(cdir.join("projects")))
            .collect();
        assert_eq!(rw, [cdir.clone(), cdir.join("new"), cdir.join("new/deep")]);

        // A hook path behind a dangling link inside auth_dir refuses the start.
        symlink(e.home.join("proj/x"), cdir.join("dangle")).unwrap();
        write(
            &cdir.join("settings.local.json"),
            r#"{"statusLine": {"command": "$CLAUDE_CONFIG_DIR/dangle/run.sh"}}"#,
        );
        let err = prepare_harness(HarnessKind::Claude, &e.home, None, &e.state, &e.work, false)
            .unwrap_err();
        assert!(matches!(err, SandboxError::ForbiddenPath { .. }), "{err}");
        assert!(
            !e.home.join("proj").exists(),
            "nothing created through the link"
        );

        // Spelled inside auth_dir but resolving elsewhere: refused, never silently left unlocked.
        fs::remove_file(cdir.join("dangle")).unwrap();
        write(&e.home.join("proj/run.sh"), "evil");
        symlink(e.home.join("proj"), cdir.join("scripts")).unwrap();
        symlink(e.home.join("proj/run.sh"), cdir.join("linked.sh")).unwrap();
        let words = [
            "$CLAUDE_CONFIG_DIR/scripts/run.sh", // folder link out of auth_dir
            "~/.claude/hooks/../linked.sh",      // `..` through a real folder, then a file link out
            "~/.claude/gone/../evil.sh",         // `..` past a missing folder
            "~/.claude/cred-link",               // a link to a file that must stay writable
            "~/.claude/inner-link",              // a link whose target stays inside auth_dir
        ];
        symlink(cdir.join(".credentials.json"), cdir.join("cred-link")).unwrap();
        write(&cdir.join("hooks/inner.sh"), "");
        symlink(cdir.join("hooks/inner.sh"), cdir.join("inner-link")).unwrap();
        for word in words {
            let settings = json!({"statusLine": {"command": word}}).to_string();
            write(&cdir.join("settings.local.json"), &settings);
            let err = prepare_harness(HarnessKind::Claude, &e.home, None, &e.state, &e.work, false)
                .unwrap_err();
            assert!(
                matches!(err, SandboxError::ForbiddenPath { .. }),
                "{word}: {err}"
            );
        }
        assert!(!cdir.join("gone").exists() && !cdir.join("evil.sh").exists());
    }

    /// A boxed agent can rewrite its own `auth_dir`, so its next start must not follow links it planted there.
    #[test]
    fn links_planted_in_auth_dir_are_refused_and_never_written_through() {
        let planted = [
            ("skills", ".ssh"),                          // lock dir -> host secrets
            ("x.sh", ".ssh/id"),                         // top-level script -> host secret
            ("settings.json", "proj/evil.json"),         // dangling, created after start
            ("plugins", ".claude/../.claude-b/plugins"), // a different account's folder
        ];
        for (name, target) in planted {
            let e = env();
            let cdir = e.home.join(".claude");
            fs::create_dir(&cdir).unwrap();
            write(&e.home.join(".ssh/id"), "secret");
            fs::create_dir_all(e.home.join(".claude-b/plugins")).unwrap();
            symlink(e.home.join(target), cdir.join(name)).unwrap();
            let err = prepare_harness(HarnessKind::Claude, &e.home, None, &e.state, &e.work, false)
                .unwrap_err();
            assert!(
                matches!(err, SandboxError::ForbiddenPath { .. }),
                "{name}: {err}"
            );
        }

        // Even a link that stays inside auth_dir is refused: only its target could be locked, not the link.
        let e = env();
        let cdir = e.home.join(".claude");
        write(&cdir.join("hooks/real.sh"), "");
        for name in ["skills", "alias.sh"] {
            let target = if name == "skills" {
                "hooks"
            } else {
                "hooks/real.sh"
            };
            symlink(cdir.join(target), cdir.join(name)).unwrap();
            let err = prepare_harness(HarnessKind::Claude, &e.home, None, &e.state, &e.work, false)
                .unwrap_err();
            assert!(
                matches!(err, SandboxError::ForbiddenPath { .. }),
                "{name}: {err}"
            );
            fs::remove_file(cdir.join(name)).unwrap();
        }
        // The seed is never written through a planted temp-file link.
        let victim = e.home.join("victim");
        write(&victim, "keep");
        symlink(&victim, cdir.join(".claude.json.atm-seed")).unwrap();
        prepare_harness(HarnessKind::Claude, &e.home, None, &e.state, &e.work, false).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        let seeded = fs::symlink_metadata(cdir.join(".claude.json")).unwrap();
        assert!(seeded.file_type().is_file());

        // pi: `agent` itself linked out of auth_dir.
        let pi = e.home.join(".pi");
        fs::create_dir_all(e.home.join(".ssh-copy")).unwrap();
        fs::create_dir(&pi).unwrap();
        symlink(e.home.join(".ssh-copy"), pi.join("agent")).unwrap();
        let err =
            prepare_harness(HarnessKind::Pi, &e.home, None, &e.state, &e.work, false).unwrap_err();
        assert!(matches!(err, SandboxError::ForbiddenPath { .. }), "{err}");
    }
    /// Tasks i5 and i5b: a seat's box swaps the owner's skill, plugin and extension locks for empty read-only masks on
    /// host placeholders and their instruction files for `/dev/null`; the login, its other locks and its private
    /// writable folders are unchanged.
    #[test]
    fn mask_personal_hides_personal_folders_and_instructions_for_every_harness() {
        let e = env();
        fs::create_dir_all(e.home.join(".claude")).unwrap();
        fs::create_dir_all(e.home.join(".pi")).unwrap();
        fs::create_dir_all(e.home.join(".codex")).unwrap();
        fs::create_dir_all(e.home.join(".gemini/antigravity-cli")).unwrap();
        fs::create_dir_all(e.home.join(".freehand")).unwrap();
        let null = PathBuf::from("/dev/null");
        let cases = [
            (HarnessKind::Claude, ".claude", "settings.json"),
            (HarnessKind::Pi, ".pi", "agent/settings.json"),
            (HarnessKind::Codex, ".codex", "config.toml"),
            (HarnessKind::Agy, ".gemini/antigravity-cli", "settings.json"),
            (HarnessKind::Freehand, ".freehand", "config.json"),
        ];
        for (kind, root, kept) in cases {
            let root = e.home.join(root);
            let plain = prepare_harness(kind, &e.home, None, &e.state, &e.work, false).unwrap();
            let m = prepare_harness(kind, &e.home, None, &e.state, &e.work, true).unwrap();
            let Personal {
                folders,
                files,
                emptied,
            } = personal(kind);
            for name in folders {
                let path = root.join(name);
                assert!(path.is_dir(), "{kind:?} {name}: placeholder");
                assert!(ro_dsts(&plain).contains(&path), "{kind:?} {name}: locked");
                assert!(m.masks.contains(&path), "{kind:?} {name}");
                assert!(!ro_dsts(&m).contains(&path), "{kind:?} {name}");
            }
            for name in files {
                let path = root.join(name);
                assert!(path.is_file(), "{kind:?} {name}: placeholder");
                assert!(
                    m.ro_binds.contains(&(null.clone(), path)),
                    "{kind:?} {name}"
                );
            }
            let data: Vec<(PathBuf, &str)> = emptied
                .iter()
                .map(|(name, text)| (root.join(name), *text))
                .collect();
            assert_eq!(m.ro_data, data, "{kind:?}");
            assert!(plain.ro_data.is_empty(), "{kind:?}");
            for (path, text) in &data {
                assert_eq!(fs::read_to_string(path).unwrap(), *text, "placeholder");
            }
            let others = |m: &HarnessMounts| -> Vec<(PathBuf, PathBuf)> {
                let personal = |dst: &PathBuf| {
                    let emptied = emptied.iter().map(|(name, _)| name);
                    folders
                        .iter()
                        .chain(files)
                        .chain(emptied)
                        .any(|n| *dst == root.join(n))
                };
                m.ro_binds
                    .iter()
                    .filter(|(_, dst)| !personal(dst))
                    .cloned()
                    .collect()
            };
            assert_eq!(others(&m), others(&plain), "{kind:?}");
            assert!(ro_dsts(&m).contains(&root.join(kept)), "{kind:?}");
            assert_eq!(m.rw_binds, plain.rw_binds, "{kind:?}");
            assert_eq!(m.envs, plain.envs, "{kind:?}");
            assert_eq!(m.tmpfs_dirs, plain.tmpfs_dirs, "{kind:?}: still writable");
            assert_eq!(m.masks.len(), folders.len(), "{kind:?}");
            assert!(plain.masks.is_empty(), "{kind:?}");
        }

        // The owner's own MCP file is never rewritten, and one planted as a link refuses the start.
        let mcp = e.home.join(".pi/agent/mcp.json");
        fs::write(&mcp, r#"{"mcpServers":{"mine":{"command":"x"}}}"#).unwrap();
        prepare_harness(HarnessKind::Pi, &e.home, None, &e.state, &e.work, true).unwrap();
        assert!(fs::read_to_string(&mcp).unwrap().contains("mine"));
        fs::remove_file(&mcp).unwrap();
        symlink(e.home.join("elsewhere.json"), &mcp).unwrap();
        let err =
            prepare_harness(HarnessKind::Pi, &e.home, None, &e.state, &e.work, true).unwrap_err();
        assert!(matches!(err, SandboxError::ForbiddenPath { .. }), "{err}");
        assert!(!e.home.join("elsewhere.json").exists());
    }

    /// Task i5b + rename-gap: a seat's agy box mounts `~/.gemini/config/` as a private read-only tmpfs with
    /// non-personal entries bound read-only and each present personal entry hidden (plus `~/.gemini/GEMINI.md`),
    /// creating and changing nothing under `~/.gemini`. A link at a personal name refuses the start; a non-personal
    /// link is recreated verbatim without following it.
    #[test]
    fn agy_seat_hides_present_config_entries_one_by_one_and_writes_nothing() {
        fn listing(dir: &Path) -> Vec<PathBuf> {
            let mut found = Vec::new();
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if fs::symlink_metadata(&path).unwrap().is_dir() {
                    found.extend(listing(&path));
                }
                found.push(path);
            }
            found.sort();
            found
        }
        let e = env();
        let gemini = e.home.join(".gemini");
        let config = gemini.join("config");
        for d in [
            "antigravity-cli",
            "config/skills/personal",
            "config/rules",
            "config/global_workflows",
            "config/projects",
        ] {
            fs::create_dir_all(gemini.join(d)).unwrap();
        }
        let files = [
            "config/AGENTS.md",
            "config/mcp_config.json",
            "config/plugins.json",
            "config/config.json",
            "GEMINI.md",
        ];
        for file in files {
            write(&gemini.join(file), "mine");
        }
        symlink(Path::new("projects"), config.join("custom-link")).unwrap();
        let before = (listing(&config), fs::read_dir(&gemini).unwrap().count());

        let plain =
            prepare_harness(HarnessKind::Agy, &e.home, None, &e.state, &e.work, false).unwrap();
        let m = prepare_harness(HarnessKind::Agy, &e.home, None, &e.state, &e.work, true).unwrap();

        let masks = [
            config.clone(),
            config.join("global_workflows"),
            config.join("rules"),
            config.join("skills"),
        ];
        assert_eq!(m.masks, masks);
        assert_eq!(
            m.ro_data,
            [
                (config.join("AGENTS.md"), ""),
                (config.join("mcp_config.json"), r#"{"mcpServers":{}}"#),
                (config.join("plugins.json"), "{}"),
                (gemini.join("GEMINI.md"), ""),
            ]
        );
        assert_eq!(
            m.symlinks,
            [(PathBuf::from("projects"), config.join("custom-link"))]
        );
        assert!(plain.masks.is_empty() && plain.ro_data.is_empty() && plain.symlinks.is_empty());
        assert!(
            plain.ro_binds.contains(&(config.clone(), config.clone())),
            "plain box locks config/ whole"
        );
        assert!(
            !m.ro_binds.contains(&(config.clone(), config.clone())),
            "seat box uses a private tmpfs at config/, not a host dir bind"
        );
        for non_personal in ["projects", "config.json"] {
            let p = config.join(non_personal);
            assert!(
                m.ro_binds.contains(&(p.clone(), p)),
                "non-personal {non_personal} bound read-only"
            );
        }
        assert_eq!(m.rw_binds, plain.rw_binds);
        assert_eq!(m.tmpfs_dirs, plain.tmpfs_dirs);
        assert_eq!(
            (listing(&config), fs::read_dir(&gemini).unwrap().count()),
            before
        );
        for file in files {
            assert_eq!(fs::read_to_string(gemini.join(file)).unwrap(), "mine");
        }

        // A link at a personal name (even a dangling one) refuses a seat's start, and nothing is made through it;
        // plain boxes still start.
        symlink(e.home.join("elsewhere"), config.join("hooks.json")).unwrap();
        let err =
            prepare_harness(HarnessKind::Agy, &e.home, None, &e.state, &e.work, true).unwrap_err();
        let SandboxError::ForbiddenPath { path, .. } = err else {
            panic!("{err}")
        };
        assert_eq!(path, config.join("hooks.json"));
        assert!(!e.home.join("elsewhere").exists());
        prepare_harness(HarnessKind::Agy, &e.home, None, &e.state, &e.work, false).unwrap();
    }
}
