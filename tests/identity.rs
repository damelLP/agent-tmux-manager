//! Seat identity through the real CLI, daemon and /usr/bin/bwrap. Only the harness is faked.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;
use support::agent_id;

use atm_cli::client::{self, CallError};
use atm_core::paths::Paths;
use atm_core::registry::Record;
use atmd::procid::Held;
use atmd::registry::Registry;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::Atmd;

const ATMD: &str = env!("CARGO_BIN_EXE_atmd");
const FAKE_AGENT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin/fake-agent");

struct Desk {
    daemon: Option<Atmd>,
    fixture: tempfile::TempDir,
    _state: tempfile::TempDir,
    paths: Paths,
    home: PathBuf,
    work: PathBuf,
}

impl Desk {
    fn new() -> Self {
        // The socket must have a short path, but sandbox grants cannot point into /tmp: the fixture goes in
        // cargo's own temp folder under target/, outside the source tree.
        let state = tempfile::tempdir_in("/tmp").unwrap();
        let fixture = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let paths = Paths::at(state.path());
        let home = fixture.path().join("home");
        let work = fixture.path().join("work");
        fs::create_dir(&work).unwrap();
        fs::create_dir_all(home.join("bin")).unwrap();
        // Captured: claude 2.1.335 and pi 1.6.1, 2026-12-03 (global skill paths).
        for skills in [".claude/skills", ".pi/agent/skills"] {
            write_skill(&home.join(skills), "personal");
        }
        let claude = home.join("bin/claude");
        let pi = home.join("bin/pi");
        support::copy_executables(&[
            (Path::new(FAKE_AGENT), &claude),
            (Path::new(FAKE_AGENT), &pi),
        ]);
        let mut desk = Self {
            daemon: None,
            fixture,
            _state: state,
            paths,
            home,
            work,
        };
        desk.restart();
        desk
    }

    fn restart(&mut self) {
        self.daemon = None;
        let mut daemon = Atmd {
            child: Command::new(ATMD)
                .env_clear() // Also removes ATM_CORE_BWRAP, ATM_SOCKET and ATM_AGENT.
                .env("HOME", &self.home)
                .env("ATM_CORE_HOME", &self.paths.root)
                .env(
                    "PATH",
                    std::env::join_paths([self.home.join("bin"), "/usr/bin".into(), "/bin".into()])
                        .unwrap(),
                )
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = daemon.child.try_wait().unwrap() {
                panic!("atmd exited ({status}): {}", daemon.stderr());
            }
            match client::call(
                &self.paths.socket(),
                "list",
                Value::Null,
                Duration::from_secs(1),
            ) {
                Ok(_) => break,
                Err(CallError::NotRunning(_)) => (),
                error => panic!("atmd did not answer list: {error:?}"),
            }
            assert!(Instant::now() < deadline, "timed out waiting for atmd");
            thread::sleep(Duration::from_millis(10));
        }
        self.daemon = Some(daemon);
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new("/usr/bin/timeout")
            .args(["--kill-after=1s", "15s"])
            .arg(Path::new(ATMD).with_file_name("atm"))
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env("ATM_CORE_HOME", &self.paths.root)
            .current_dir(&self.work)
            .output()
            .unwrap()
    }

