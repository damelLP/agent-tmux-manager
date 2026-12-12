//! Generates a running seat's per-run skill and MCP files under `agents/<id>/seat-runtime/`, and an agent without a
//! seat's flags, which need no files.

use crate::harness;
use atm_core::harness::Harness;
use atm_core::seat::{McpServer, ResolvedMcp, ResolvedSkill};
use serde_json::{json, Map, Value};
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
#[cfg(feature = "codex")]
use std::io::Read;
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{symlink, DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Inputs dispatched through `atmd::harness` to each adapter's `seat_args`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeatLaunch {
    pub skill_dirs: Vec<PathBuf>,
    pub skill_bundle_dir: Option<PathBuf>,
    pub mcp_config_path: Option<PathBuf>,
    pub mcps: Vec<ResolvedMcp>,
    pub disabled_mcps: Vec<String>,
    pub strict_isolation: bool,
}

/// Per-run seat files, mounts, overlays and flags generated under `agents/<id>/seat-runtime/`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreparedSeatRuntime {
    pub extra_args: Vec<String>,
    pub ro_mounts: Vec<PathBuf>,
    pub overlays: Vec<(PathBuf, PathBuf)>,
    pub settings_allow: Vec<String>,
    /// This Pi seat loaded the memory extension and needs a durable, seat-local store.
    pub pi_memory: bool,
}

/// Recreates `runtime_dir` (`0700`), writes harness-specific skill/MCP files, and returns flags and mounts.
pub fn prepare_runtime(
    runtime_dir: &Path,
    host_home: &Path,
    auth_dir: Option<&Path>,
    harness: Harness,
    skills: &[ResolvedSkill],
    mcps: &[ResolvedMcp],
) -> Result<PreparedSeatRuntime, String> {
    harness::adapter(harness)?;
    reject_if_symlink(runtime_dir)?;
    clean_runtime(runtime_dir).map_err(|e| format!("{}: {e}", runtime_dir.display()))?;
    ensure_dir_0700(runtime_dir)?;
    build_runtime(runtime_dir, host_home, auth_dir, harness, skills, mcps).inspect_err(|_| {
        let _ = clean_runtime(runtime_dir);
    })
}

/// The flags of a seat with no skills and no MCPs, writing nothing: what an agent without a seat gets, so its box
/// mounts nothing from the state folder (sandbox design, Done when 1; chief m696814).
#[cfg_attr(not(feature = "codex"), allow(unused_variables))]
pub fn bare_args(
    host_home: &Path,
    auth_dir: Option<&Path>,
    harness: Harness,
) -> Result<Vec<String>, String> {
    #[cfg(feature = "codex")]
    let disabled = match harness {
        Harness::Codex => codex_disabled_mcps(
            &resolve_codex_home(host_home, auth_dir)?.join("config.toml"),
            &[],
        )?,
        Harness::Claude | Harness::Pi | Harness::Agy | Harness::Freehand => Vec::new(),
    };
    #[cfg(not(feature = "codex"))]
    let disabled = [];
    harness::bare_args(harness, &disabled)
}

/// An unboxed run needs no skill/MCP files; create runtime state only for a first-message soul.
pub fn prepare_soul_only(runtime_dir: &Path, soul: &str) -> Result<(), String> {
    reject_if_symlink(runtime_dir)?;
    clean_runtime(runtime_dir).map_err(|e| path_err(runtime_dir, e))?;
    ensure_dir_0700(runtime_dir)?;
    save_fallback_soul(runtime_dir, soul).map_err(|e| path_err(runtime_dir, e))
}

/// Snapshots the fallback at launch, not first delivery. The runtime lives through daemon restarts.
pub fn save_fallback_soul(runtime_dir: &Path, soul: &str) -> io::Result<()> {
    crate::fs_atomic::write_private(&runtime_dir.join("brief-soul.md"), soul.as_bytes())
}

