//! Agent definition file parser (`+++` TOML frontmatter or plain TOML) and CLI merge.

use atm_core::sandbox::SandboxConfig;
use atm_protocol::StartParams;
use serde::Deserialize;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// An agent definition loaded from `-f/--file`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentFile {
    pub id: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub dir: Option<PathBuf>,
    #[serde(default)]
    pub wrapper: Vec<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// `None`: the file does not say, so a seat's default (or `false`) applies.
    pub manage: Option<bool>,
    #[serde(default)]
    pub sandbox: SandboxConfig,
}

/// CLI flag overrides passed to `atm start`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartOverrides {
    pub id: Option<String>,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub dir: Option<PathBuf>,
    pub auth_dir: Option<PathBuf>,
    pub logins: Vec<PathBuf>,
    pub wrapper: Vec<String>,
    pub args: Vec<String>,
    pub seat: Option<String>,
}

/// Parses `+++` TOML frontmatter (ignoring anything after the closing `+++`) or plain TOML.
pub fn parse_agent_file(text: &str) -> Result<AgentFile, String> {
    let mut lines = text.lines().skip_while(|line| line.trim().is_empty());
    let toml_text = match lines.next() {
        Some("+++") => {
            let mut body = Vec::new();
            let mut closed = false;
            for line in lines {
                if line == "+++" {
                    closed = true;
                    break;
                }
                body.push(line);
            }
            if !closed {
                return Err("unclosed '+++' frontmatter".to_owned());
            }
            body.join("\n")
        }
        _ => text.to_owned(),
    };
    toml::from_str(&toml_text).map_err(|e| e.to_string())
}

/// Merges `file` and `cli` overrides into wire `StartParams`, resolving paths relative to `cwd`. `dir` is always
/// filled (the current folder when neither names one); `dir_explicit` and `manage_explicit` tell `atmd` what was
/// asked for, so a seat's `seat.toml` fills only the rest.
pub fn merge_start_params(
    file: AgentFile,
    cli: StartOverrides,
    cwd: &Path,
) -> Result<StartParams, String> {
    let dir_explicit = cli.dir.is_some() || file.dir.is_some();
    let raw_dir = cli.dir.or(file.dir).unwrap_or_else(|| PathBuf::from("."));
    let dir = canonical_dir(&raw_dir, cwd)?;

    let mut sandbox = file.sandbox;
    if !cli.logins.is_empty() {
        sandbox.logins = Some(cli.logins);
        sandbox.auth_dir = None;
    }
    let auth_explicit = cli.auth_dir.is_some();
    if auth_explicit {
        sandbox.logins = None;
        sandbox.auth_dir = cli.auth_dir;
    }

    Ok(StartParams {
        id: cli.id.or(file.id),
        harness: cli.harness.or(file.harness),
        model: cli.model.or(file.model),
        effort: cli.effort.or(file.effort),
        dir,
        wrapper: if cli.wrapper.is_empty() {
            file.wrapper
        } else {
            cli.wrapper
        },
        args: if cli.args.is_empty() {
            file.args
        } else {
            cli.args
        },
        manage: file.manage.unwrap_or(false),
        sandbox: resolve_sandbox(sandbox, cwd),
        seat: cli.seat,
        dir_explicit,
        auth_explicit,
        manage_explicit: file.manage,
    })
}

/// `sandbox` with its relative `auth_dir`, `ro` and `rw` paths joined to `cwd`: `atmd` runs in another folder.
pub fn resolve_sandbox(mut sandbox: SandboxConfig, cwd: &Path) -> SandboxConfig {
    sandbox.auth_dir = sandbox.auth_dir.map(|p| resolve_relative(p, cwd));
    sandbox.logins = sandbox
        .logins
        .map(|list| list.into_iter().map(|p| resolve_relative(p, cwd)).collect());
    sandbox.ro = sandbox
        .ro
        .into_iter()
        .map(|p| resolve_relative(p, cwd))
        .collect();
    sandbox.rw = sandbox
        .rw
        .into_iter()
        .map(|p| resolve_relative(p, cwd))
        .collect();
    sandbox
}

/// `dir` made canonical and absolute relative to `cwd`: `atmd` runs in another folder.
fn canonical_dir(dir: &Path, cwd: &Path) -> Result<PathBuf, String> {
    if dir.as_os_str().is_empty() {
        return Err("no such folder: ".to_owned());
    }
    let target = if dir.starts_with("~") {
        let home = std::env::home_dir().ok_or("cannot resolve home directory")?;
        atm_core::paths::expand_tilde(dir, &home)
    } else {
        cwd.join(dir)
    };
    match std::fs::canonicalize(&target) {
        Ok(path) if path.is_dir() => Ok(path),
        Err(e) if !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Err(format!("cannot use folder {}: {e}", dir.display()))
        }
        _ => Err(format!("no such folder: {}", dir.display())),
    }
}