    fn atm(&self, args: &[&str]) -> String {
        let out = self.cli(args);
        assert!(out.status.success(), "atm {args:?} failed: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn refused(&self, args: &[&str], why: &str) {
        let out = self.cli(args);
        assert_eq!(out.status.code(), Some(1), "atm {args:?}: {out:?}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.contains(why), "atm {args:?}: {stderr}");
    }

    fn new_seat(&self, id: &str, fields: &[&str]) {
        let mut args = vec!["seat", "new", id];
        args.extend_from_slice(fields);
        self.atm(&args);
    }

    fn start_seat(&self, id: &str, flags: &[&str]) -> Record {
        let mut args = vec!["start", "--seat", id];
        args.extend_from_slice(flags);
        self.atm(&args);
        self.record(id)
    }

    fn record(&self, id: &str) -> Record {
        self.registry().get(&agent_id(id)).unwrap().unwrap()
    }

    fn registry(&self) -> Registry {
        Registry::new(self.paths.clone())
    }

    fn handover(&self, id: &str) -> PathBuf {
        self.paths
            .seat_notes(&id.parse().unwrap())
            .join("handover.md")
    }

    fn library(&self) {
        for skill in ["base", "shared1", "unused"] {
            write_skill(&self.paths.shared_skills(), skill);
        }
        fs::write(self.paths.skill_defaults(), "skills = ['base']\n").unwrap();
        write_mcp(
            &self.paths.shared_mcps(),
            "m1",
            r#"{"command":"/bin/true"}"#,
        );
        write_mcp(
            &self.paths.shared_mcps(),
            "m2",
            r#"{"url":"https://mcp.example.invalid/"}"#,
        );
    }

    /// Run a fixed script inside the named box. `fake-agent` says the verdict even if the tool fails,
    /// so only an in-box success marker counts as proof that the script passed.
    fn probe(&self, id: &str, cwd: &Path, script: &str) -> String {
        let ok = cwd.join(".identity-ok");
        if ok.exists() {
            fs::remove_file(&ok).unwrap();
        }
        fs::write(cwd.join(".identity-probe"), script).unwrap();
        let reply = self.atm(&[
            "send", id, "--wait",
            "run timeout 10s sh -eu .identity-probe > .identity-log 2>&1 && touch .identity-ok ; say probe complete",
        ]);
        assert!(
            reply.ends_with(&format!("\n{id}: probe complete\n")),
            "{reply:?}"
        );
        let log = fs::read_to_string(cwd.join(".identity-log")).unwrap_or_default();
        assert!(ok.is_file(), "boxed {id} failed:\n{log}\nscript:\n{script}");
        log
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.daemon = None;
        // These records came only from our disposable daemon. pidfds guard against PID reuse.
        for record in self.registry().all().into_iter().flatten() {
            if let Ok(Some(launcher)) = Held::open(record.launcher) {
                let _ = launcher.signal(libc::SIGTERM);
                if !launcher.exited(Duration::from_secs(2)).unwrap_or(false) {
                    let _ = launcher.signal(libc::SIGKILL);
                }
            }
            if let Ok(Some(agent)) = Held::open(record.agent) {
                let _ = agent.signal(libc::SIGKILL);
            }
        }
    }
}

fn write_skill(root: &Path, name: &str) {
    fs::create_dir_all(root.join(name)).unwrap();
    fs::write(root.join(name).join("SKILL.md"), format!("# {name}\n")).unwrap();
}

fn write_mcp(root: &Path, name: &str, definition: &str) {
    fs::create_dir_all(root).unwrap();
    fs::write(root.join(format!("{name}.json")), definition).unwrap();
}

fn assert_lines(output: &str, lines: &[&str]) {
    for line in lines {
        assert!(
            output.lines().any(|actual| actual.trim() == *line),
            "missing {line:?} in:\n{output}"
        );
    }
}

#[test]
fn seat_create_show_and_private_notes_hidden() {
    let d = Desk::new();
    d.library();
    d.new_seat(
        "r",
        &[
            "--summary",
            "Reviews changes",
            "--responsibilities",
            "Audit each migration.",
            "--harness",
            "claude",
            "--model",
            "fixture-model",
            "--skill",
            "shared1",
            "--mcp",
            "m1",
        ],
    );
    assert!(d.paths.seat_config(&"r".parse().unwrap()).is_file());
    assert_eq!(fs::read_to_string(d.handover("r")).unwrap(), "");
    write_skill(&d.paths.seat_skills(&"r".parse().unwrap()), "local");
    write_mcp(
        &d.paths.seat_mcps(&"r".parse().unwrap()),
        "local-mcp",
        r#"{"command":"/bin/true"}"#,
    );
    fs::write(d.handover("r"), "private-note-sentinel").unwrap();

    let shown = d.atm(&["seat", "show", "r"]);
    assert_lines(
        &shown,
        &[
            "r  stopped",
            "summary: Reviews changes",
            "Audit each migration.",
            "harness: claude",
            "model: fixture-model",
            "base     baseline",
            "shared1  shared",
            "local    local",
            "m1         shared",
            "local-mcp  local",
        ],
    );
    for absent in ["private-note-sentinel", "handover.md", "unused", "m2"] {
        assert!(
            !shown.contains(absent),
            "unexpected {absent:?} in:\n{shown}"
        );
    }
}

#[test]
fn start_seat_uses_defaults_and_overrides_while_throwaways_keep_working() {
    let d = Desk::new();
    let seat_dir = d.fixture.path().join("seat-work");
    let auth = d.home.join(".claude-seat");
    fs::create_dir(&seat_dir).unwrap();
    fs::create_dir(&auth).unwrap();
    fs::write(
        d.work.join("seat-defaults.toml"),
        "[sandbox]\nauth_dir = '~/.claude-seat'\noffline = true\n",
    )
    .unwrap();
    d.new_seat(
        "r",
        &[
            "--harness",
            "claude",
            "--model",
            "claude-default",
            "--dir",
            seat_dir.to_str().unwrap(),
            "--manage",
            "-f",
            "seat-defaults.toml",
        ],
    );
    let r = d.start_seat("r", &[]);
    assert_eq!(r.seat.as_deref(), Some("r"));
    assert_eq!(r.harness, "claude");
    assert_eq!(r.model.as_deref(), Some("claude-default"));
    assert_eq!(r.dir, seat_dir);
    assert!(r.manage);
    assert!(r.grants.offline);
    assert_eq!(r.grants.custom_auth_dir.as_deref(), Some(auth.as_path()));
    d.probe(
        "r",
        &seat_dir,
        r#"test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude-seat""#,
    );
    d.atm(&["stop", "r"]);

    d.refused(&["start", "--seat", "missing"], "seat 'missing' not found");
    d.refused(&["start", "r"], "start it with --seat r");
    d.atm(&["start", "helper"]);
    assert!(d.record("helper").seat.is_none());
    let generated = d.atm(&["start"]);
    let id = generated.split_whitespace().next().unwrap();
    assert!(id.starts_with("claude-"), "{generated}");
    assert!(d.record(id).seat.is_none());

    fs::write(
        d.work.join("override.toml"),
        "model = 'file-model'\nmanage = false\n",
    )
    .unwrap();
    let overridden = d.start_seat(
        "r",
        &[
            "-f",
            "override.toml",
            "--dir",
            d.work.to_str().unwrap(),
            "--model",
            "explicit-model",
            "--auth-dir",
            d.home.join(".claude").to_str().unwrap(),
        ],
    );
    assert_eq!(overridden.dir, d.work);
    assert_eq!(overridden.model.as_deref(), Some("explicit-model"));
    assert!(!overridden.manage);
    assert_eq!(
        overridden.grants.custom_auth_dir,
        Some(d.home.join(".claude"))
    );
    d.atm(&["stop", "r"]);

    #[cfg(feature = "pi")]
    {
        // Switching harness without explicit model or auth must not carry over the Claude defaults.
        fs::write(d.home.join(".pi/agent/auth.json"), "{}").unwrap();
        let pi = d.start_seat("r", &["--harness", "pi"]);
        assert_eq!(pi.harness, "pi");
        assert_eq!(pi.model, None);
        assert_eq!(pi.grants.custom_auth_dir, None);
        d.probe(
            "r",
            &seat_dir,
            r#"
test "$(cat "$HOME/.pi/agent/auth.json")" = '{}'
test ! -e "$HOME/.claude-seat"
"#,
        );
    }
}

#[cfg(feature = "pi")]
#[test]
fn pi_memory_survives_a_restart_in_the_seats_own_notes() {
    let d = Desk::new();
    let package = d
        .home
        .join(".pi/agent/git/github.com/rnavarro/pi-claude-memory/src");
    fs::create_dir_all(&package).unwrap();
    fs::write(package.join("index.ts"), "").unwrap();
    fs::create_dir_all(d.home.join(".claude")).unwrap();
    fs::write(d.home.join(".claude/host-only"), "sentinel").unwrap();
    d.new_seat("r", &["--harness", "pi"]);
    d.start_seat("r", &[]);
    d.probe(
        "r",
        &d.work,
        r#"
        test ! -e "$HOME/.claude/host-only"
        test "$CLAUDE_CONFIG_DIR" = "$ATM_CORE_HOME/seats/r/notes/pi-memory"
        mkdir -p "$CLAUDE_CONFIG_DIR/projects/test/memory"
        printf 'remember\n' > "$CLAUDE_CONFIG_DIR/projects/test/memory/entry.md"
    "#,
    );
    d.atm(&["stop", "r"]);
    d.start_seat("r", &[]);
    d.probe(
        "r",
        &d.work,
        r#"test "$(cat "$CLAUDE_CONFIG_DIR/projects/test/memory/entry.md")" = remember"#,
    );
}

#[test]
fn boxed_seat_me_and_rw_ro_boundaries() {
    let d = Desk::new();
    d.library();
    d.new_seat(
        "r",
        &[
            "--summary",
            "Review",
            "--responsibilities",
            "Read every patch.",
            "--skill",
            "shared1",
            "--mcp",
            "m1",
        ],
    );
    d.new_seat("s", &[]);
    fs::write(d.handover("r"), "previous handover\n").unwrap();
    fs::write(d.handover("s"), "peer private note\n").unwrap();
    d.start_seat("r", &[]);
    d.atm(&["start", "helper"]);

    let login = Command::new("/usr/bin/id").arg("-un").output().unwrap();
    assert!(login.status.success());
    assert_eq!(
        d.atm(&["me"]),
        format!("@{}", String::from_utf8(login.stdout).unwrap())
    );
    assert_eq!(d.probe("helper", &d.work, "atm me"), "helper (ephemeral)\n");

    let me = d.probe("r", &d.work, r#"
atm me
r=$ATM_CORE_HOME/seats/r
test "$(cat "$r/notes/handover.md")" = 'previous handover'
printf 'new handover\n' > "$r/notes/handover.md"
mkdir "$r/skills/my-proc"
printf '# my procedure\n' > "$r/skills/my-proc/SKILL.md"
python3 - "$r/responsibilities.md" "$r/seat.toml" "$ATM_CORE_HOME/skills/shared1/SKILL.md" "$ATM_CORE_HOME/seats/s/notes" <<'PY'
import errno, sys
from pathlib import Path
for name in sys.argv[1:4]:
    path = Path(name)
    assert path.read_bytes(), path
    try:
        with path.open('ab'):
            pass
    except OSError as error:
        assert error.errno == errno.EROFS, error
    else:
        raise AssertionError(f'{path} allowed a write-open')
path = Path(sys.argv[4])
try:
    path.stat()
except FileNotFoundError:
    pass
else:
    raise AssertionError(f'{path} is visible')
PY
"#);
    assert_lines(
        &me,
        &[
            "r  running",
            "summary: Review",
            "Read every patch.",
            "shared1  shared",
            "m1  shared",
            &format!(
                "notes: {}",
                d.paths.seat_notes(&"r".parse().unwrap()).display()
            ),
            &format!("handover: {}", d.handover("r").display()),
            &format!(
                "local skills: {}",
                d.paths.seat_skills(&"r".parse().unwrap()).display()
            ),
        ],
    );
    assert_eq!(
        fs::read_to_string(d.handover("r")).unwrap(),
        "new handover\n"
    );
    assert_eq!(
        fs::read_to_string(
            d.paths
                .seat_skills(&"r".parse().unwrap())
                .join("my-proc/SKILL.md")
        )
        .unwrap(),
        "# my procedure\n"
    );
}

#[cfg(feature = "pi")]
#[test]
fn cross_harness_handover_preserves_notes_and_message_history() {
    let d = Desk::new();
    d.new_seat(
        "r",
        &[
            "--harness",
            "claude",
            "--responsibilities",
            "Review database migrations.",
        ],
    );
    d.start_seat("r", &[]);
    let write_note =
        r#"printf 'Resume with migration 0042\n' > "$ATM_CORE_HOME/seats/r/notes/handover.md""#;
    d.probe("r", &d.work, write_note);
    assert!(d
        .atm(&["send", "r", "--wait", "say Claude verdict"])
        .ends_with("\nr: Claude verdict\n"));
    let old_history = d.atm(&["history", "r"]);
    d.atm(&["stop", "r"]);
    let pi = d.start_seat("r", &["--harness", "pi"]);
    assert_eq!(pi.seat.as_deref(), Some("r"));
    assert!(d
        .atm(&["send", "r", "--wait", "say Pi verdict"])
        .ends_with("\nr: Pi verdict\n"));

    // Captured: pi 1.6.1, 2026-12-03. The fake echoes each user prompt as a message_end event.
    let log = fs::read_to_string(pi.output).unwrap();
    let first_prompt = log
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["type"] == "message_end" && event["message"]["role"] == "user")
        .expect("Pi did not echo a user prompt");
    let text = first_prompt["message"]["content"][0]["text"]
        .as_str()
        .unwrap();
    for snippet in [
        "Seat: r",
        "Review database migrations.",
        "Resume with migration 0042",
        "> say Pi verdict",
    ] {
        assert!(text.contains(snippet), "missing {snippet:?} in:\n{text}");
    }
    let history = d.atm(&["history", "r"]);
    let new_history = history
        .strip_prefix(&old_history)
        .expect("Claude history did not survive the switch");
    assert!(
        old_history.contains("m4  r  Claude verdict  (reply to m3)"),
        "{old_history}"
    );
    assert!(
        new_history.contains("m6  r  Pi verdict  (reply to m5)"),
        "{history}"
    );
}

#[test]
fn only_the_selected_login_is_visible_in_the_box() {
    let d = Desk::new();
    let [a, b] = ["A", "B"].map(|name| d.fixture.path().join(name));
    for dir in [&a, &b] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("test-marker"), "fixture").unwrap();
    }
    d.new_seat(
        "r",
        &[
            "--login",
            a.to_str().unwrap(),
            "--login",
            b.to_str().unwrap(),
        ],
    );
    d.start_seat("r", &[]);
    d.probe("r",&d.work,&format!("test \"$CLAUDE_CONFIG_DIR\" = '{}'\ntest -f \"$CLAUDE_CONFIG_DIR/test-marker\"\ntest ! -e '{}/test-marker'",a.display(),b.display()));
    d.atm(&["stop", "r"]);
}