pub fn load_fallback_soul(runtime_dir: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(runtime_dir.join("brief-soul.md")) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Removes `runtime_dir`, ignoring `NotFound`.
pub fn clean_runtime(runtime_dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(runtime_dir) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg_attr(not(any(feature = "codex", feature = "pi")), allow(unused_variables))]
fn build_runtime(
    runtime_dir: &Path,
    host_home: &Path,
    auth_dir: Option<&Path>,
    harness: Harness,
    skills: &[ResolvedSkill],
    mcps: &[ResolvedMcp],
) -> Result<PreparedSeatRuntime, String> {
    validate_utf8_path(runtime_dir)?;
    validate_utf8_path(host_home)?;
    for skill in skills {
        validate_utf8_path(&skill.dir)?;
    }

    let mut launch = SeatLaunch {
        skill_dirs: skills.iter().map(|s| s.dir.clone()).collect(),
        mcps: mcps.to_vec(),
        strict_isolation: true,
        ..SeatLaunch::default()
    };
    let mut runtime = PreparedSeatRuntime {
        ro_mounts: vec![runtime_dir.to_path_buf()],
        ..PreparedSeatRuntime::default()
    };
    match harness {
        Harness::Claude => {
            // Captured: claude 2.1.335, 2026-12-03. `--strict-mcp-config --mcp-config <file>` needs
            // `{"mcpServers":{}}` even when empty so personal plugin servers and claude.ai connectors
            // are dropped; `--plugin-dir <dir>` loads `<dir>/skills/<skill>/SKILL.md` via symlinks.
            let mcp_file = runtime_dir.join("mcp.json");
            write_json_0600(&mcp_file, &mcp_servers_json(Harness::Claude, mcps)?)?;
            launch.mcp_config_path = Some(mcp_file);
            if !skills.is_empty() {
                let plugin_dir = runtime_dir.join("claude-plugin");
                link_skills(&plugin_dir.join("skills"), skills)?;
                launch.skill_bundle_dir = Some(plugin_dir);
            }
        }
        #[cfg(feature = "pi")]
        Harness::Pi if !mcps.is_empty() => {
            // Captured: pi 1.6.1, 2026-12-03. pi reads MCP servers from `~/.pi/agent/mcp.json`
            // (`exposure = "direct"`).
            let mcp_file = runtime_dir.join("mcp.json");
            write_json_0600(&mcp_file, &mcp_servers_json(Harness::Pi, mcps)?)?;
            launch.mcp_config_path = Some(mcp_file.clone());
            runtime
                .overlays
                .push((mcp_file, host_home.join(".pi/agent/mcp.json")));
        }
        // When `mcps` is empty, `-e builtin:mcp` is omitted and the sandbox masks personal mcp.json.
        #[cfg(feature = "pi")]
        Harness::Pi => {}
        #[cfg(feature = "codex")]
        Harness::Codex => {
            // Captured: codex codex-cli 0.167.0, 2026-12-03. Skills have no CLI flag and load from
            // `$CODEX_HOME/skills/<skill>`; personal MCP servers in `$CODEX_HOME/config.toml` are
            // switched off by name; a seat server with a personal server's name is refused.
            let codex_home = resolve_codex_home(host_home, auth_dir)?;
            launch.disabled_mcps = codex_disabled_mcps(&codex_home.join("config.toml"), mcps)?;
            for skill in skills {
                runtime.overlays.push((
                    skill.dir.clone(),
                    codex_home.join("skills").join(&skill.name),
                ));
            }
        }
        #[cfg(feature = "agy")]
        Harness::Agy => {
            // Captured: agy 1.5.22, 2026-12-03 (`antigravity.google/docs/permissions.md`, embedded
            // `mcp(<server>/*)` presets in the binary, and `agy --settings` validation in a fake
            // `$HOME`; live model turn not run inside this agy sandbox without login). MCP servers
            // live in `~/.gemini/config/mcp_config.json`; HTTP headers were not probed.
            if !skills.is_empty() {
                let ws_dir = runtime_dir.join("agy");
                link_skills(&ws_dir.join(".agents/skills"), skills)?;
                launch.skill_bundle_dir = Some(ws_dir);
            }
            if !mcps.is_empty() {
                // The overlay needs a file to cover: `config/` is bound read-only and nothing is ever created
                // under `~/.gemini`, so a missing one would only show as bwrap exiting at once.
                let agy_mcp = host_home.join(".gemini/config/mcp_config.json");
                if !fs::symlink_metadata(&agy_mcp).is_ok_and(|meta| meta.file_type().is_file()) {
                    return Err(
                        "agy seats with MCPs need ~/.gemini/config/mcp_config.json: run `agy mcp list` once to create it"
                            .to_owned(),
                    );
                }
                let mcp_file = runtime_dir.join("mcp_config.json");
                write_json_0600(&mcp_file, &mcp_servers_json(Harness::Agy, mcps)?)?;
                launch.mcp_config_path = Some(mcp_file.clone());
                runtime.overlays.push((mcp_file, agy_mcp));
                runtime.settings_allow =
                    mcps.iter().map(|m| format!("mcp({}/*)", m.name)).collect();
            }
        }
        #[cfg(feature = "freehand")]
        Harness::Freehand => {
            // Not yet: a seat's skills are not given to Freehand, and a seat with MCPs is refused rather than
            // started without them. (freehand 0.1.5 reads skills from `$FREEHAND_HOME/skills/<skill>` and takes
            // MCP servers in ACP's `session/new`.)
            if let Some(mcp) = mcps.first() {
                return Err(format!(
                    "harness 'freehand' does not support seat MCPs yet (MCP '{}')",
                    mcp.name
                ));
            }
        }
        #[cfg(not(all(
            feature = "pi",
            feature = "codex",
            feature = "agy",
            feature = "freehand"
        )))]
        _ => return Err(harness::unavailable(harness)),
    }
    runtime.extra_args = harness::seat_args(harness, &launch)?;
    #[cfg(feature = "pi")]
    if harness == Harness::Pi {
        runtime.pi_memory = pi_extensions(host_home, auth_dir, &mut runtime.extra_args);
    }
    Ok(runtime)
}