/// Joins non-empty relative paths without a leading `~` to `cwd`; leaves `~/...` and absolutes alone.
pub fn resolve_relative(path: PathBuf, cwd: &Path) -> PathBuf {
    if path.as_os_str().is_empty() || path.is_absolute() || path.starts_with("~") {
        path
    } else {
        cwd.join(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn parses_frontmatter_and_ignores_markdown_prose() {
        let doc = "\n  \n+++\n\
id = \"chief\"\n\
harness = \"claude\"\n\
model = \"claude-fable-5-2\"\n\
dir = \"sub\"\n\
wrapper = [\"/usr/bin/env\", \"A=1\"]\n\
args = [\"--verbose\"]\n\
manage = true\n\
\n\
[sandbox]\n\
rw = [\"~/git/new-atm\", \"local/rw\"]\n\
ro = [\"~/git/agent-tmux-manager\", \"docs\"]\n\
auth_dir = \"~/.claude\"\n\
offline = true\n\
git = \"Chief <chief@local>\"\n\
env = { FOO = \"bar\" }\n\
personal = true\n\
+++\n\
# Chief role prose\n\
This is invalid TOML: [unclosed\n\
+++\n";

        let parsed = parse_agent_file(doc).unwrap();
        assert_eq!(parsed.id.as_deref(), Some("chief"));
        assert_eq!(parsed.harness.as_deref(), Some("claude"));
        assert_eq!(parsed.model.as_deref(), Some("claude-fable-5-2"));
        assert_eq!(parsed.dir.as_deref(), Some(Path::new("sub")));
        assert_eq!(parsed.wrapper, ["/usr/bin/env", "A=1"]);
        assert_eq!(parsed.args, ["--verbose"]);
        assert_eq!(parsed.manage, Some(true));
        assert_eq!(
            parsed.sandbox,
            SandboxConfig {
                ro: vec!["~/git/agent-tmux-manager".into(), "docs".into()],
                rw: vec!["~/git/new-atm".into(), "local/rw".into()],
                auth_dir: Some("~/.claude".into()),
                logins: None,
                offline: true,
                git: Some("Chief <chief@local>".into()),
                env: BTreeMap::from([("FOO".into(), "bar".into())]),
                personal: true,
            }
        );
    }

    #[test]
    fn canonical_dir_expands_a_literal_tilde() {
        let home = std::env::home_dir().unwrap();
        assert_eq!(
            canonical_dir(Path::new("~"), Path::new("/unused")).unwrap(),
            std::fs::canonicalize(home).unwrap()
        );
    }

    #[test]
    fn parses_plain_toml_and_empty_inputs() {
        let plain = r#"
harness = "pi"
manage = false

[sandbox]
ro = ["/opt/ref"]
"#;
        let parsed = parse_agent_file(plain).unwrap();
        assert_eq!(parsed.harness.as_deref(), Some("pi"));
        assert_eq!(parsed.manage, Some(false));
        assert_eq!(parsed.sandbox.ro, [PathBuf::from("/opt/ref")]);

        assert_eq!(parse_agent_file("").unwrap(), AgentFile::default());
        assert_eq!(
            parse_agent_file("+++\n+++\n# body").unwrap(),
            AgentFile::default()
        );
    }

    #[test]
    fn rejects_unclosed_frontmatter_and_unknown_keys() {
        let unclosed = "+++\nharness = \"claude\"\n";
        assert!(parse_agent_file(unclosed).is_err());

        let unknown_top = "+++\nunknown_key = 1\n+++\n";
        assert!(parse_agent_file(unknown_top).is_err());

        let unknown_sandbox = "[sandbox]\nnope = true\n";
        assert!(parse_agent_file(unknown_sandbox).is_err());
    }

    #[test]
    fn cli_overrides_file_while_keeping_sandbox_grants_and_resolving_relative_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(tmp.path()).unwrap();
        let file_dir = cwd.join("work");
        std::fs::create_dir(&file_dir).unwrap();
        let cli_dir = cwd.join("other");
        std::fs::create_dir(&cli_dir).unwrap();

        let file = parse_agent_file(
            r#"
+++
id = "chief"
harness = "claude"
model = "opus"
dir = "work"
wrapper = ["/bin/file-wrap"]
args = ["--from-file"]
manage = true

[sandbox]
ro = ["rel-ro", "~/tilde-ro", "/abs/ro"]
rw = ["rel-rw", "~/tilde-rw", "/abs/rw"]
auth_dir = "~/.claude"
offline = true
git = "Chief <chief@local>"
env = { K = "V" }
+++
"#,
        )
        .unwrap();

        let merged = merge_start_params(
            file.clone(),
            StartOverrides {
                id: Some("worker".into()),
                harness: Some("pi".into()),
                model: Some("luna".into()),
                effort: None,
                dir: Some(PathBuf::from("other")),
                auth_dir: Some(PathBuf::from("alt-auth")),
                logins: Vec::new(),
                wrapper: vec!["/bin/cli-wrap".into()],
                args: vec!["--from-cli".into()],
                seat: None,
            },
            &cwd,
        )
        .unwrap();

        assert_eq!(merged.id.as_deref(), Some("worker"));
        assert_eq!(merged.harness.as_deref(), Some("pi"));
        assert_eq!(merged.model.as_deref(), Some("luna"));
        assert_eq!(merged.dir, cli_dir);
        assert_eq!(merged.wrapper, ["/bin/cli-wrap"]);
        assert_eq!(merged.args, ["--from-cli"]);
        assert!(merged.manage);
        assert_eq!(merged.manage_explicit, Some(true));
        assert!(merged.dir_explicit);
        assert_eq!(merged.sandbox.auth_dir, Some(cwd.join("alt-auth")));
        assert_eq!(
            merged.sandbox.ro,
            vec![
                cwd.join("rel-ro"),
                PathBuf::from("~/tilde-ro"),
                PathBuf::from("/abs/ro"),
            ]
        );
        assert_eq!(
            merged.sandbox.rw,
            vec![
                cwd.join("rel-rw"),
                PathBuf::from("~/tilde-rw"),
                PathBuf::from("/abs/rw"),
            ]
        );
        assert!(merged.sandbox.offline);
        assert_eq!(merged.sandbox.git.as_deref(), Some("Chief <chief@local>"));
        assert_eq!(
            merged.sandbox.env,
            BTreeMap::from([("K".into(), "V".into())])
        );

        let mut file_rel_auth = file;
        file_rel_auth.sandbox.auth_dir = Some(PathBuf::from("file-auth"));
        let kept = merge_start_params(file_rel_auth, StartOverrides::default(), &cwd).unwrap();
        assert_eq!(kept.dir, file_dir);
        assert!(kept.dir_explicit);
        assert_eq!(kept.wrapper, ["/bin/file-wrap"]);
        assert_eq!(kept.args, ["--from-file"]);
        assert_eq!(kept.sandbox.auth_dir, Some(cwd.join("file-auth")));
    }

    #[test]
    fn seat_start_says_what_was_asked_for() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir(cwd.join("work")).unwrap();
        let seat = |file: AgentFile| {
            let cli = StartOverrides {
                seat: Some("reviewer".into()),
                ..StartOverrides::default()
            };
            merge_start_params(file, cli, &cwd).unwrap()
        };

        let bare = seat(AgentFile::default());
        assert_eq!(bare.seat.as_deref(), Some("reviewer"));
        assert!(bare.id.is_none());
        assert_eq!(bare.dir, cwd);
        assert!(!bare.dir_explicit && !bare.manage);
        assert_eq!(bare.manage_explicit, None);

        let off = seat(parse_agent_file("manage = false\ndir = \"work\"").unwrap());
        assert_eq!(off.manage_explicit, Some(false));
        assert!(!off.manage);
        assert!(off.dir_explicit);
        assert_eq!(off.dir, cwd.join("work"));
    }

    #[test]
    fn noncanonical_relative_ro_rw_are_joined_without_canonicalizing() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(tmp.path()).unwrap();
        let file = parse_agent_file(
            r#"
[sandbox]
ro = ["nonexistent/./sub", "~"]
rw = ["another/../rel"]
auth_dir = "~/kept"
"#,
        )
        .unwrap();
        let merged = merge_start_params(file, StartOverrides::default(), &cwd).unwrap();
        assert_eq!(
            merged.sandbox.ro,
            vec![cwd.join("nonexistent/./sub"), PathBuf::from("~")]
        );
        assert_eq!(merged.sandbox.rw, vec![cwd.join("another/../rel")]);
        assert_eq!(merged.sandbox.auth_dir, Some(PathBuf::from("~/kept")));
    }
}