#[cfg(feature = "pi")]
#[test]
fn pi_can_mount_the_selected_login_at_its_usual_in_box_name() {
    let d = Desk::new();
    let default = d.home.join(".pi");
    let b = d.fixture.path().join("B");
    fs::create_dir(&b).unwrap();
    fs::write(b.join("selected"), "fixture").unwrap();
    fs::write(default.join("unselected"), "fixture").unwrap();
    d.new_seat(
        "r",
        &[
            "--harness",
            "pi",
            "--login",
            b.to_str().unwrap(),
            "--login",
            default.to_str().unwrap(),
        ],
    );
    d.start_seat("r", &[]);
    d.probe(
        "r",
        &d.work,
        "test -f \"$HOME/.pi/selected\" && test ! -e \"$HOME/.pi/unselected\"",
    );
    d.atm(&["stop", "r"]);
}

#[test]
fn personal_global_skills_are_masked_inside_seat_box() {
    let d = Desk::new();
    d.library();
    d.new_seat("r", &["--skill", "shared1", "--mcp", "m1"]);
    write_skill(&d.paths.seat_skills(&"r".parse().unwrap()), "local");
    write_mcp(
        &d.paths.seat_mcps(&"r".parse().unwrap()),
        "local-mcp",
        r#"{"command":"/bin/false"}"#,
    );
    // Captured: claude 2.1.335 and pi 1.6.1, 2026-12-03 (the runtime config and Pi overlay).
    fs::write(
        d.home.join(".pi/agent/mcp.json"),
        r#"{"mcpServers":{"personal":{"command":"/bin/false"}}}"#,
    )
    .unwrap();
    let harnesses = [
        (
            "claude",
            ".claude/skills",
            "$ATM_CORE_HOME/agents/r/seat-runtime/mcp.json",
        ),
        #[cfg(feature = "pi")]
        ("pi", ".pi/agent/skills", "$HOME/.pi/agent/mcp.json"),
    ];
    for (harness, skills, config) in harnesses {
        d.start_seat("r", &["--harness", harness]);
        d.probe(
            "r",
            &d.work,
            &format!(
                r##"
for skill in base shared1; do
    test "$(cat "$ATM_CORE_HOME/skills/$skill/SKILL.md")" = "# $skill"
done
test "$(cat "$ATM_CORE_HOME/seats/r/skills/local/SKILL.md")" = '# local'
test ! -e "$ATM_CORE_HOME/skills/unused"
test ! -e "$HOME/{skills}/personal"
python3 - "{config}" <<'PY'
import json, sys
with open(sys.argv[1]) as f:
    servers = json.load(f)['mcpServers']
assert set(servers) == {{'m1', 'local-mcp'}}, servers
assert servers['m1']['command'] == '/bin/true', servers
assert servers['local-mcp']['command'] == '/bin/false', servers
PY
"##
            ),
        );
        d.atm(&["stop", "r"]);
        assert!(d.home.join(skills).join("personal/SKILL.md").is_file());
    }

    // A host editor can put unknown names into TOML even if seat.new validates them.
    d.new_seat("broken", &[]);
    for (toml, error) in [
        (
            "skills = ['not-installed']",
            "unknown skill 'not-installed'",
        ),
        ("mcps = ['not-installed']", "unknown MCP 'not-installed'"),
    ] {
        fs::write(d.paths.seat_config(&"broken".parse().unwrap()), toml).unwrap();
        d.refused(&["start", "--seat", "broken"], error);
    }
    #[cfg(feature = "codex")]
    {
        d.new_seat("http", &["--harness", "codex", "--mcp", "m2"]);
        d.refused(
            &["start", "--seat", "http"],
            "does not support HTTP seat MCPs yet (MCP 'm2')",
        );
        assert!(!d.paths.seat_runtime(&agent_id("http")).exists());
    }
}