/// Opt two installed entry files into `--no-extensions`, never a package source that Pi could fetch.
/// Only inspect the chosen login; in the box that login always appears at ~/.pi, including for --auth-dir.
#[cfg(feature = "pi")]
fn pi_extensions(home: &Path, auth_dir: Option<&Path>, args: &mut Vec<String>) -> bool {
    const MEMORY: &str = "agent/git/github.com/rnavarro/pi-claude-memory/src/index.ts";
    const COMPACTION: &str = "agent/npm/node_modules/pi-async-compaction/src/index.ts";
    let boxed = home.join(".pi");
    let login = auth_dir.map_or_else(|| boxed.clone(), |p| atm_core::paths::expand_tilde(p, home));
    // A default login that does not exist yet has no packages; sandbox preparation may create it later.
    let Ok(login) = login.canonicalize() else {
        return false;
    };
    let mut memory = false;
    for relative in [MEMORY, COMPACTION] {
        let entry = login.join(relative);
        if entry.canonicalize().ok().as_ref() != Some(&entry) || !entry.is_file() {
            continue;
        }
        args.extend([
            "-e".into(),
            boxed.join(relative).to_string_lossy().into_owned(),
        ]);
        memory |= relative == MEMORY;
    }
    memory
}

#[cfg_attr(not(any(feature = "pi", feature = "agy")), allow(unused_variables))]
fn mcp_servers_json(harness: Harness, mcps: &[ResolvedMcp]) -> Result<Value, String> {
    let mut servers = Map::new();
    for mcp in mcps {
        let mut entry = match &mcp.server {
            McpServer::Stdio { command, args, env } => {
                json!({ "command": command, "args": args, "env": env })
            }
            McpServer::Http { url, headers } => match harness {
                Harness::Claude => json!({ "type": "http", "url": url, "headers": headers }),
                #[cfg(feature = "pi")]
                Harness::Pi => json!({ "url": url, "headers": headers }),
                #[cfg(feature = "agy")]
                Harness::Agy if headers.is_empty() => json!({ "url": url }),
                #[cfg(feature = "agy")]
                Harness::Agy => {
                    return Err(format!(
                        "harness 'agy' does not support HTTP MCP headers yet (MCP '{}')",
                        mcp.name
                    ));
                }
                Harness::Codex | Harness::Freehand => {
                    return Err(format!(
                        "harness '{}' does not support HTTP seat MCPs yet (MCP '{}')",
                        harness.id(),
                        mcp.name
                    ));
                }
                #[cfg(not(all(feature = "pi", feature = "agy")))]
                _ => return Err(harness::unavailable(harness)),
            },
        };
        if let Some(map) = entry.as_object_mut() {
            match harness {
                #[cfg(feature = "pi")]
                Harness::Pi => {
                    map.insert("exposure".into(), Value::String("direct".into()));
                }
                #[cfg(feature = "agy")]
                Harness::Agy => {
                    map.insert("disabled".into(), Value::Bool(false));
                }
                Harness::Claude | Harness::Codex | Harness::Freehand => {}
                #[cfg(not(all(feature = "pi", feature = "agy")))]
                _ => {}
            }
        }
        servers.insert(mcp.name.to_string(), entry);
    }
    Ok(json!({ "mcpServers": servers }))
}

#[cfg(feature = "codex")]
fn resolve_codex_home(host_home: &Path, auth_dir: Option<&Path>) -> Result<PathBuf, String> {
    let raw = match auth_dir {
        Some(dir) => atm_core::paths::expand_tilde(dir, host_home),
        None => host_home.join(".codex"),
    };
    let resolved = fs::canonicalize(&raw).unwrap_or(raw);
    validate_utf8_path(&resolved)?;
    Ok(resolved)
}