#[test]
fn list_shows_running_summaries_and_all_shows_stopped_seats() {
    let d = Desk::new();
    d.new_seat("r", &["--summary", "On-call reviewer"]);
    d.new_seat("s", &["--summary", "Maintains schema"]);
    d.start_seat("r", &[]);
    d.start_seat("s", &[]);
    d.atm(&["stop", "s"]);
    assert_eq!(d.atm(&["list"]), "r  idle  On-call reviewer\n");
    assert_eq!(
        d.atm(&["list", "--all"]),
        "r  idle     On-call reviewer\ns  stopped  Maintains schema\n"
    );
}

#[test]
fn agent_discovers_peer_via_list_and_seat_show_and_messages_it() {
    let d = Desk::new();
    d.new_seat("a", &[]);
    d.new_seat(
        "b",
        &[
            "--summary",
            "Owns the schema",
            "--responsibilities",
            "Checks database migrations.",
        ],
    );
    d.start_seat("a", &[]);
    d.start_seat(
        "b",
        &[
            "--harness",
            if cfg!(feature = "pi") { "pi" } else { "claude" },
        ],
    );
    d.probe(
        "a",
        &d.work,
        r#"
b=$(atm list | awk '$2 == "idle" && $3 == "Owns" && $4 == "the" && $5 == "schema" { print $1 }')
test "$b" = b
view=$(atm seat show "$b")
printf '%s\n' "$view" | grep -F 'Checks database migrations.'
answer=$(atm send "$b" --blocker 'say Migration verified')
printf '%s\n' "$answer" | grep -x 'b: Migration verified'
"#,
    );
    assert_eq!(
        d.atm(&["history", "a", "b"]),
        "m2  a  say Migration verified\nm3  b  Migration verified  (reply to m2)\n"
    );
}