/// Parses `[mcp_servers.<name>]` keys from `$CODEX_HOME/config.toml` without ever echoing file contents or names in errors.
#[cfg(feature = "codex")]
fn codex_disabled_mcps(
    config_path: &Path,
    seat_mcps: &[ResolvedMcp],
) -> Result<Vec<String>, String> {
    match fs::symlink_metadata(config_path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot stat codex config.toml: {e}")),
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err("codex config.toml must not be a symbolic link".to_owned());
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err("codex config.toml must be a regular file".to_owned());
        }
        Ok(_) => {}
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(config_path)
        .map_err(|e| format!("cannot open codex config.toml: {e}"))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read codex config.toml: {e}"))?;
    let raw =
        String::from_utf8(bytes).map_err(|_| "codex config.toml is not valid UTF-8".to_owned())?;
    let doc: toml::Value =
        toml::from_str(&raw).map_err(|_| "invalid TOML in codex config.toml".to_owned())?;
    let mut names: Vec<String> = doc
        .get("mcp_servers")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|t| t.keys())
        .cloned()
        .collect();
    // codex merges `-c mcp_servers.<name>...` into a `config.toml` table of the same name, so a seat server
    // sharing a personal server's name would take on its other keys (env, headers, ...): refuse instead.
    if let Some(clash) = seat_mcps
        .iter()
        .find(|m| names.iter().any(|name| name == m.name.as_str()))
    {
        return Err(format!(
            "seat MCP '{}' has the same name as a personal codex MCP server; rename the seat's",
            clash.name
        ));
    }
    names.sort();
    Ok(names)
}

fn link_skills(skills_root: &Path, skills: &[ResolvedSkill]) -> Result<(), String> {
    ensure_dir_0700(skills_root)?;
    for skill in skills {
        let dst = skills_root.join(&skill.name);
        symlink(&skill.dir, &dst).map_err(|e| path_err(&dst, e))?;
    }
    Ok(())
}

fn write_json_0600(path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| path_err(path, e))?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .map_err(|e| path_err(path, e))
}

fn ensure_dir_0700(path: &Path) -> Result<(), String> {
    reject_if_symlink(path)?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .and_then(|()| fs::set_permissions(path, Permissions::from_mode(0o700)))
        .map_err(|e| path_err(path, e))
}

fn reject_if_symlink(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "symbolic link is not allowed at {}",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(path_err(path, e)),
    }
}

fn validate_utf8_path(path: &Path) -> Result<(), String> {
    path.to_str()
        .map(|_| ())
        .ok_or_else(|| format!("path is not valid UTF-8: {}", path.display()))
}

fn path_err(path: &Path, err: impl std::fmt::Display) -> String {
    format!("{}: {err}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness;
    use atm_core::paths::Paths;
    use atm_core::seat::{McpServer, McpSource, SkillSource};
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn make_skill(root: &Path, name: &str, source: SkillSource) -> ResolvedSkill {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), format!("# {name}\n")).unwrap();
        ResolvedSkill {
            name: name.parse().unwrap(),
            source,
            dir,
        }
    }

    fn stdio_mcp(name: &str) -> ResolvedMcp {
        ResolvedMcp {
            name: name.parse().unwrap(),
            source: McpSource::Shared,
            server: McpServer::Stdio {
                command: "/abs/node".into(),
                args: vec!["/abs/server.js".into()],
                env: BTreeMap::from([("TOKEN".into(), "xyz".into())]),
            },
        }
    }

    fn http_mcp(name: &str, headers: BTreeMap<String, String>) -> ResolvedMcp {
        ResolvedMcp {
            name: name.parse().unwrap(),
            source: McpSource::Local,
            server: McpServer::Http {
                url: "https://mcp.example/sse".into(),
                headers,
            },
        }
    }

    #[test]
    fn claude_seat_argv_uses_strict_mcp_config_and_skill_flags() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let paths = Paths::at(tmp.path().join("state"));
        let runtime_dir = paths.seat_runtime(&"reviewer".parse().unwrap());

        let s1 = make_skill(&paths.shared_skills(), "base", SkillSource::Baseline);
        let s2 = make_skill(
            &paths.seat_skills(&"reviewer".parse().unwrap()),
            "local",
            SkillSource::Local,
        );
        let mcps = vec![
            stdio_mcp("gh"),
            http_mcp(
                "docs",
                BTreeMap::from([("Authorization".into(), "Bearer t".into())]),
            ),
        ];

        let prepared = prepare_runtime(
            &runtime_dir,
            &home,
            None,
            Harness::Claude,
            &[s1.clone(), s2.clone()],
            &mcps,
        )
        .unwrap();

        let mcp_file = runtime_dir.join("mcp.json");
        let plugin_dir = runtime_dir.join("claude-plugin");
        assert_eq!(
            prepared.extra_args,
            [
                "--mcp-config",
                mcp_file.to_str().unwrap(),
                "--strict-mcp-config",
                "--plugin-dir",
                plugin_dir.to_str().unwrap(),
            ]
        );
        assert_eq!(prepared.ro_mounts, std::slice::from_ref(&runtime_dir));
        assert!(prepared.overlays.is_empty());
        assert!(prepared.settings_allow.is_empty());
        assert_eq!(
            fs::metadata(&runtime_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let parsed: Value = serde_json::from_str(&fs::read_to_string(&mcp_file).unwrap()).unwrap();
        assert_eq!(
            parsed,
            json!({
                "mcpServers": {
                    "gh": {
                        "command": "/abs/node",
                        "args": ["/abs/server.js"],
                        "env": {"TOKEN": "xyz"}
                    },
                    "docs": {
                        "type": "http",
                        "url": "https://mcp.example/sse",
                        "headers": {"Authorization": "Bearer t"}
                    }
                }
            })
        );
        assert_eq!(
            fs::read_link(plugin_dir.join("skills/base")).unwrap(),
            s1.dir
        );
        assert_eq!(
            fs::read_link(plugin_dir.join("skills/local")).unwrap(),
            s2.dir
        );

        // With zero skills and zero MCPs, `--strict-mcp-config` still follows `--mcp-config <empty>` and `--plugin-dir` is omitted.
        let empty = prepare_runtime(&runtime_dir, &home, None, Harness::Claude, &[], &[]).unwrap();
        assert_eq!(
            empty.extra_args,
            [
                "--mcp-config",
                mcp_file.to_str().unwrap(),
                "--strict-mcp-config",
            ]
        );
        assert!(!plugin_dir.exists());
        let empty_json: Value =
            serde_json::from_str(&fs::read_to_string(&mcp_file).unwrap()).unwrap();
        assert_eq!(empty_json, json!({"mcpServers": {}}));
    }

    #[cfg(feature = "pi")]
    #[test]
    fn pi_seat_argv_uses_no_skills_and_skill_paths_and_refuses_mcps_if_unsupported() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let paths = Paths::at(tmp.path().join("state"));
        let runtime_dir = paths.seat_runtime(&"reviewer".parse().unwrap());

        let s1 = make_skill(&paths.shared_skills(), "review", SkillSource::Shared);
        let mcps = vec![
            stdio_mcp("gh"),
            http_mcp("docs", BTreeMap::from([("X-Key".into(), "1".into())])),
        ];

        // Captured in i2: pi 1.6.1 natively supports MCPs via `-e builtin:mcp` + `~/.pi/agent/mcp.json` overlay.
        let with_mcp = prepare_runtime(
            &runtime_dir,
            &home,
            Some(Path::new("~/.pi-alt")),
            Harness::Pi,
            std::slice::from_ref(&s1),
            &mcps,
        )
        .unwrap();
        assert_eq!(
            with_mcp.extra_args,
            [
                "--no-extensions",
                "--no-skills",
                "--no-prompt-templates",
                "--no-context-files",
                "-e",
                "builtin:mcp",
                "--skill",
                s1.dir.to_str().unwrap(),
            ]
        );
        let mcp_file = runtime_dir.join("mcp.json");
        assert_eq!(
            with_mcp.overlays,
            vec![(mcp_file.clone(), home.join(".pi/agent/mcp.json"))]
        );
        assert_eq!(with_mcp.ro_mounts, std::slice::from_ref(&runtime_dir));
        assert!(with_mcp.settings_allow.is_empty());

        let parsed: Value = serde_json::from_str(&fs::read_to_string(&mcp_file).unwrap()).unwrap();
        assert_eq!(
            parsed,
            json!({
                "mcpServers": {
                    "gh": {
                        "command": "/abs/node",
                        "args": ["/abs/server.js"],
                        "env": {"TOKEN": "xyz"},
                        "exposure": "direct"
                    },
                    "docs": {
                        "url": "https://mcp.example/sse",
                        "headers": {"X-Key": "1"},
                        "exposure": "direct"
                    }
                }
            })
        );

        // With zero MCPs, `-e builtin:mcp` and the overlay are omitted.
        let no_mcp = prepare_runtime(
            &runtime_dir,
            &home,
            None,
            Harness::Pi,
            std::slice::from_ref(&s1),
            &[],
        )
        .unwrap();
        assert_eq!(
            no_mcp.extra_args,
            [
                "--no-extensions",
                "--no-skills",
                "--no-prompt-templates",
                "--no-context-files",
                "--skill",
                s1.dir.to_str().unwrap(),
            ]
        );
        assert!(no_mcp.overlays.is_empty());
    }

    #[cfg(feature = "pi")]
    #[test]
    fn pi_seat_selects_only_installed_memory_and_compaction_from_its_login() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let runtime = home.join("runtime");
        let login = home.join("pi-alt");
        let memory = "agent/git/github.com/rnavarro/pi-claude-memory/src/index.ts";
        let compact = "agent/npm/node_modules/pi-async-compaction/src/index.ts";
        let other = "agent/npm/node_modules/unrelated/src/index.ts";
        for file in [memory, compact, other] {
            let path = login.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let extensions = |args: Vec<String>| -> Vec<PathBuf> {
            args.windows(2)
                .filter(|pair| pair[0] == "-e")
                .map(|pair| PathBuf::from(&pair[1]))
                .collect()
        };
        let seat = |profile: Option<&Path>| {
            prepare_runtime(&runtime, home, profile, Harness::Pi, &[], &[]).unwrap()
        };
        let args = seat(Some(Path::new("~/pi-alt"))).extra_args;
        assert!(args.iter().any(|a| a == "--no-extensions"));
        assert_eq!(
            extensions(args),
            [
                home.join(".pi").join(memory),
                home.join(".pi").join(compact)
            ]
        );
        assert!(extensions(seat(None).extra_args).is_empty());
        assert!(extensions(bare_args(home, Some(&login), Harness::Pi).unwrap()).is_empty());
        fs::remove_file(login.join(compact)).unwrap();
        symlink(login.join(other), login.join(compact)).unwrap();
        assert_eq!(
            extensions(seat(Some(&login)).extra_args),
            [home.join(".pi").join(memory)]
        );
    }

    #[cfg(all(feature = "codex", feature = "agy"))]
    #[test]
    fn codex_and_agy_seat_argv_wire_skills_and_mcps_per_captured_flags() {
        let tmp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(tmp.path()).unwrap().join("home");
        let codex_home = home.join(".codex-seat");
        fs::create_dir_all(&codex_home).unwrap();
        fs::write(
            codex_home.join("config.toml"),
            r#"
model = "gpt-5"
[mcp_servers.personal_db]
command = "/usr/bin/db"
[mcp_servers.personal_gh]
command = "/usr/bin/personal-gh"
"#,
        )
        .unwrap();

        let paths = Paths::at(tmp.path().join("state"));
        let runtime_dir = paths.seat_runtime(&"reviewer".parse().unwrap());
        let s1 = make_skill(&paths.shared_skills(), "audit", SkillSource::Shared);
        let stdio = stdio_mcp("gh");

        let codex = prepare_runtime(
            &runtime_dir,
            &home,
            Some(Path::new("~/.codex-seat")),
            Harness::Codex,
            std::slice::from_ref(&s1),
            std::slice::from_ref(&stdio),
        )
        .unwrap();
        assert_eq!(
            codex.extra_args,
            [
                "--disable",
                "apps",
                "--disable",
                "plugins",
                "-c",
                "mcp_servers.personal_db.enabled=false",
                "-c",
                "mcp_servers.personal_gh.enabled=false",
                "-c",
                "mcp_servers.gh.command=\"/abs/node\"",
                "-c",
                "mcp_servers.gh.args=[\"/abs/server.js\"]",
                "-c",
                "mcp_servers.gh.env={TOKEN=\"xyz\"}",
            ]
        );
        assert_eq!(
            codex.overlays,
            vec![(s1.dir.clone(), codex_home.join("skills/audit"))]
        );
        assert_eq!(codex.ro_mounts, std::slice::from_ref(&runtime_dir));
        assert!(codex.settings_allow.is_empty());

        // Every `-c` value is valid TOML.
        for pair in codex.extra_args.chunks(2) {
            if pair.first().map(String::as_str) == Some("-c") {
                toml::from_str::<toml::Value>(&pair[1]).unwrap();
            }
        }

        // A seat server named like a personal one would merge with it in codex: refused, naming only the seat's.
        let clash = prepare_runtime(
            &runtime_dir,
            &home,
            Some(Path::new("~/.codex-seat")),
            Harness::Codex,
            &[],
            &[stdio_mcp("personal_gh")],
        )
        .unwrap_err();
        assert!(
            clash.contains("seat MCP 'personal_gh' has the same name"),
            "{clash}"
        );

        // HTTP MCPs on codex are refused and leave no seat-runtime dir behind.
        let codex_http_err = prepare_runtime(
            &runtime_dir,
            &home,
            Some(Path::new("~/.codex-seat")),
            Harness::Codex,
            &[],
            &[http_mcp("docs", BTreeMap::new())],
        )
        .unwrap_err();
        assert!(codex_http_err.contains("codex"), "{codex_http_err}");
        assert!(!runtime_dir.exists());

        // agy with MCPs needs a `mcp_config.json` to cover; it is never created under `~/.gemini`.
        let missing = prepare_runtime(
            &runtime_dir,
            &home,
            None,
            Harness::Agy,
            &[],
            std::slice::from_ref(&stdio),
        )
        .unwrap_err();
        assert!(missing.contains("agy mcp list"), "{missing}");
        assert!(!home.join(".gemini/config/mcp_config.json").exists());
        fs::create_dir_all(home.join(".gemini/config")).unwrap();
        fs::write(home.join(".gemini/config/mcp_config.json"), "{}").unwrap();

        // agy: `--add-dir <runtime>/agy` with `.agents/skills/<name>` symlinks, `mcp_config.json` overlay, and `settings_allow`.
        let agy = prepare_runtime(
            &runtime_dir,
            &home,
            None,
            Harness::Agy,
            std::slice::from_ref(&s1),
            &[stdio, http_mcp("docs", BTreeMap::new())],
        )
        .unwrap();
        let agy_ws = runtime_dir.join("agy");
        let agy_mcp = runtime_dir.join("mcp_config.json");
        assert_eq!(agy.extra_args, ["--add-dir", agy_ws.to_str().unwrap()]);
        assert_eq!(
            fs::read_link(agy_ws.join(".agents/skills/audit")).unwrap(),
            s1.dir
        );
        assert_eq!(
            agy.overlays,
            vec![(agy_mcp.clone(), home.join(".gemini/config/mcp_config.json"))]
        );
        assert_eq!(agy.ro_mounts, std::slice::from_ref(&runtime_dir));
        assert_eq!(agy.settings_allow, ["mcp(gh/*)", "mcp(docs/*)"]);

        let parsed_agy: Value =
            serde_json::from_str(&fs::read_to_string(&agy_mcp).unwrap()).unwrap();
        assert_eq!(
            parsed_agy,
            json!({
                "mcpServers": {
                    "gh": {
                        "command": "/abs/node",
                        "args": ["/abs/server.js"],
                        "env": {"TOKEN": "xyz"},
                        "disabled": false
                    },
                    "docs": {
                        "url": "https://mcp.example/sse",
                        "disabled": false
                    }
                }
            })
        );

        // agy HTTP MCP with headers is refused (not probed) and leaves no runtime_dir behind.
        let agy_hdr_err = prepare_runtime(
            &runtime_dir,
            &home,
            None,
            Harness::Agy,
            &[],
            &[http_mcp(
                "docs",
                BTreeMap::from([("Authorization".into(), "Bearer t".into())]),
            )],
        )
        .unwrap_err();
        assert!(
            agy_hdr_err.contains("agy") && agy_hdr_err.contains("headers"),
            "{agy_hdr_err}"
        );
        assert!(!runtime_dir.exists());
    }

    #[cfg(feature = "freehand")]
    #[test]
    fn a_freehand_seat_starts_without_its_skills_and_is_refused_with_mcps() {
        let tmp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(tmp.path()).unwrap();
        let runtime_dir = home.join("seat-runtime");
        let skills = [make_skill(&home.join("skills"), "s1", SkillSource::Shared)];
        let plain =
            prepare_runtime(&runtime_dir, &home, None, Harness::Freehand, &skills, &[]).unwrap();
        assert!(plain.extra_args.is_empty() && plain.overlays.is_empty());
        assert!(plain.settings_allow.is_empty());

        let mcps = [http_mcp("docs", BTreeMap::new())];
        let refused =
            prepare_runtime(&runtime_dir, &home, None, Harness::Freehand, &[], &mcps).unwrap_err();
        assert_eq!(
            refused,
            "harness 'freehand' does not support seat MCPs yet (MCP 'docs')"
        );
        assert!(!runtime_dir.exists());
    }

    #[test]
    fn throwaway_argv_for_every_harness() {
        let extra = vec!["--flag".to_string(), "val".to_string()];
        let argv = |h, model, effort| harness::argv(h, model, effort, &extra);
        assert_eq!(
            argv(Harness::Claude, Some("opus"), None),
            [
                "claude",
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--dangerously-skip-permissions",
                "--thinking-display",
                "summarized",
                "--model",
                "opus",
                "--flag",
                "val",
            ]
        );
        #[cfg(feature = "pi")]
        assert_eq!(
            argv(Harness::Pi, Some("m"), None),
            ["pi", "--mode", "rpc", "--model", "m", "--flag", "val"]
        );
        #[cfg(feature = "codex")]
        assert_eq!(
            argv(Harness::Codex, Some("m"), None),
            ["codex", "app-server", "-c", "model=\"m\"", "--flag", "val"]
        );
        #[cfg(feature = "agy")]
        assert_eq!(
            argv(Harness::Agy, Some("m"), None),
            [
                "agy",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--dangerously-skip-permissions",
                "--model",
                "m",
                "--flag",
                "val",
            ]
        );
        // Freehand's own options go before its `acp` command, the caller's among them.
        #[cfg(feature = "freehand")]
        assert_eq!(
            argv(Harness::Freehand, Some("m"), Some("high")),
            ["freehand", "--model", "m", "--effort", "high", "--flag", "val", "acp"]
        );
        for h in [
            Harness::Claude,
            Harness::Pi,
            Harness::Codex,
            Harness::Agy,
            Harness::Freehand,
        ] {
            assert!(harness::seat_args(h, &SeatLaunch::default())
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn bare_args_are_an_empty_seats_and_name_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex/config.toml"),
            "[mcp_servers.personal_db]\ncommand = \"/usr/bin/db\"\n",
        )
        .unwrap();
        assert_eq!(
            bare_args(&home, None, Harness::Claude).unwrap(),
            [
                "--mcp-config",
                r#"{"mcpServers":{}}"#,
                "--strict-mcp-config"
            ]
        );
        #[cfg(feature = "pi")]
        assert_eq!(
            bare_args(&home, None, Harness::Pi).unwrap(),
            [
                "--no-extensions",
                "--no-skills",
                "--no-prompt-templates",
                "--no-context-files",
            ]
        );
        #[cfg(feature = "codex")]
        assert_eq!(
            bare_args(&home, None, Harness::Codex).unwrap(),
            [
                "--disable",
                "apps",
                "--disable",
                "plugins",
                "-c",
                "mcp_servers.personal_db.enabled=false",
            ]
        );
        #[cfg(feature = "agy")]
        assert!(bare_args(&home, None, Harness::Agy).unwrap().is_empty());
        #[cfg(feature = "freehand")]
        assert!(bare_args(&home, None, Harness::Freehand)
            .unwrap()
            .is_empty());
        assert_eq!(fs::read_dir(&home).unwrap().count(), 1, "wrote nothing");
    }

    #[test]
    fn clean_runtime_removes_dir_and_ignores_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime_dir = tmp.path().join("seat-runtime");
        clean_runtime(&runtime_dir).unwrap();

        fs::create_dir_all(runtime_dir.join("claude-plugin/skills")).unwrap();
        fs::write(runtime_dir.join("mcp.json"), "{}").unwrap();
        assert!(runtime_dir.exists());

        clean_runtime(&runtime_dir).unwrap();
        assert!(!runtime_dir.exists());
        clean_runtime(&runtime_dir).unwrap();
    }

    #[test]
    fn runtime_recreates_stale_files_rejects_links_and_never_leaks_codex_config() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_home = home.join(".codex");
        fs::create_dir_all(&codex_home).unwrap();
        let runtime_dir = tmp.path().join("state/agents/r1/seat-runtime");

        // Stale files inside runtime_dir are wiped on recreate.
        fs::create_dir_all(&runtime_dir).unwrap();
        fs::write(runtime_dir.join("stale.txt"), "old").unwrap();
        let harness = if cfg!(feature = "agy") {
            Harness::Agy
        } else {
            Harness::Claude
        };
        let empty = prepare_runtime(&runtime_dir, &home, None, harness, &[], &[]).unwrap();
        #[cfg(feature = "agy")]
        assert!(empty.extra_args.is_empty());
        assert!(!runtime_dir.join("stale.txt").exists());
        assert!(empty.overlays.is_empty());
        assert!(empty.settings_allow.is_empty());
        assert_eq!(empty.ro_mounts, std::slice::from_ref(&runtime_dir));

        // A symlink at runtime_dir is refused without touching its target.
        clean_runtime(&runtime_dir).unwrap();
        let target = tmp.path().join("keep");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("secret.txt"), "stay").unwrap();
        symlink(&target, &runtime_dir).unwrap();
        assert!(prepare_runtime(&runtime_dir, &home, None, Harness::Claude, &[], &[]).is_err());
        assert!(target.join("secret.txt").exists());
        fs::remove_file(&runtime_dir).unwrap();

        #[cfg(feature = "codex")]
        {
            // Malformed codex config.toml never echoes its contents in the error string.
            fs::write(
                codex_home.join("config.toml"),
                "[mcp_servers.secret_personal_server\nbroken =",
            )
            .unwrap();
            let err =
                prepare_runtime(&runtime_dir, &home, None, Harness::Codex, &[], &[]).unwrap_err();
            assert!(!err.contains("secret_personal_server"), "{err}");
            assert!(!runtime_dir.exists());
        }
    }
}