#[test]
fn chief_manages_seats_within_bounds_while_worker_is_refused() {
    let d = Desk::new();
    d.library();
    let repo = d.fixture.path().join("repo");
    let sub = repo.join("sub");
    let outside = d.fixture.path().join("outside");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(d.work.join("chief.toml"), "[sandbox]\nrw = ['../repo']\n").unwrap();
    fs::write(
        d.work.join("too-wide.toml"),
        "[sandbox]\nrw = ['../outside']\n",
    )
    .unwrap();
    d.new_seat("chief", &["--manage", "--mcp", "m1", "-f", "chief.toml"]);
    d.new_seat("spare", &["--summary", "Spare seat"]);
    d.start_seat("chief", &[]);
    d.probe(
        "chief",
        &d.work,
        r#"
atm seat new w --dir ../repo/sub --mcp m1
atm start --seat w
if atm seat new rejected-mcp --mcp m2 > refusal 2>&1; then exit 1; fi
grep -F "MCP 'm2' is not granted to caller" refusal
if atm seat new rejected-rw -f too-wide.toml > refusal 2>&1; then exit 1; fi
grep -Fx "atm: the seat's sandbox settings are not allowed for this caller" refusal
"#,
    );
    let worker = d.record("w");
    assert_eq!(worker.seat.as_deref(), Some("w"));
    assert_eq!(worker.dir, sub);
    assert_eq!(worker.mcps, ["m1"]);
    assert!(!worker.manage);
    d.probe(
        "w",
        &sub,
        r#"
refused() {
    if atm seat "$@" > refusal 2>&1; then exit 1; fi
    grep -F 'w is not allowed to manage seats' refusal
}
refused new surprise
refused update spare --summary 'should not change'
refused rm spare
"#,
    );
    for absent in ["rejected-mcp", "rejected-rw", "surprise"] {
        assert!(!d.paths.seat(&absent.parse().unwrap()).exists());
    }
    assert_lines(&d.atm(&["seat", "show", "spare"]), &["summary: Spare seat"]);
}

#[test]
fn subscription_usage_is_per_login_cached_and_restricted() {
    let d = Desk::new();
    let harness = if cfg!(feature = "pi") { "pi" } else { "claude" };
    d.new_seat("chief", &["--manage", "--harness", harness]);
    d.new_seat("worker", &["--harness", harness]);
    d.start_seat("chief", &[]);
    d.start_seat("worker", &[]);

    for login in [".claude-alt", ".claude-no-plan", ".not-claude"] {
        fs::create_dir(d.home.join(login)).unwrap();
    }
    for (seat, config) in [
        (
            "rollover",
            "[sandbox]\nlogins = ['~/.claude', '~/.claude-alt', '~/.missing']\n",
        ),
        (
            "also-alt",
            "harness = 'claude'\n[sandbox]\nauth_dir = '~/.claude-alt'\n",
        ),
        ("no-plan", "[sandbox]\nauth_dir = '~/.claude-no-plan'\n"),
        (
            "other",
            "harness = 'pi'\n[sandbox]\nauth_dir = '~/.not-claude'\n",
        ),
    ] {
        let name = seat.parse().unwrap();
        fs::create_dir(d.paths.seat(&name)).unwrap();
        fs::write(d.paths.seat_config(&name), config).unwrap();
    }
    fs::write(
        d.home.join("usage.json"),
        include_str!("fixtures/claude-usage.json"),
    )
    .unwrap();
    support::write_executable(&d.home.join("bin/claude"), br#"#!/bin/sh
set -eu
[ "$1" = -p ]
IFS= read -r request
case "$request" in *'"subtype":"get_usage"'*) ;; *) exit 3 ;; esac
case "$request" in *'"skip_behaviors":true'*) ;; *) exit 3 ;; esac
if IFS= read -r unexpected; then exit 4; fi
printf '%s\n' "${CLAUDE_CONFIG_DIR##*/}" >> "$HOME/usage.log"
if [ "${CLAUDE_CONFIG_DIR##*/}" = .claude-no-plan ]; then
    printf '%s\n' '{"type":"control_response","response":{"request_id":"u1","subtype":"success","response":{"rate_limits_available":false}}}'
else
    tr -d '\n' < "$HOME/usage.json"
    printf '\n'
fi
"#, 0o755);

    d.probe(
        "worker",
        &d.work,
        r#"
if atm usage > refusal 2>&1; then exit 1; fi
grep -F 'worker is not allowed to manage subscription usage' refusal
"#,
    );
    assert!(!d.home.join("usage.log").exists());
    d.probe("chief", &d.work, "atm usage | grep -F '7d Fable *'");

    let table = d.atm(&["usage"]);
    assert!(table.starts_with("HARNESS  LOGIN"));
    assert!(table.contains("7d Fable *"));
    assert!(table.contains("subscription usage unavailable"));
    let data = d.atm(&["usage", "--json"]);
    let rows: Vec<atm_protocol::UsageRow> = data
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(rows.len(), 5); // agy is not installed in the test daemon's PATH.
    let fable = &rows[3];
    assert_eq!(fable.login.as_deref(), Some("~/.claude-alt"));
    assert_eq!(fable.used_percent, Some(63.1));
    assert_eq!(fable.resets_at, Some(1797004799));
    assert!(fable.binding);
    assert!(rows[4].error.is_some());
    let log = fs::read_to_string(d.home.join("usage.log")).unwrap();
    let mut calls: Vec<_> = log.lines().collect();
    calls.sort_unstable();
    assert_eq!(calls, [".claude", ".claude-alt", ".claude-no-plan"]);
}

#[cfg(feature = "codex")]
#[test]
fn codex_usage_reads_only_chatgpt_accounts() {
    let d = Desk::new();
    fs::remove_dir_all(d.home.join(".claude")).unwrap(); // This test has only fake Codex logins.
    for login in [".codex", ".codex-key"] {
        fs::create_dir(d.home.join(login)).unwrap();
    }
    let seat = "key".parse().unwrap();
    fs::create_dir_all(d.paths.seat(&seat)).unwrap();
    fs::write(
        d.paths.seat_config(&seat),
        "harness = 'codex'\n[sandbox]\nlogins = ['~/.codex-key']\n",
    )
    .unwrap();
    fs::write(
        d.home.join("usage.json"),
        include_str!("fixtures/codex-usage.json"),
    )
    .unwrap();
    let codex = d.home.join("bin/codex");
    support::write_executable(&codex, br#"#!/bin/sh
set -eu
[ "$1" = app-server ]
request() {
    IFS= read -r line
    case "$line" in *'"method":"'"$1"'"'*) ;; *) exit 3 ;; esac
}
request initialize
printf '%s\n' '{"id":1,"result":{"userAgent":"codex/0.174.0","platformFamily":"unix","platformOs":"linux"}}'
request initialized
request account/read
case "${CODEX_HOME##*/}" in
  .codex) type=chatgpt ;;
  .codex-key) type=apiKey ;;
  *) exit 4 ;;
esac
printf '{"id":2,"result":{"account":{"type":"%s"},"userId":null,"requiresOpenaiAuth":true}}\n' "$type"
request account/rateLimits/read
case "$line" in *'"excludeResetCreditDetails":true'*) ;; *) exit 5 ;; esac
printf '%s\n' "${CODEX_HOME##*/}" >> "$HOME/usage.log"
tr -d '\n' < "$HOME/usage.json"
printf '\n'
"#, 0o755);
    let output = d.atm(&["usage", "--json"]);
    let rows: Vec<atm_protocol::UsageRow> = output
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].harness, "openai");
    assert_eq!(rows[0].login.as_deref(), Some("~/.codex"));
    assert_eq!(rows[0].window.as_deref(), Some("5h"));
    assert!(rows[0].binding);
    assert_eq!(rows[1].window.as_deref(), Some("7d"));
    assert_eq!(rows[2].login.as_deref(), Some("~/.codex-key"));
    assert!(rows[2]
        .error
        .as_deref()
        .unwrap()
        .contains("not a ChatGPT login"));
    assert_eq!(
        fs::read_to_string(d.home.join("usage.log")).unwrap(),
        ".codex\n"
    );
}

#[cfg(feature = "agy")]
#[test]
fn agy_usage_reads_only_the_default_login() {
    let d = Desk::new();
    fs::remove_dir_all(d.home.join(".claude")).unwrap();
    for login in [".gemini/antigravity-cli", ".agy-alt"] {
        fs::create_dir_all(d.home.join(login)).unwrap();
    }
    let seat = "other-agy".parse().unwrap();
    fs::create_dir_all(d.paths.seat(&seat)).unwrap();
    fs::write(
        d.paths.seat_config(&seat),
        "harness = 'agy'\n[sandbox]\nlogins = ['~/.agy-alt']\n",
    )
    .unwrap();
    fs::write(
        d.home.join("agy-usage.txt"),
        include_str!("fixtures/agy-usage.txt"),
    )
    .unwrap();
    let agy = d.home.join("bin/agy");
    support::write_executable(
        &agy,
        br#"#!/bin/sh
set -eu
[ "$#" = 1 ] && [ "$1" = usage ] || exit 1
printf 'usage\n' >> "$HOME/usage.log"
cat "$HOME/agy-usage.txt"
"#,
        0o755,
    );

    let output = d.atm(&["usage", "--json"]);
    let rows: Vec<atm_protocol::UsageRow> = output
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let actual: Vec<_> = rows
        .iter()
        .map(|row| {
            assert_eq!(row.harness, "gemini");
            assert_eq!(row.login.as_deref(), Some("~/.gemini/antigravity-cli"));
            assert!(!row.binding && row.error.is_none());
            (
                row.window.as_deref().unwrap(),
                row.used_percent.unwrap(),
                row.resets_at.is_some(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            ("Gemini 5h", 2.0, true),
            ("Gemini 7d", 1.0, true),
            ("Claude+GPT 7d", 0.0, false),
            ("Claude+GPT 5h", 0.0, false),
        ]
    );
    assert_eq!(
        fs::read_to_string(d.home.join("usage.log")).unwrap(),
        "usage\n"
    );
}

#[test]
fn a_manager_reads_no_trace_whose_seat_it_does_not_share() {
    let d = Desk::new();
    d.library();
    let repo = d.fixture.path().join("repo");
    let sub = repo.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(d.work.join("chief.toml"), "[sandbox]\nrw = ['../repo']\n").unwrap();
    d.new_seat("chief", &["--manage", "--mcp", "m1", "-f", "chief.toml"]);
    d.start_seat("chief", &[]);
    // w is within chief's grants and MCPs, but its seat's notes are its own: what it reads of them, or gets from
    // its MCPs, is in its trace. t has no seat.
    d.probe(
        "chief",
        &d.work,
        "atm seat new w --dir ../repo/sub --mcp m1\natm start --seat w\n",
    );
    d.atm(&["start", "t", "--dir", sub.to_str().unwrap()]);
    for id in ["w", "t"] {
        d.atm(&["send", id, "--wait", "say done"]);
    }
    d.probe(
        "chief",
        &d.work,
        r#"
atm trace t | grep -F 'turn 1 ended'
if atm trace w > refusal 2>&1; then exit 1; fi
grep -F "you cannot read w's trace: it sits in seat w, whose own files and MCPs a trace can show" refusal
if atm trace w --step 1 > refusal 2>&1; then exit 1; fi
grep -F "you cannot read w's trace" refusal
"#,
    );
    // A person reads it.
    assert!(d.atm(&["trace", "w"]).contains("turn 1 ended"));
}

#[test]
fn seat_rm_refuses_while_running_and_preserves_history_after_stop() {
    let mut d = Desk::new();
    d.new_seat("r", &["--summary", "Continues after restart"]);
    let before = d.start_seat("r", &[]);
    d.refused(&["seat", "rm", "r"], "seat 'r' is currently running");
    assert!(d.paths.seat_config(&"r".parse().unwrap()).is_file());

    d.restart();
    assert_eq!(d.atm(&["list"]), "r  idle  Continues after restart\n");
    assert_eq!(d.record("r").launcher, before.launcher);
    assert!(d
        .atm(&["send", "r", "--wait", "say keep this answer"])
        .ends_with("\nr: keep this answer\n"));
    let history = d.atm(&["history", "r"]);
    assert!(
        history.contains("m2  r  keep this answer  (reply to m1)"),
        "{history}"
    );
    d.atm(&["stop", "r"]);
    d.atm(&["seat", "rm", "r"]);
    assert!(!d.paths.seat(&"r".parse().unwrap()).exists());
    assert_eq!(d.atm(&["history", "r"]), history);
}
