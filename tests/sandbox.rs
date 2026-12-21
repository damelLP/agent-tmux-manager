//! Daemon, CLI and messaging checks through real Linux namespaces.
//! Captured: bubblewrap 0.13.1, Claude 2.1.334 and pi 1.6.1, 2026-12-02.
//! Run from a checkout outside `/tmp` and `/var/tmp`: the auth override must be a valid login path.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;
use support::agent_id;

use atm_cli::client::{self, CallError};
use atm_core::address::Address;
use atm_core::paths::Paths;
use atm_core::registry::Record;
use atm_protocol::{code, Answer, HistoryLine, Sent};
use atmd::procid::{descendants, own_login, stat, Held};
use atmd::registry::Registry;
use atmd::seats::SeatStore;
use serde_json::{json, Value};
use std::fs;
#[cfg(feature = "pi")]
use std::net::TcpListener;
use std::os::unix::fs::{symlink, FileTypeExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::Atmd;

const WAIT: Duration = Duration::from_secs(10);
const ATMD: &str = env!("CARGO_BIN_EXE_atmd");
const BIN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin/fake-agent");

enum StateLocation {
    Temp,
    Default,
    XdgConfig,
    External,
    ExternalAlias,
}

struct Desk {
    daemon: Option<Atmd>,
    fixture: tempfile::TempDir,
    state_override: Option<tempfile::TempDir>,
    xdg_config: Option<tempfile::TempDir>,
    paths: Paths,
    home: PathBuf,
    work: PathBuf,
}

impl Desk {
    fn new() -> Self {
        Self::with_state(StateLocation::Temp)
    }

    fn with_state(location: StateLocation) -> Self {
        // Explicit auth overrides cannot live under /tmp or /var/tmp. The default state test
        // has no override and needs a short HOME for the kernel's Unix socket pathname limit.
        let temp = env!("CARGO_TARGET_TMPDIR");
        let (fixture, state_override) = match location {
            StateLocation::Temp => (
                tempfile::tempdir_in(temp),
                Some(tempfile::tempdir_in("/tmp")),
            ),
            StateLocation::Default | StateLocation::XdgConfig => {
                (tempfile::tempdir_in("/tmp"), None)
            }
            // A sibling outside HOME and the box's other standard masks (e.g. /tmp).
            StateLocation::External => {
                (tempfile::tempdir_in(temp), Some(tempfile::tempdir_in(temp)))
            }
            StateLocation::ExternalAlias => (
                tempfile::tempdir_in("/tmp"),
                Some(tempfile::tempdir_in(temp)),
            ),
        };
        let fixture = fixture.unwrap();
        let state_override = state_override.transpose().unwrap();
        let home = fixture.path().join("home");
        let work = fixture.path().join("work");
        let bin = home.join("bin");
        for dir in [
            home.join(".claude"),
            home.join(".pi/agent"),
            bin.clone(),
            work.clone(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let claude = bin.join("claude");
        let pi = bin.join("pi");
        support::copy_executables(&[(Path::new(BIN), &claude), (Path::new(BIN), &pi)]);
        let override_path = state_override.as_ref().map(|dir| {
            let state = if matches!(
                location,
                StateLocation::External | StateLocation::ExternalAlias
            ) {
                // A tool-tree alias to the state's parent must not also cover the workdir.
                let state = dir.path().join("state");
                fs::create_dir(&state).unwrap();
                state
            } else {
                dir.path().to_path_buf()
            };
            if matches!(location, StateLocation::ExternalAlias) {
                let alias = home.join("state-alias");
                symlink(&state, &alias).unwrap();
                alias
            } else {
                state
            }
        });
        // Keep the XDG config separate from the short, private HOME under /tmp: login
        // validation refuses shared temp folders regardless of the atm config check.
        let xdg_config = matches!(location, StateLocation::XdgConfig)
            .then(|| tempfile::tempdir_in(temp).unwrap());
        let paths = Paths::resolve(
            override_path.map(PathBuf::into_os_string),
            Some(home.clone().into()),
            xdg_config.as_ref().map(|dir| dir.path().into()),
        );
        if matches!(
            location,
            StateLocation::External | StateLocation::ExternalAlias
        ) {
            let state = fs::canonicalize(&paths.root).unwrap();
            let home = fs::canonicalize(&home).unwrap();
            assert!(
                !state.starts_with(&home)
                    && !["/tmp", "/var/tmp", "/run", "/dev", "/proc"]
                        .iter()
                        .any(|root| state.starts_with(root)),
                "external state must be outside HOME and the box's standard masks: {state:?}"
            );
        }
        let mut desk = Self {
            daemon: None,
            fixture,
            state_override,
            xdg_config,
            paths,
            home,
            work,
        };
        desk.restart();
        desk
    }

    fn command(&self, program: impl AsRef<Path>) -> Command {
        let mut command = Command::new(program.as_ref());
        command.env_clear().env("HOME", &self.home);
        if self.state_override.is_some() {
            command.env("ATM_CORE_HOME", &self.paths.root);
        }
        if let Some(dir) = &self.xdg_config {
            command.env("XDG_CONFIG_HOME", dir.path());
        }
        command
    }

    fn restart(&mut self) {
        self.restart_with_env(&[]);
    }

    fn restart_with_env(&mut self, extra: &[(&str, &Path)]) {
        self.daemon = None;
        let mut daemon = Atmd {
            child: self
                .command(ATMD)
                .envs(extra.iter().copied())
                .env(
                    "PATH",
                    std::env::join_paths([self.home.join("bin"), "/usr/bin".into(), "/bin".into()])
                        .unwrap(),
                )
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        };
        until("atmd to finish reloading and answer", || {
            if let Some(status) = daemon.child.try_wait().unwrap() {
                panic!("atmd exited ({status}): {}", daemon.stderr());
            }
            match client::call(
                &self.paths.socket(),
                "list",
                Value::Null,
                Duration::from_secs(1),
            ) {
                Ok(_) => true,
                Err(CallError::NotRunning(_)) => false,
                other => panic!("atmd did not answer list: {other:?}"),
            }
        });
        self.daemon = Some(daemon);
    }

    fn atm_output(&self, args: &[&str]) -> Output {
        self.command("/usr/bin/timeout")
            .args(["--kill-after=1s", "15s"])
            .arg(Path::new(ATMD).with_file_name("atm"))
            .args(args)
            .current_dir(&self.work)
            .output()
            .unwrap()
    }

    fn atm(&self, args: &[&str]) -> String {
        success(&format!("atm {args:?}"), self.atm_output(args))
    }

    fn start(&self, id: &str, flags: &[&str]) -> Record {
        let mut args = vec!["start", id];
        args.extend_from_slice(flags);
        self.atm(&args);
        self.registry().get(&agent_id(id)).unwrap().unwrap()
    }

    fn registry(&self) -> Registry {
        Registry::new(self.paths.clone())
    }

    /// `fake-agent` reports its scripted verdict even when a tool exits nonzero. Check the tool's marker as well.
    fn probe(&self, id: &str, cwd: &Path, script: &str, verdict: &str) {
        let ok = cwd.join(".probe-ok");
        if ok.exists() {
            fs::remove_file(&ok).unwrap();
        }
        fs::write(cwd.join(".probe"), format!("set -eu\n{script}\n")).unwrap();
        let turn = format!("run sh .probe > .probe-log 2>&1 && touch .probe-ok ; say {verdict}");
        let reply = self.atm(&["send", id, "--wait", &turn]);
        assert!(
            reply.ends_with(&format!("\n{id}: {verdict}\n")),
            "{reply:?}"
        );
        assert!(
            ok.is_file(),
            "boxed {id} failed:\n{}\nprobe:\n{script}",
            fs::read_to_string(cwd.join(".probe-log")).unwrap_or_default()
        );
    }
}

fn config_mount_refused(out: Output, path: &Path) {
    assert!(!out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        format!(
            "atm: forbidden mount path {}: the atm config folder, or a folder in or holding it, cannot be mounted\n",
            path.display()
        )
    );
}

#[test]
fn seat_update_refuses_atm_config_as_login() {
    let d = Desk::with_state(StateLocation::XdgConfig);
    let config = d.paths.preferred_config();
    let login = config.parent().unwrap();
    fs::create_dir_all(login).unwrap();
    d.atm(&["seat", "new", "reader", "--dir", "."]);
    config_mount_refused(
        d.atm_output(&[
            "seat",
            "update",
            "reader",
            "--login",
            login.to_str().unwrap(),
        ]),
        login,
    );
}

#[test]
fn start_refuses_a_saved_atm_config_login() {
    let d = Desk::with_state(StateLocation::XdgConfig);
    let config = d.paths.preferred_config();
    let login = config.parent().unwrap();
    fs::create_dir_all(login).unwrap();
    d.atm(&["seat", "new", "reader", "--dir", "."]);
    // Save the old setting directly: the daemon's seat-update validation is not involved.
    let saved = serde_json::from_value(json!({"name":"reader", "logins":[login]})).unwrap();
    SeatStore::new(d.paths.clone()).update(&saved).unwrap();

    config_mount_refused(d.atm_output(&["start", "--seat", "reader"]), login);
    assert!(d.registry().get(&agent_id("reader")).unwrap().is_none());
}

#[test]
fn boxed_agent_runs_from_a_relocated_nvm_package() {
    let d = Desk::new();
    let node = d.home.join("tools/nvm/versions/node/v24.0.0");
    let package = node.join("lib/node_modules/demo");
    fs::create_dir_all(&package).unwrap();
    fs::create_dir(node.join("bin")).unwrap();
    support::copy_executable(Path::new(BIN), &package.join("cli"));
    symlink("../lib/node_modules/demo/cli", node.join("bin/claude")).unwrap();
    symlink("tools/nvm", d.home.join(".nvm")).unwrap();
    let claude = d.home.join("bin/claude");
    fs::remove_file(&claude).unwrap();
    symlink("../.nvm/versions/node/v24.0.0/bin/claude", claude).unwrap();

    d.start("reader", &[]);
    d.probe(
        "reader",
        &d.work,
        &format!(
            "test -x '{0}/cli'; ! chmod u+w '{0}/cli'",
            package.display()
        ),
        "package is read-only",
    );
}

#[test]
fn boxed_agent_checks_all_known_login_sources_before_mounting_a_package() {
    let mut d = Desk::new();
    let package = d.home.join("bin");
    let store = SeatStore::new(d.paths.clone());
    d.atm(&["seat", "new", "reader", "--dir", "."]);
    let refused_package = |d: &Desk| {
        let out = d.atm_output(&["start", "demo"]);
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("overlaps a known harness login folder"),
            "{out:?}"
        );
        assert!(d.registry().get(&agent_id("demo")).unwrap().is_none());
    };
    let config = d.paths.seat_config(&"reader".parse().unwrap());
    let dir = json!(d.work);
    for (field, value) in [
        ("auth_dir", json!(package).to_string()),
        (
            "logins",
            json!([d.home.join("other-account"), package]).to_string(),
        ),
    ] {
        // Unrelated schema and seat-policy errors do not make these login paths unreadable.
        fs::write(
            &config,
            format!("dir = {dir}\nlead = 'reader'\nfuture_field = true\n[sandbox]\nro = false\n{field} = {value}\n"),
        )
        .unwrap();
        refused_package(&d);
    }
    store.remove(&"reader".parse().unwrap()).unwrap();
    for var in ["CODEX_HOME", "FREEHAND_HOME"] {
        d.restart_with_env(&[(var, &package)]);
        refused_package(&d);
    }
}

#[test]
fn boxed_agent_refuses_an_incomplete_login_inventory() {
    let d = Desk::new();
    d.atm(&["seat", "new", "reader", "--dir", "."]);
    let config = d.paths.seat_config(&"reader".parse().unwrap());
    let dir = json!(d.work);
    for (fixture, diagnostic) in [
        (
            "auth_dir = [\"malformed-login-fixture\"]",
            "cannot read seat 'reader' login configuration",
        ),
        (
            "auth_dir = \"relative-login-fixture\"",
            "seat 'reader': a known login root must be absolute",
        ),
    ] {
        fs::write(&config, format!("dir = {dir}\n[sandbox]\n{fixture}\n")).unwrap();
        let out = d.atm_output(&["start", "demo"]);
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(diagnostic),
            "{out:?}"
        );
        assert!(!String::from_utf8_lossy(&out.stderr).contains("login-fixture"));
        assert!(d.registry().get(&agent_id("demo")).unwrap().is_none());
    }
}

#[test]
fn seat_update_refuses_a_grant_that_holds_atm_config() {
    let d = Desk::with_state(StateLocation::XdgConfig);
    let config = d.paths.preferred_config();
    let folder = config.parent().unwrap().parent().unwrap();
    d.atm(&["seat", "new", "reader", "--dir", "."]);
    for grant in ["--rw", "--ro"] {
        config_mount_refused(
            d.atm_output(&["seat", "update", "reader", grant, folder.to_str().unwrap()]),
            folder,
        );
    }
}

#[test]
fn seat_new_refuses_a_working_folder_that_holds_atm_config() {
    let d = Desk::with_state(StateLocation::XdgConfig);
    let config = d.paths.preferred_config();
    let folder = config.parent().unwrap().parent().unwrap();
    config_mount_refused(
        d.atm_output(&["seat", "new", "reader", "--dir", folder.to_str().unwrap()]),
        folder,
    );
    assert!(!d.paths.seat(&"reader".parse().unwrap()).exists());
}

#[test]
fn seat_update_refuses_a_working_folder_that_holds_atm_config_without_saving() {
    let d = Desk::with_state(StateLocation::XdgConfig);
    let config = d.paths.preferred_config();
    let folder = config.parent().unwrap().parent().unwrap();
    d.atm(&["seat", "new", "reader", "--dir", "."]);
    let seat_config = d.paths.seat_config(&"reader".parse().unwrap());
    let before = fs::read(&seat_config).unwrap();

    config_mount_refused(
        d.atm_output(&[
            "seat",
            "update",
            "reader",
            "--dir",
            folder.to_str().unwrap(),
        ]),
        folder,
    );
    assert_eq!(fs::read(&seat_config).unwrap(), before);
}

#[test]
fn owner_cannot_create_or_update_a_seat_with_a_file_as_its_working_folder() {
    let d = Desk::new();
    let config = d.paths.seat_config(&"reader".parse().unwrap());
    let file = d.work.join("not-a-folder");
    let file_arg = file.to_str().unwrap();
    d.atm(&["seat", "new", "future", "--dir", file_arg]);
    fs::write(&file, "a regular file").unwrap();
    let refused = |args: &[&str]| {
        let out = d.atm_output(args);
        assert!(!out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "atm: the seat's working folder is not available\n"
        );
    };

    refused(&["seat", "new", "reader", "--dir", file_arg]);
    assert!(!config.exists());
    d.atm(&["seat", "new", "reader", "--dir", "."]);
    let before = fs::read(&config).unwrap();
    refused(&["seat", "update", "reader", "--dir", file_arg]);
    assert_eq!(fs::read(&config).unwrap(), before);
    refused(&["start", "--seat", "future"]);
}

#[test]
fn owner_can_save_an_existing_or_missing_working_folder() {
    let d = Desk::new();
    let store = SeatStore::new(d.paths.clone());
    let seat = "reader".parse().unwrap();
    let project = d.home.join("project");
    let future = d.home.join("future");
    fs::create_dir(&project).unwrap();
    assert!(!future.exists());
    d.atm(&["seat", "new", "reader", "--dir", future.to_str().unwrap()]);
    assert_eq!(
        store.load_config(&seat).unwrap().dir.as_ref(),
        Some(&future)
    );

    for dir in [&project, &future] {
        d.atm(&["seat", "update", "reader", "--dir", dir.to_str().unwrap()]);
        assert_eq!(store.load_config(&seat).unwrap().dir.as_ref(), Some(dir));
    }
}

#[test]
fn start_refuses_a_working_folder_that_holds_atm_config() {
    let d = Desk::with_state(StateLocation::XdgConfig);
    let config = d.paths.preferred_config();
    let folder = config.parent().unwrap().parent().unwrap();
    config_mount_refused(
        d.atm_output(&["start", "reader", "--dir", folder.to_str().unwrap()]),
        folder,
    );
    assert!(d.registry().get(&agent_id("reader")).unwrap().is_none());
}

#[test]
fn web_pairing_refuses_a_boxed_agent_but_not_a_person() {
    let d = Desk::new();
    let code = d.atm(&["web", "pair"]);
    assert_eq!(code.trim().len(), 9);
    assert_eq!(code.bytes().filter(u8::is_ascii_digit).count(), 8);

    d.start("reader", &[]);
    d.probe(
        "reader",
        &d.work,
        r#"
unset ATM_AGENT
for action in pair unpair; do
    if atm web "$action" > .web-out 2> .web-err; then
        echo "atm web $action succeeded inside the box"
        exit 1
    fi
    grep -Fx 'atm: atm web must run outside an agent' .web-err
    test ! -s .web-out
done
test ! -e "$HOME/.local/state/atm-web"
"#,
        "web refused",
    );
}

#[test]
fn seat_folder_patch_is_mounted_read_only_at_next_start() {
    let d = Desk::new();
    // The box hides home unless a path in it is explicitly mounted.
    let docs = d.home.join("docs");
    fs::create_dir(&docs).unwrap();
    let readme = docs.join("readme");
    fs::write(&readme, "fixture\n").unwrap();

    d.atm(&["seat", "new", "reviewer", "--dir", "."]);
    assert_eq!(
        d.atm(&["seat", "update", "reviewer", "--ro", "../home/docs"]),
        "seat reviewer updated\n"
    );
    d.atm(&["start", "--seat", "reviewer"]);
    let probe = format!(
        "test \"$(cat '{p}')\" = fixture; if (printf changed > '{p}') 2>/dev/null; then exit 1; fi",
        p = readme.display()
    );
    d.probe("reviewer", &d.work, &probe, "read-only");

    assert_eq!(
        d.atm(&["seat", "update", "reviewer", "--drop", "../home/docs"]),
        "seat reviewer updated\nreviewer is running; the folder change takes effect at its next start\n"
    );
    d.probe("reviewer", &d.work, &probe, "still mounted");
    d.atm(&["stop", "reviewer"]);
    d.atm(&["start", "--seat", "reviewer"]);
    d.probe(
        "reviewer",
        &d.work,
        &format!("test ! -e '{}'", readme.display()),
        "not mounted",
    );
    d.atm(&["stop", "reviewer"]);
}

#[test]
fn boxed_agent_hides_external_state() {
    boxed_agent_state_visibility(StateLocation::External);
}

#[test]
fn boxed_agent_hides_external_state_named_by_an_alias() {
    boxed_agent_state_visibility(StateLocation::ExternalAlias);
}

#[test]
fn boxed_agent_hides_default_state() {
    boxed_agent_state_visibility(StateLocation::Default);
}

fn boxed_agent_state_visibility(location: StateLocation) {
    let d = Desk::with_state(location);
    let state = fs::canonicalize(&d.paths.root).unwrap();
    fs::write(state.join("config.toml"), "# private config fixture\n").unwrap();
    // Re-exporting an ancestor via a tool tree or state itself via a cargo cache must not
    // make the covered files visible at a second path in the box.
    symlink(state.parent().unwrap(), d.home.join(".rustup")).unwrap();
    fs::create_dir(d.home.join(".cargo")).unwrap();
    symlink(&state, d.home.join(".cargo/git")).unwrap();
    for name in ["reader", "other"] {
        d.atm(&["seat", "new", name, "--dir", "."]);
        let notes = d.paths.seat_notes(&name.parse().unwrap());
        fs::write(notes.join("fixture"), name).unwrap();
    }
    d.atm(&["start", "--seat", "reader"]);
    assert!(d.paths.record(&agent_id("reader")).is_file());

    let image = d.home.join("picture.png");
    fs::write(&image, b"\x89PNG\r\n\x1a\n").unwrap();
    let params = json!({"to": "reader", "body": "Describe [Image #1]", "wait": true,
        "images": [{"number": 1, "path": image}]
    });
    let mut lines = client::open(&d.paths.socket(), "send", params, WAIT).unwrap();
    let sent: Sent = serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    let answer: Answer = serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    assert!(answer.reply.is_some());
    assert!(fs::metadata(d.paths.log()).unwrap().len() > 0);

    d.probe(
        "reader",
        &d.work,
        &format!(
            r#"
atm me > .me
grep -q '^reader  running$' .me
notes="$ATM_CORE_HOME/seats/reader/notes"
grep -Fxq "notes: $notes" .me
test "$(cat "$notes/fixture")" = reader
printf 'from box' > "$notes/written"
test "$(wc -c < '{}/{id}-1.png')" = 8
test ! -e "$RUSTUP_HOME/{state_name}/messages/log.jsonl"
test ! -e "$CARGO_HOME/git/messages/log.jsonl"
private=yes
for path in config.toml agents/reader/record.json messages/log.jsonl seats/other/notes/fixture; do
    if test -e "$ATM_CORE_HOME/$path"; then
        printf '%s is visible\n' "$path"
        private=no
    fi
done
test "$private" = yes
"#,
            atm_sandbox::BOX_IMAGES,
            id = sent.id,
            state_name = state.file_name().unwrap().to_str().unwrap(),
        ),
        "state is private",
    );
    assert_eq!(
        fs::read_to_string(
            d.paths
                .seat_notes(&"reader".parse().unwrap())
                .join("written")
        )
        .unwrap(),
        "from box"
    );
}

#[test]
fn files_are_copied_before_ack_and_readable_only_in_the_receiving_box() {
    let d = Desk::new();
    d.start("reader", &[]);
    d.start("other", &[]);
    let name = "quarterly report.PDF";
    let source = d.home.join(name);
    let bytes = atm_core::limits::MAX_IMAGE_TOTAL + 1;
    let expected = d.work.join("expected.bin");
    fs::write(&expected, b"%PDF-1.7\0\xff\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&expected)
        .unwrap()
        .set_len(bytes)
        .unwrap();
    fs::copy(&expected, &source).unwrap();
    let picture = d.home.join("preview");
    fs::write(&picture, b"GIF89a").unwrap();
    let oversized = d.home.join("oversized");
    fs::write(&oversized, b"GIF89a").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&oversized)
        .unwrap()
        .set_len(atm_core::limits::MAX_IMAGE + 1)
        .unwrap();
    let rejected = d.atm_output(&[
        "send",
        "--attach",
        oversized.to_str().unwrap(),
        "reader",
        "too large",
    ]);
    assert!(!rejected.status.success(), "{rejected:?}");
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("the limit is 10 MB"));
    let unknown = d.home.join("untyped");
    fs::write(&unknown, b"x").unwrap();

    let failed = d.atm_output(&[
        "send",
        "--attach",
        source.to_str().unwrap(),
        "--attach",
        "absent.pdf",
        "reader",
        "not delivered",
    ]);
    assert!(!failed.status.success(), "{failed:?}");
    assert!(String::from_utf8_lossy(&failed.stderr).contains("cannot open attachment 2"));
    assert_eq!(
        fs::read_dir(d.paths.message_images()).unwrap().count(),
        2,
        "only the two inboxes should exist"
    );

    let reply = d.atm(&[
        "send",
        "--wait",
        "--attach",
        source.to_str().unwrap(),
        "--attach",
        picture.to_str().unwrap(),
        "--attach",
        unknown.to_str().unwrap(),
        "reader",
        "Files attached",
    ]);
    let id = reply.split_whitespace().next().unwrap();
    assert_eq!(id, "m1", "the failed send must not append a message");
    fs::remove_file(source).unwrap();
    fs::remove_file(unknown).unwrap();
    fs::remove_file(picture).unwrap();
    let base = format!("{}/files-{id}", atm_sandbox::BOX_IMAGES);
    let boxed = format!("{base}/1/{name}");
    let other = format!("{base}/2/untyped");
    let history = d.atm(&["history", "reader", "--json"]);
    let body = history
        .lines()
        .map(|line| serde_json::from_str::<atm_core::message::Message>(line).unwrap())
        .find(|message| message.id.to_string() == id)
        .unwrap()
        .body;
    assert!(
        body.lines().any(|line| line
            == format!("[file] {name} ({bytes} bytes, application/pdf) saved to {boxed}")),
        "{body}"
    );
    assert!(
        body.lines().any(|line| line
            == format!("[file] untyped (1 bytes, application/octet-stream) saved to {other}")),
        "{body}"
    );
    assert!(reply.contains("[Image #1:"), "{reply}");
    d.probe("reader", &d.work, &format!("cmp -s expected.bin '{boxed}'; test \"$(wc -c < '{other}')\" = 1; ! chmod u+w '{boxed}'"), "read-only");
    let socket = d.paths.socket();
    d.probe(
        "other",
        &d.work,
        &format!(r#"test ! -e '{boxed}'; test ! -e '{other}'
python3 - <<'PY'
import json, socket
with socket.socket(socket.AF_UNIX) as sock:
    sock.connect({socket:?})
    request = {{'id': 'boxed', 'method': 'send.attach', 'params': {{'to': 'reader', 'body': 'no', 'files': ['/absent.pdf']}}}}
    sock.sendall(json.dumps(request).encode() + b'\n')
    error = json.loads(sock.makefile().readline())['error']
    assert error == {{'code': 'refused', 'message': 'only people can send file attachments'}}, error
PY"#),
        "private",
    );
}

#[test]
fn attach_file_stores_oversized_jpegs_and_misnamed_pngs_as_plain_files() {
    let d = Desk::new();
    d.start("reader", &[]);
    let jpeg = d.work.join("original.jpg");
    let mislabeled = d.work.join("notes.png");
    let bytes = atm_core::limits::MAX_IMAGE + 1;
    fs::write(&jpeg, b"\xff\xd8\xff\xe0").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&jpeg)
        .unwrap()
        .set_len(bytes)
        .unwrap();
    fs::write(&mislabeled, b"notes\n").unwrap();
    let jpeg = jpeg.to_str().unwrap();
    let mislabeled = mislabeled.to_str().unwrap();
    let rejected = d.atm_output(&["send", "--attach", jpeg, "reader", "not delivered"]);
    assert!(!rejected.status.success(), "{rejected:?}");
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("the limit is 10 MB"));
    let rejected = d.atm_output(&["send", "--attach", mislabeled, "reader", "not delivered"]);
    assert!(!rejected.status.success(), "{rejected:?}");
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("is not a PNG, JPEG, GIF or WebP"));

    let sent = d.atm(&[
        "send",
        "--attach-file",
        jpeg,
        "--attach-file",
        mislabeled,
        "reader",
        "Original files",
    ]);
    let id = sent.split_whitespace().next().unwrap();
    assert_eq!(id, "m1");
    let history = d.atm(&["history", "reader", "--json"]);
    let message: atm_core::message::Message =
        serde_json::from_str(history.lines().next().unwrap()).unwrap();
    assert_eq!(message.id.to_string(), id);
    assert!(message.images.is_empty());
    let base = format!("{}/files-{id}", atm_sandbox::BOX_IMAGES);
    assert_eq!(message.body, format!("Original files\n[file] original.jpg ({bytes} bytes, image/jpeg) saved to {base}/1/original.jpg\n[file] notes.png (6 bytes, image/png) saved to {base}/2/notes.png"));
    d.probe(
        "reader",
        &d.work,
        &format!(
            "cmp -s original.jpg '{base}/1/original.jpg'; cmp -s notes.png '{base}/2/notes.png'"
        ),
        "originals",
    );
}

#[test]
fn images_are_person_only_and_private_to_the_receiving_run() {
    let mut d = Desk::new();
    d.start("reader", &[]);
    d.start("other", &[]);
    let source = d.home.join("picture.txt");
    let png = b"\x89PNG\r\n\x1a\n";
    fs::write(&source, png).unwrap();
    let body = "Describe [Image #7]";
    let params = json!({"to": "reader", "body": body, "wait": true, "images": [
        {"number": 7, "path": source},
    ]});
    let socket = d.paths.socket();
    // Simulate the absent inbox of a box started before images existed.
    let reader_inbox = d.paths.image_inbox(&agent_id("reader"));
    let old_inbox = reader_inbox.with_extension("hidden-for-test");
    fs::rename(&reader_inbox, &old_inbox).unwrap();
    match client::call(&socket, "send", params.clone(), WAIT) {
        Err(CallError::Daemon(error)) => {
            assert_eq!(error.code, code::INVALID_PARAMS);
            assert_eq!(
                error.message,
                "reader was started before images were supported; restart it to send it pictures"
            );
        }
        other => panic!("expected refusal to send images to a legacy box, got {other:?}"),
    }
    fs::rename(old_inbox, reader_inbox).unwrap();

    // An unrelated legacy box does not block sends to the upgraded receiver.
    let other_inbox = d.paths.image_inbox(&agent_id("other"));
    let old_inbox = other_inbox.with_extension("hidden-for-test");
    fs::rename(&other_inbox, &old_inbox).unwrap();
    let mut lines = client::open(&socket, "send", params.clone(), WAIT).unwrap();
    let sent: Sent = serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    assert_eq!(sent.id.number(), 1, "refused send did not store a message");
    // Chat unlinks its temporary file on the first acknowledgement, not on the agent's answer.
    fs::remove_file(&source).unwrap();
    let name = format!("{}-7.png", sent.id);
    let saved = d.paths.message_images().join(&name);
    assert_eq!(fs::read(&saved).unwrap(), png);
    fs::rename(old_inbox, other_inbox).unwrap();
    let reply: Answer = serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    let reply = reply.reply.unwrap();
    let boxed = format!("{}/{name}", atm_sandbox::BOX_IMAGES);
    assert_eq!(
        reply.body,
        format!("echo: [Image #7: {boxed}] (open it with your file-reading tool to see it)")
    );
    let inbox_copy = d.paths.image_inbox(&agent_id("reader")).join(&name);

    // The reader can open the file, but cannot change it. The second box sees neither the box path
    // nor the originals/inboxes at their host paths.
    d.probe(
        "reader",
        &d.work,
        &format!("test -r '{boxed}'; test \"$(wc -c < '{boxed}')\" = 8; ! chmod u+w '{boxed}'"),
        "read-only",
    );
    let private = format!(
        "test ! -e '{boxed}'; test ! -e '{}'; test ! -e '{}'",
        saved.display(),
        inbox_copy.display()
    );
    d.probe("other", &d.work, &private, "private");

    d.probe("other", &d.work, &format!(r#"
python3 - <<'PY'
import json, socket
for value in ([], [{{'number': 1, 'path': '/dev/null'}}]):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.connect({socket:?})
        request = {{'id': 'boxed', 'method': 'send', 'params': {{'to': 'reader', 'body': '[Image #1]', 'images': value}}}}
        sock.sendall(json.dumps(request).encode() + b'\n')
        error = json.loads(sock.makefile().readline())['error']
        assert error['code'] == {code:?}, error
        assert error['message'] == 'Only people can send images', error
PY
"#, code = code::INVALID_PARAMS), "refused");

    // Bad input leaves no new message, and returns the refusal in the wire form the chat displays.
    match client::call(&socket, "send", params, WAIT) {
        Err(CallError::Daemon(error)) => {
            assert_eq!(error.code, code::INVALID_PARAMS);
            assert!(error.message.starts_with("Image #7 cannot be opened:"));
        }
        other => panic!("expected image refusal, got {other:?}"),
    }
    d.restart();
    let mut history = client::open(&socket, "history", json!({"with": ["reader"]}), WAIT).unwrap();
    let first = history.next(Some(WAIT)).unwrap().unwrap();
    assert_eq!(first["message"]["id"], sent.id.to_string());
    assert_eq!(first["message"]["body"], body);
    assert_eq!(
        first["message"]["images"],
        json!([{"number": 7, "media_type": "image/png", "bytes": 8}])
    );
    let second = history.next(Some(WAIT)).unwrap().unwrap();
    assert!(second["message"].get("images").is_none());

    // A fresh run of the same id doesn't inherit the old run's mount contents.
    d.atm(&["stop", "reader"]);
    d.start("reader", &[]);
    d.probe("reader", &d.work, &private, "fresh inbox");
    assert_eq!(fs::read(&saved).unwrap(), png);
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.daemon = None;
        for record in self.registry().all().into_iter().flatten() {
            if let Ok(Some(launcher)) = Held::open(record.launcher) {
                let _ = launcher.signal(libc::SIGTERM);
                if !launcher.exited(Duration::from_secs(2)).unwrap_or(false) {
                    let _ = launcher.signal(libc::SIGKILL);
                }
            }
            // Also clean up on a failed assertion if the namespace regression left this process alive.
            if let Ok(Some(agent)) = Held::open(record.agent) {
                let _ = agent.signal(libc::SIGKILL);
            }
        }
    }
}

fn success(label: &str, out: Output) -> String {
    assert!(out.status.success(), "{label} failed: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("/usr/bin/git")
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", "user.name=Fixture", "-c", "user.email=fixture@local"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    success(&format!("git {args:?}"), out)
}

fn repo_with_worktree(repo: &Path) -> PathBuf {
    fs::create_dir(repo).unwrap();
    git(repo, &["init", "-q", "--template="]);
    git(repo, &["commit", "-q", "--allow-empty", "-m", "initial"]);
    git(repo, &["worktree", "add", "-q", "-b", "worker", "wt"]);
    repo.join("wt")
}

#[test]
fn boxed_agent_hides_home_and_other_pipes_while_messaging_works() {
    let desk = Desk::new();
    fs::create_dir(desk.home.join(".ssh")).unwrap();
    fs::write(desk.home.join(".ssh/id_ed25519"), "fake private key").unwrap();
    desk.start("a", &[]);
    desk.start(
        "b",
        &[
            "--harness",
            if cfg!(feature = "pi") { "pi" } else { "claude" },
        ],
    );
    assert!(fs::metadata(desk.paths.input(&agent_id("b")))
        .unwrap()
        .file_type()
        .is_fifo());

    // A literal "ping" would get the fake's default echo. Give b a turn that waits
    // for the ping in its real ATM history, then answers its ID with send --reply-to.
    fs::write(
        desk.work.join("reply-to-ping"),
        r#"set -eu
touch b-ready
while :; do
    ping=$(atm history a --last 1 | awk '$2 == "a" && $3 == "ping" { print $1 }')
    if [ -n "$ping" ]; then exec atm send --reply-to "$ping" pong; fi
    sleep 0.02
done
"#,
    )
    .unwrap();
    desk.atm(&["send", "b", "run timeout 12s sh reply-to-ping ; say done"]);
    until("b to be ready for ping", || {
        desk.work.join("b-ready").is_file()
    });

    desk.probe(
        "a",
        &desk.work,
        r#"
python3 - <<'PY'
from pathlib import Path
import os
home = Path(os.environ['HOME'])
assert home == Path.cwd().parent / 'home', home
for p in [home / '.ssh', Path(os.environ['ATM_CORE_HOME']) / 'agents/b/in']:
    try:
        p.stat()
    except FileNotFoundError:
        continue
    raise AssertionError(f'{p} is visible')
PY
test -S "$ATM_CORE_HOME/run/atmd.sock"
answer=$(atm send b --blocker ping)
printf '%s\n' "$answer" | grep -x 'b: pong'
"#,
        "pong",
    );
    assert_eq!(
        desk.atm(&["history", "a", "b"]),
        "m3  a  ping\nm4  b  pong  (reply to m3)\n"
    );
}

#[test]
fn git_hooks_and_config_are_read_only_in_repo_and_worktree() {
    let desk = Desk::new();
    let repo = desk.fixture.path().join("repo");
    let worktree = repo_with_worktree(&repo);
    let config = fs::read(repo.join(".git/config")).unwrap();
    for (cwd, verdict) in [(&repo, "repo commit"), (&worktree, "worktree commit")] {
        desk.start("a", &["--dir", cwd.to_str().unwrap()]);
        desk.probe(
            "a",
            cwd,
            r#"
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
printf 'boxed\n' > added.txt
git add added.txt
git -c user.name=Fixture -c user.email=fixture@local commit -qm boxed
common=$(git rev-parse --path-format=absolute --git-common-dir)
python3 - "$common/config" "$common/hooks/pre-commit" <<'PY'
import errno, sys
for path in sys.argv[1:]:
    try:
        with open(path, 'ab'):
            pass
    except OSError as exc:
        if exc.errno == errno.EROFS:
            continue
        raise
    raise AssertionError(f'{path} accepted a write-open')
PY
"#,
            verdict,
        );
        assert_eq!(git(cwd, &["show", "HEAD:added.txt"]), "boxed\n");
        assert_eq!(fs::read(repo.join(".git/config")).unwrap(), config);
        assert!(!repo.join(".git/hooks/pre-commit").exists());
        desk.atm(&["stop", "a"]);
    }
}

#[test]
fn claude_settings_and_hooks_are_read_only_while_credentials_are_writable() {
    let desk = Desk::new();
    let default = desk.home.join(".claude");
    let alt = desk.home.join(".claude-b");
    fs::create_dir(&alt).unwrap();
    for auth in [&default, &alt] {
        fs::write(auth.join(".credentials.json"), "old").unwrap();
        fs::write(auth.join("settings.json"), "{}").unwrap();
    }
    desk.start("a", &[]);
    desk.probe(
        "a",
        &desk.work,
        r#"
test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude"
test ! -e "$HOME/.claude-b"
python3 - <<'PY'
import errno
from pathlib import Path
claude = Path.home() / '.claude'
(claude / '.credentials.json').write_text('refreshed')
for path in [claude / 'settings.json', claude / 'hooks/evil.sh']:
    try:
        with path.open('ab'):
            pass
    except OSError as exc:
        if exc.errno == errno.EROFS:
            continue
        raise
    raise AssertionError(f'{path} accepted a write-open')
PY
"#,
        "default login confined",
    );
    assert_eq!(
        fs::read_to_string(default.join(".credentials.json")).unwrap(),
        "refreshed"
    );
    assert_eq!(
        fs::read_to_string(default.join("settings.json")).unwrap(),
        "{}"
    );
    assert!(!default.join("hooks/evil.sh").exists());
    desk.atm(&["stop", "a"]);

    desk.start("a", &["--auth-dir", alt.to_str().unwrap()]);
    desk.probe(
        "a",
        &desk.work,
        r#"
test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude-b"
test ! -e "$HOME/.claude"
test "$(cat "$CLAUDE_CONFIG_DIR/.credentials.json")" = old
printf 'alternate' > "$CLAUDE_CONFIG_DIR/.credentials.json"
"#,
        "alternate login only",
    );
    assert_eq!(
        fs::read_to_string(alt.join(".credentials.json")).unwrap(),
        "alternate"
    );
    assert_eq!(
        fs::read_to_string(default.join(".credentials.json")).unwrap(),
        "refreshed"
    );
}

#[test]
fn daemon_restart_preserves_sandbox_messaging_and_stop_cleans_scratch() {
    let mut desk = Desk::new();
    let a = desk.start("a", &[]);
    desk.start(
        "b",
        &[
            "--harness",
            if cfg!(feature = "pi") { "pi" } else { "claude" },
        ],
    );
    let scratch = desk.paths.scratch(&agent_id("a"));
    desk.probe(
        "a",
        &desk.work,
        "touch /var/tmp/before-restart",
        "scratch ready",
    );
    assert!(scratch.join("before-restart").is_file());
    assert_eq!(stat(a.launcher.pid).unwrap().sid, a.launcher.pid);

    desk.restart();
    let still = desk.registry().get(&agent_id("a")).unwrap().unwrap();
    assert_eq!(still.launcher, a.launcher);
    assert_eq!(still.agent, a.agent);
    desk.probe(
        "a",
        &desk.work,
        r#"
test -f /var/tmp/before-restart
answer=$(atm send b --blocker 'say after restart')
printf '%s\n' "$answer" | grep -x 'b: after restart'
"#,
        "daemon reached after restart",
    );
    assert_eq!(desk.atm(&["stop", "a"]), "a stopped\n");
    assert!(!scratch.exists());
    for id in [a.launcher, a.agent] {
        assert!(Held::open(id).unwrap().is_none(), "still running: {id:?}");
    }
    let session = fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            stat(pid).filter(|s| s.sid == a.launcher.pid && !s.zombie)?;
            Some(pid)
        })
        .collect::<Vec<_>>();
    assert!(
        session.is_empty(),
        "launcher session left running: {session:?}"
    );
}

/// Hold the verified sleeper so a failing check also cleans it up without signalling a reused PID.
struct Sleeper(Held);

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.signal(libc::SIGKILL);
    }
}

#[test]
fn sigkill_to_launcher_leaves_no_setsid_orphan() {
    let mut desk = Desk::new();
    let a = desk.start("a", &[]);
    desk.atm(&["send", "a", "run setsid sleep 60"]);
    let mut sleeper = None;
    until("boxed sleep to be in its own session", || {
        sleeper = descendants(a.launcher.pid).into_iter().find_map(|pid| {
            let held = Held::open_pid(pid).unwrap()?;
            let s = stat(pid)?;
            if s.sid != pid || s.zombie || s.start != held.id().start {
                return None;
            }
            (fs::read(format!("/proc/{pid}/cmdline")).ok()? == b"sleep\x0060\x00"
                && descendants(a.launcher.pid).contains(&pid))
            .then(|| Sleeper(held))
        });
        sleeper.is_some()
    });
    let sleeper = sleeper.unwrap();
    // Disable the daemon watcher so it cannot make a broken namespace teardown pass by cleaning up itself.
    desk.daemon = None;
    assert!(!sleeper.0.exited(Duration::ZERO).unwrap());
    let launcher = Held::open(a.launcher).unwrap().unwrap();
    launcher.signal(libc::SIGKILL).unwrap();
    assert!(
        sleeper.0.exited(Duration::from_secs(1)).unwrap(),
        "setsid child survived and could outlive its ATM identity: {:?}",
        sleeper.0.id()
    );
}

#[test]
fn chief_agent_file_manages_workers_within_grants_even_after_atmd_restart() {
    let mut desk = Desk::new();
    let repo = desk.fixture.path().join("repo");
    repo_with_worktree(&repo);
    fs::create_dir(desk.fixture.path().join("outside")).unwrap();
    fs::write(
        desk.work.join("chief.md"),
        "+++\nharness = 'claude'\nmanage = true\n[sandbox]\nrw = ['../repo']\n+++\nIgnored prose.\n",
    )
    .unwrap();
    desk.start("chief", &["-f", "chief.md"]);
    desk.restart();

    desk.probe(
        "chief",
        &desk.work,
        r#"
test -d ../outside
atm start w1 --dir ../repo/wt
if atm start w2 --dir ../outside > refused 2>&1; then
    echo 'out-of-grant worker started'
    exit 1
fi
grep -F 'privilege escalation refused' refused || { cat refused; exit 1; }
"#,
        "managed start checked",
    );
    let worker = desk.registry().get(&agent_id("w1")).unwrap().unwrap();
    assert_eq!(worker.dir, repo.join("wt"));
    assert!(desk.registry().get(&agent_id("w2")).unwrap().is_none());
    desk.probe("chief", &desk.work, "atm stop w1", "managed stop checked");
    assert!(desk.registry().get(&agent_id("w1")).unwrap().is_none());
    assert!(Held::open(worker.launcher).unwrap().is_none());
}

#[cfg(feature = "pi")]
#[test]
fn offline_agent_cannot_reach_loopback_tcp_but_can_message() {
    let desk = Desk::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    fs::write(
        desk.work.join("offline.toml"),
        "harness = 'pi'\n[sandbox]\noffline = true\n",
    )
    .unwrap();
    desk.start("online", &["--harness", "pi"]);
    desk.start("offline", &["-f", "offline.toml"]);

    let connect = |offline| {
        format!(
            r#"
python3 - <<'PY'
import errno, socket
try:
    with socket.create_connection(('127.0.0.1', {port}), timeout=2):
        if {offline}:
            raise AssertionError('offline box reached host TCP listener')
except OSError as exc:
    if not {offline} or exc.errno not in (errno.ECONNREFUSED, errno.ENETUNREACH):
        raise
PY
"#,
            offline = if offline { "True" } else { "False" }
        )
    };
    desk.probe(
        "online",
        &desk.work,
        &connect(false),
        "host listener reached",
    );
    listener.set_nonblocking(true).unwrap();
    listener
        .accept()
        .expect("online control should reach the host listener");
    desk.probe(
        "offline",
        &desk.work,
        &connect(true),
        "offline but answering",
    );
}

/// Real `atmd` + real `atm-launcher` + real `/usr/bin/bwrap`:
/// 1. When a host process atomically replaces a running seat's locked `~/.claude/settings.json`,
///    the box is killed immediately and `atmd` sends the owner a notice naming the seat and the
///    exact replaced file, instructing the owner to check it.
/// 2. When host `git config --local` atomically replaces `.git/config`, the same kill + owner
///    notice happens for `.git/config`.
/// 3. If a lock detaches while `atmd` is down, reloading `atmd` still delivers the owner notice
///    and does not auto-restart the killed seat.
#[test]
fn real_bwrap_lock_detach_kills_seat_and_notifies_owner_with_seat_and_file() {
    let mut desk = Desk::new();
    let repo = desk.fixture.path().join("repo");
    repo_with_worktree(&repo);
    let main_repo = repo;
    let settings = desk.home.join(".claude/settings.json");
    fs::write(&settings, r#"{"v":1}"#).unwrap();

    let owner = Address::Person(own_login().expect("owner login name"));
    let seat_dir = main_repo.to_str().unwrap();
    desk.atm(&["seat", "new", "reviewer", "--dir", seat_dir]);

    let next_notice = |history: &mut client::Lines| -> atm_core::message::Message {
        loop {
            let line: HistoryLine = serde_json::from_value(
                history
                    .next(Some(WAIT))
                    .unwrap()
                    .expect("history stream closed before owner notice"),
            )
            .unwrap();
            if let HistoryLine::Message(msg) = line {
                if msg.notice && msg.to == owner && msg.from == Address::Agent("reviewer".into()) {
                    return msg;
                }
            }
        }
    };

    // 1. Live host atomic rename over ~/.claude/settings.json.
    desk.atm(&["start", "--seat", "reviewer"]);
    let rec1 = desk.registry().get(&agent_id("reviewer")).unwrap().unwrap();
    let held1 = Held::open(rec1.launcher).unwrap().unwrap();
    let mut history = client::open(
        &desk.paths.socket(),
        "history",
        json!({"follow": true}),
        WAIT,
    )
    .unwrap();

    let tmp_settings = settings.with_file_name(".settings.json.replace.tmp");
    fs::write(&tmp_settings, r#"{"v":2}"#).unwrap();
    fs::rename(&tmp_settings, &settings).unwrap();

    assert!(
        held1.exited(WAIT).unwrap(),
        "launcher did not exit on detach"
    );
    let notice1 = next_notice(&mut history);
    assert!(
        notice1.body.contains("seat reviewer")
            && notice1.body.contains(&settings.display().to_string())
            && notice1.body.contains("Check "),
        "unexpected login-lock kill notice: {}",
        notice1.body
    );
    wait_claim_released(&desk, "reviewer");
    assert!(!desk.paths.lock_kill(&agent_id("reviewer")).exists());
    assert!(desk
        .registry()
        .get(&agent_id("reviewer"))
        .unwrap()
        .is_none());

    // 2. Live host `git config --local` atomically replacing `.git/config`.
    desk.atm(&["start", "--seat", "reviewer"]);
    let rec2 = desk.registry().get(&agent_id("reviewer")).unwrap().unwrap();
    let held2 = Held::open(rec2.launcher).unwrap().unwrap();
    let git_config = main_repo.join(".git/config");

    let git_out = Command::new("git")
        .args(["config", "--local", "user.name", "Host"])
        .current_dir(&main_repo)
        .output()
        .unwrap();
    assert!(git_out.status.success(), "{git_out:?}");

    assert!(
        held2.exited(WAIT).unwrap(),
        "launcher did not exit on git config detach"
    );
    let notice2 = next_notice(&mut history);
    assert!(
        notice2.body.contains("seat reviewer")
            && notice2.body.contains(&git_config.display().to_string())
            && notice2.body.contains("Check "),
        "unexpected git-lock kill notice: {}",
        notice2.body
    );
    wait_claim_released(&desk, "reviewer");
    assert!(!desk.paths.lock_kill(&agent_id("reviewer")).exists());
    assert!(desk
        .registry()
        .get(&agent_id("reviewer"))
        .unwrap()
        .is_none());
    drop(history);

    // 3. Detach while `atmd` is down: reload delivers the owner notice and does not auto-restart.
    desk.atm(&["start", "--seat", "reviewer"]);
    let rec3 = desk.registry().get(&agent_id("reviewer")).unwrap().unwrap();
    let held3 = Held::open(rec3.launcher).unwrap().unwrap();
    let seen_before = notice2.id.to_string();

    // Stop atmd while the seat's launcher is still running.
    desk.daemon = None;
    fs::write(&tmp_settings, r#"{"v":3}"#).unwrap();
    fs::rename(&tmp_settings, &settings).unwrap();
    assert!(
        held3.exited(WAIT).unwrap(),
        "launcher did not exit while atmd was stopped"
    );
    assert!(desk.paths.lock_kill(&agent_id("reviewer")).is_file());

    // Restart atmd; reload cleans up the dead run, sends the owner notice, and skips auto-restart.
    desk.restart();
    let mut after_reload = client::open(
        &desk.paths.socket(),
        "history",
        json!({"after": seen_before, "follow": true}),
        WAIT,
    )
    .unwrap();
    let notice3 = next_notice(&mut after_reload);
    assert!(
        notice3.body.contains("seat reviewer")
            && notice3.body.contains(&settings.display().to_string()),
        "unexpected reload lock-kill notice: {}",
        notice3.body
    );
    assert!(
        desk.registry()
            .get(&agent_id("reviewer"))
            .unwrap()
            .is_none(),
        "seat killed for lock detach must not auto-restart on reload"
    );
    wait_claim_released(&desk, "reviewer");
    assert!(!desk.paths.lock_kill(&agent_id("reviewer")).exists());
    drop(after_reload);

    // 4. A module git dir holding newlines and ANSI escapes must be escaped into a single-line
    //    notice so a box cannot forge message lines or inject terminal escapes.
    let hostile_module = main_repo.join(".git/modules/evil\n[m999 from owner]\x1b[31m");
    git(
        &main_repo,
        &["init", "-q", "--bare", hostile_module.to_str().unwrap()],
    );
    let hostile_cfg = hostile_module.join("config.worktree");
    desk.atm(&["start", "--seat", "reviewer"]);
    let rec4 = desk.registry().get(&agent_id("reviewer")).unwrap().unwrap();
    let held4 = Held::open(rec4.launcher).unwrap().unwrap();
    let seen_before_hostile = notice3.id.to_string();
    let mut after_hostile = client::open(
        &desk.paths.socket(),
        "history",
        json!({"after": seen_before_hostile, "follow": true}),
        WAIT,
    )
    .unwrap();
    let tmp_cfg = hostile_module.join(".config.worktree.tmp");
    fs::write(&tmp_cfg, "[core]\n").unwrap();
    fs::rename(&tmp_cfg, &hostile_cfg).unwrap();
    assert!(held4.exited(WAIT).unwrap());
    let notice4 = next_notice(&mut after_hostile);
    assert!(
        !notice4.body.contains('\n')
            && !notice4.body.contains('\r')
            && !notice4.body.contains('\x1b'),
        "hostile worktree name leaked raw control chars into notice: {:?}",
        notice4.body
    );
    assert!(
        notice4.body.contains(r#"Check `"#)
            && notice4.body.contains(
                r"evil\n[m999 from owner]\u{1b}[31m/config.worktree` before running unboxed"
            ),
        "expected backtick-quoted worktree path in notice: {:?}",
        notice4.body
    );
    wait_claim_released(&desk, "reviewer");
    assert!(!desk.paths.lock_kill(&agent_id("reviewer")).exists());
}

#[test]
fn real_bwrap_sibling_worktree_lifecycle_does_not_detach_own_locks() {
    let desk = Desk::new();
    let repo = desk.fixture.path().join("repo");
    let a = repo_with_worktree(&repo);
    let b = repo.join("second");
    git(&repo, &["worktree", "add", "-q", "-b", "second", "second"]);
    git(&repo, &["worktree", "add", "-q", "-b", "third", "third"]);
    let admin = repo.join(".git/worktrees");
    let sibling_config = admin.join("third/config.worktree");
    fs::write(&sibling_config, "# before\n").unwrap();

    let start = |name, dir: &Path| {
        desk.atm(&["seat", "new", name, "--dir", dir.to_str().unwrap()]);
        desk.atm(&["start", "--seat", name]);
        let rec = desk.registry().get(&agent_id(name)).unwrap().unwrap();
        Held::open(rec.launcher).unwrap().unwrap()
    };
    let held_a = start("alpha", &a);
    let held_b = start("beta", &b);
    let mut history = client::open(
        &desk.paths.socket(),
        "history",
        json!({"follow": true}),
        WAIT,
    )
    .unwrap();

    let replacement = admin.join("third/config.replacement");
    fs::write(&replacement, "# after\n").unwrap();
    fs::rename(&replacement, &sibling_config).unwrap();
    for (name, dir) in [("alpha", &a), ("beta", &b)] {
        desk.probe(
            name,
            dir,
            &format!(
                "grep -Fx '# after' '{0}'; \
                 if (echo changed > '{0}') 2>/dev/null; then exit 1; fi",
                sibling_config.display(),
            ),
            "replacement is visible and read-only",
        );
    }

    git(&repo, &["worktree", "remove", "third"]);
    assert!(!admin.join("third").exists());
    assert!(!held_a.exited(Duration::ZERO).unwrap());
    assert!(!held_b.exited(Duration::ZERO).unwrap());
    for (name, dir) in [("alpha", &a), ("beta", &b)] {
        desk.probe(name, dir, "git status --porcelain", "still running");
    }

    git(&repo, &["worktree", "add", "-q", "-b", "newcomer", "third"]);
    for (name, dir, sibling) in [("alpha", &a, "second"), ("beta", &b, "wt")] {
        desk.probe(
            name,
            dir,
            &format!(
                "git worktree list | grep -F newcomer; \
                 for entry in {sibling} third; do \
                   test -f '{admin}'/\"$entry\"/commondir; \
                   if (echo changed > '{admin}'/\"$entry\"/commondir) 2>/dev/null; then exit 1; fi; \
                 done",
                admin = admin.display(),
            ),
            "sibling metadata is read-only",
        );
    }

    let config = admin.join("wt/config.worktree");
    let replacement = admin.join("wt/config.replacement");
    fs::write(&replacement, "[core]\n").unwrap();
    fs::rename(&replacement, &config).unwrap();
    assert!(held_a.exited(WAIT).unwrap(), "own lock detach was missed");
    assert!(!held_b.exited(Duration::ZERO).unwrap());
    desk.probe("beta", &b, "git status --porcelain", "still running");

    loop {
        let line: HistoryLine =
            serde_json::from_value(history.next(Some(WAIT)).unwrap().expect("history closed"))
                .unwrap();
        if let HistoryLine::Message(msg) = line {
            if msg.notice && msg.from == Address::Agent("alpha".into()) {
                assert!(msg.body.contains(config.to_str().unwrap()), "{}", msg.body);
                break;
            }
        }
    }
}

#[test]
fn real_bwrap_linked_checkout_stops_when_its_worktrees_container_is_replaced() {
    let desk = Desk::new();
    let repo = desk.fixture.path().join("repo");
    let linked = repo_with_worktree(&repo);
    desk.atm(&["seat", "new", "linked", "--dir", linked.to_str().unwrap()]);
    desk.atm(&["start", "--seat", "linked"]);
    let rec = desk.registry().get(&agent_id("linked")).unwrap().unwrap();
    let held = Held::open(rec.launcher).unwrap().unwrap();
    let mut history = client::open(
        &desk.paths.socket(),
        "history",
        json!({"follow": true}),
        WAIT,
    )
    .unwrap();

    // Move the whole container without unlinking or replacing any of its protected files.
    // The new path must not leave a running box with writable access to sibling metadata.
    let worktrees = repo.join(".git/worktrees");
    fs::rename(&worktrees, worktrees.with_file_name("worktrees-old")).unwrap();
    fs::create_dir(&worktrees).unwrap();
    assert!(held.exited(WAIT).unwrap(), "container detach was missed");

    loop {
        let line: HistoryLine =
            serde_json::from_value(history.next(Some(WAIT)).unwrap().expect("history closed"))
                .unwrap();
        if let HistoryLine::Message(msg) = line {
            if msg.notice && msg.from == Address::Agent("linked".into()) {
                assert!(
                    msg.body
                        .contains(&format!("Check `{}`", worktrees.display())),
                    "expected the container to be reported: {}",
                    msg.body
                );
                break;
            }
        }
    }
}

#[test]
fn real_bwrap_main_checkout_can_add_and_remove_a_worktree() {
    let desk = Desk::new();
    let repo = desk.fixture.path().join("repo");
    let linked = repo_with_worktree(&repo);
    let module = repo.join(".git/modules/demo");
    git(&repo, &["init", "-q", "--bare", module.to_str().unwrap()]);
    fs::create_dir(module.join("worktrees")).unwrap();
    for (name, dir) in [("main", &repo), ("linked", &linked)] {
        desk.atm(&["seat", "new", name, "--dir", dir.to_str().unwrap()]);
        desk.atm(&["start", "--seat", name]);
    }
    desk.probe(
        "main",
        &repo,
        "if (echo changed > .git/worktrees/wt/commondir) 2>/dev/null; then exit 1; fi; \
         git worktree add -q --detach extra; test -f extra/.git; \
         git worktree remove extra; test ! -e extra; test ! -e .git/worktrees/extra",
        "new worktree removed",
    );
    desk.probe("linked", &linked, "git status --porcelain", "still running");

    // Git can also remove an empty container in an otherwise protected submodule Git dir.
    git(
        &repo,
        &["--git-dir", module.to_str().unwrap(), "worktree", "prune"],
    );
    assert!(!module.join("worktrees").exists());
    for (name, dir) in [("main", &repo), ("linked", &linked)] {
        desk.probe(
            name,
            dir,
            "git status --porcelain",
            "still running after empty prune",
        );
    }

    // Removing the last linked checkout from the host can remove the shared directory too.
    // The linked seat loses its own checkout, but the main seat does not need that directory.
    let rec = desk.registry().get(&agent_id("linked")).unwrap().unwrap();
    let held = Held::open(rec.launcher).unwrap().unwrap();
    git(&repo, &["worktree", "remove", "--force", "wt"]);
    assert!(!repo.join(".git/worktrees").exists());
    assert!(
        held.exited(WAIT).unwrap(),
        "linked checkout removal was missed"
    );
    desk.probe("main", &repo, "git status --porcelain", "still running");
}

/// Even when `atm-launcher` cannot write `lock-kill.json` (for example disk full, quota, or a
/// blocked path), the pre-created two-marker protocol still signals a lock-detach kill (unlinking
/// `lock-watch.running` needs no free space, leaving `lock-watch.killed` behind) — both while
/// `atmd` is running and across an `atmd` restart — while preventing a box from creating, removing,
/// or renaming either marker.
#[test]
fn real_bwrap_lock_kill_notifies_owner_via_marker_when_report_cannot_be_written() {
    let mut desk = Desk::new();
    let settings = desk.home.join(".claude/settings.json");
    fs::write(&settings, r#"{"v":1}"#).unwrap();

    let owner = Address::Person(own_login().expect("owner login name"));
    let seat_dir = desk.work.to_str().unwrap();
    desk.atm(&["seat", "new", "reviewer", "--dir", seat_dir]);
    desk.atm(&["start", "--seat", "reviewer"]);
    let id = agent_id("reviewer");
    let rec = desk.registry().get(&id).unwrap().unwrap();
    let held = Held::open(rec.launcher).unwrap().unwrap();

    let running_marker = desk.paths.lock_watch_running(&id);
    let killed_marker = desk.paths.lock_watch_killed(&id);
    assert!(running_marker.is_file() && killed_marker.is_file());

    // The boxed process must not be able to create, read, remove, or rename either marker or the
    // report in `<state>/agents/<id>/` (the state root is masked and remounted read-only).
    let probe_script = format!(
        r#"for p in "{r}" "{k}" "{j}"; do
  [ ! -e "$p" ]
  ! rm "$p" 2>/dev/null
  ! touch "$p" 2>/dev/null
  ! mv "$p" "$p.x" 2>/dev/null
done
! mkdir "{dir}/probe" 2>/dev/null"#,
        r = running_marker.display(),
        k = killed_marker.display(),
        j = desk.paths.lock_kill(&id).display(),
        dir = desk.paths.agent(&id).display(),
    );
    desk.probe("reviewer", &desk.work, &probe_script, "sealed");
    assert!(running_marker.is_file() && killed_marker.is_file());

    // Case 1 (atmd running): block `lock-kill.json` with a non-empty directory so atomic rename in
    // `atm-launcher` fails with EISDIR. `lock-watch.killed` without `lock-watch.running` still
    // notifies the owner and cleans up both markers.
    let report_blocker = desk.paths.lock_kill(&id);
    fs::create_dir_all(report_blocker.join("occupied")).unwrap();

    let mut history = client::open(
        &desk.paths.socket(),
        "history",
        json!({"follow": true}),
        WAIT,
    )
    .unwrap();

    let tmp_settings = settings.with_file_name(".settings.json.replace.tmp");
    fs::write(&tmp_settings, r#"{"v":2}"#).unwrap();
    fs::rename(&tmp_settings, &settings).unwrap();

    assert!(held.exited(WAIT).unwrap());

    let next_notice = |stream: &mut client::Lines| loop {
        let line: HistoryLine = serde_json::from_value(
            stream
                .next(Some(WAIT))
                .unwrap()
                .expect("history stream closed before owner notice"),
        )
        .unwrap();
        if let HistoryLine::Message(msg) = line {
            if msg.notice && msg.to == owner && msg.from == Address::Agent("reviewer".into()) {
                return msg;
            }
        }
    };

    let notice = next_notice(&mut history);
    assert!(
        notice.body.contains("seat reviewer")
            && notice.body.contains("lock-kill marker")
            && notice.body.contains("Check "),
        "unexpected fallback lock-kill notice: {}",
        notice.body
    );
    assert!(desk.registry().get(&id).unwrap().is_none());
    wait_claim_released(&desk, "reviewer");
    assert!(!running_marker.exists() && !killed_marker.exists());
    drop(history);

    // Case 2 (atmd stopped -> reload): remove the blocker, start again, re-block `lock-kill.json`,
    // stop `atmd`, then detach `settings.json`. Only `lock-watch.killed` remains on disk; on
    // reload `atmd` notifies the owner, does NOT auto-restart, and removes `lock-watch.killed`.
    fs::remove_dir_all(&report_blocker).unwrap();
    desk.atm(&["start", "--seat", "reviewer"]);
    let rec2 = desk.registry().get(&id).unwrap().unwrap();
    let held2 = Held::open(rec2.launcher).unwrap().unwrap();
    fs::create_dir_all(report_blocker.join("occupied")).unwrap();
    let seen_before = notice.id.to_string();

    desk.daemon = None;
    fs::write(&tmp_settings, r#"{"v":3}"#).unwrap();
    fs::rename(&tmp_settings, &settings).unwrap();
    assert!(held2.exited(WAIT).unwrap());
    assert!(
        !running_marker.exists() && killed_marker.is_file(),
        "report-blocked lock kill must unlink only running marker, keeping killed marker"
    );

    desk.restart();
    let mut after_reload = client::open(
        &desk.paths.socket(),
        "history",
        json!({"after": seen_before, "follow": true}),
        WAIT,
    )
    .unwrap();
    let notice2 = next_notice(&mut after_reload);
    assert!(
        notice2.body.contains("seat reviewer") && notice2.body.contains("lock-kill marker"),
        "unexpected reload fallback lock-kill notice: {}",
        notice2.body
    );
    assert!(
        desk.registry().get(&id).unwrap().is_none(),
        "seat killed without report file must not auto-restart on reload"
    );
    wait_claim_released(&desk, "reviewer");
    assert!(!running_marker.exists() && !killed_marker.exists());
}

/// Normal `atm stop` unlinks both markers, while a `SIGKILL`ed launcher (simulating crash or power
/// loss) leaves both `lock-watch.running` and `lock-watch.killed` behind so `atmd` reload keeps
/// normal boot recovery and restarts the seat without a false lock-kill notice.
#[test]
fn real_bwrap_sigkilled_launcher_leaves_both_markers_and_restarts_on_reload() {
    let mut desk = Desk::new();
    let settings = desk.home.join(".claude/settings.json");
    fs::write(&settings, r#"{"v":1}"#).unwrap();

    let owner = Address::Person(own_login().expect("owner login name"));
    let seat_dir = desk.work.to_str().unwrap();
    desk.atm(&["seat", "new", "reviewer", "--dir", seat_dir]);
    desk.atm(&["start", "--seat", "reviewer"]);
    let id = agent_id("reviewer");
    let running_marker = desk.paths.lock_watch_running(&id);
    let killed_marker = desk.paths.lock_watch_killed(&id);
    assert!(running_marker.is_file() && killed_marker.is_file());

    // Normal stop unlinks both markers cleanly.
    desk.atm(&["stop", "reviewer"]);
    assert!(!running_marker.exists() && !killed_marker.exists());

    // Start again, stop `atmd`, then `SIGKILL` the launcher so both markers remain on disk.
    desk.atm(&["start", "--seat", "reviewer"]);
    let old = desk.registry().get(&id).unwrap().unwrap();
    let held = Held::open(old.launcher).unwrap().unwrap();
    assert!(running_marker.is_file() && killed_marker.is_file());

    desk.daemon = None;
    held.signal(libc::SIGKILL).unwrap();
    assert!(held.exited(WAIT).unwrap());
    assert!(
        running_marker.is_file() && killed_marker.is_file(),
        "SIGKILLed launcher must leave both lock-watch markers intact"
    );

    // Restart `atmd`: reload sees both markers -> crash, not lock kill -> restarts `reviewer`.
    desk.restart();
    let mut history = client::open(
        &desk.paths.socket(),
        "history",
        json!({"follow": true}),
        WAIT,
    )
    .unwrap();
    let restarted_notice = loop {
        let line: HistoryLine = serde_json::from_value(
            history
                .next(Some(WAIT))
                .unwrap()
                .expect("history stream closed before reload restart notice"),
        )
        .unwrap();
        if let HistoryLine::Message(msg) = line {
            assert!(
                !(msg.notice && msg.to == owner && msg.from == Address::Agent("reviewer".into())),
                "SIGKILLed launcher must not emit a false lock-kill notice: {}",
                msg.body
            );
            if msg.notice
                && msg.to == Address::Agent("reviewer".into())
                && msg.body.contains("Fresh start after atmd restarted:")
            {
                break msg;
            }
        }
    };
    assert!(restarted_notice
        .body
        .contains("Fresh start after atmd restarted:"));
    let new = desk
        .registry()
        .get(&id)
        .unwrap()
        .expect("SIGKILLed seat should have restarted on reload");
    assert_ne!(new.launcher, old.launcher);
    assert!(running_marker.is_file() && killed_marker.is_file());
}

/// If `cleanup` or `registry().remove` fails after a lock-detach kill (in either `clean_exit` or
/// `stop_claimed`), `lock-kill.json` and `lock-watch.killed` stay on disk so a subsequent `reload`
/// still notifies the owner and refuses to auto-restart the seat instead of silently restarting it.
#[test]
fn real_bwrap_lock_kill_preserves_files_when_registry_remove_fails_and_notifies_on_reload() {
    use std::os::unix::fs::PermissionsExt;

    struct RestoreDirMode(PathBuf);
    impl Drop for RestoreDirMode {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }

    let mut desk = Desk::new();
    let settings = desk.home.join(".claude/settings.json");
    fs::write(&settings, r#"{"v":1}"#).unwrap();

    let owner = Address::Person(own_login().expect("owner login name"));
    let seat_dir = desk.work.to_str().unwrap();
    desk.atm(&["seat", "new", "reviewer", "--dir", seat_dir]);
    desk.atm(&["start", "--seat", "reviewer"]);
    let id = agent_id("reviewer");
    let rec = desk.registry().get(&id).unwrap().unwrap();
    let held = Held::open(rec.launcher).unwrap().unwrap();

    // Stop `atmd`, then trigger a real lock-detach kill so `lock-kill.json` and `lock-watch.killed`
    // sit beside `record.json` while `lock-watch.running` is gone.
    desk.daemon = None;
    let tmp_settings = settings.with_file_name(".settings.json.replace.tmp");
    fs::write(&tmp_settings, r#"{"v":2}"#).unwrap();
    fs::rename(&tmp_settings, &settings).unwrap();
    assert!(held.exited(WAIT).unwrap());

    let agent_dir = desk.paths.agent(&id);
    let report_path = desk.paths.lock_kill(&id);
    let killed_path = desk.paths.lock_watch_killed(&id);
    assert!(report_path.is_file() && killed_path.is_file());

    // Make `agents/reviewer` read-only (`0500`) so `registry().remove` fails with `EACCES` in both
    // `clean_exit` (during reload) and `stop_claimed` (via `atm stop`).
    fs::set_permissions(&agent_dir, fs::Permissions::from_mode(0o500)).unwrap();
    let restore_mode = RestoreDirMode(agent_dir.clone());
    // When running as root / CAP_DAC_OVERRIDE (e.g. in a root gate container), mode 0500 does not
    // block file creation or unlink; restore permissions and skip cleanly.
    let probe_path = agent_dir.join(".perm-probe");
    if fs::File::create(&probe_path).is_ok() {
        let _ = fs::remove_file(&probe_path);
        drop(restore_mode);
        eprintln!(
            "skipping real_bwrap_lock_kill_preserves_files_when_registry_remove_fails_and_notifies_on_reload: \
             mode 0500 did not block writes (likely running as root/CAP_DAC_OVERRIDE)"
        );
        return;
    }

    desk.restart();
    // Retry `atm stop` if reload's `clean_exit` still briefly holds the name claim.
    let deadline = Instant::now() + WAIT;
    loop {
        let out = desk.atm_output(&["stop", "reviewer"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "stop unexpectedly succeeded: {out:?}"
        );
        if stderr.contains("could not stop reviewer") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "expected registry remove failure from stop, got: {stderr}"
        );
        std::thread::yield_now();
    }

    // Report, marker, and record must all still be on disk after the failed cleanup/remove.
    assert!(desk.paths.record(&id).is_file());
    assert!(report_path.is_file());
    assert!(killed_path.is_file());

    // Restore directory permissions and restart `atmd`: reload must STILL detect the lock kill,
    // send the owner notice, skip auto-restart, and only then delete the report and marker.
    drop(restore_mode);
    desk.restart();
    let mut history = client::open(
        &desk.paths.socket(),
        "history",
        json!({"follow": true}),
        WAIT,
    )
    .unwrap();
    let notice = loop {
        let line: HistoryLine = serde_json::from_value(
            history
                .next(Some(WAIT))
                .unwrap()
                .expect("history stream closed before owner notice"),
        )
        .unwrap();
        if let HistoryLine::Message(msg) = line {
            if msg.notice && msg.to == owner && msg.from == Address::Agent("reviewer".into()) {
                break msg;
            }
        }
    };
    assert!(
        notice.body.contains("seat reviewer")
            && notice
                .body
                .contains(&format!("Check `{}`", settings.display())),
        "unexpected lock-kill notice after recovery: {}",
        notice.body
    );
    assert!(
        desk.registry().get(&id).unwrap().is_none(),
        "seat must not auto-restart on reload after recovering from cleanup failure"
    );
    wait_claim_released(&desk, "reviewer");
    assert!(!report_path.exists() && !killed_path.exists());
    drop(history);

    // Also verify the `agents/` 0500 + writable `agents/reviewer` case: `Registry::remove` unlinks
    // `in` and `record.json`, treats `rmdir(agents/reviewer)` as best effort (not returning EACCES
    // after unlinking `record.json`), delivers the owner notice, and clears the lock-kill files.
    let seen_before = notice.id.to_string();
    desk.atm(&["start", "--seat", "reviewer"]);
    let rec2 = desk.registry().get(&id).unwrap().unwrap();
    let held2 = Held::open(rec2.launcher).unwrap().unwrap();
    desk.daemon = None;
    fs::write(&tmp_settings, r#"{"v":3}"#).unwrap();
    fs::rename(&tmp_settings, &settings).unwrap();
    assert!(held2.exited(WAIT).unwrap());
    assert!(report_path.is_file() && killed_path.is_file());

    let agents_dir = desk.paths.agents();
    fs::set_permissions(&agents_dir, fs::Permissions::from_mode(0o500)).unwrap();
    let restore_agents = RestoreDirMode(agents_dir);
    desk.restart();
    let mut after_parent_ro = client::open(
        &desk.paths.socket(),
        "history",
        json!({"after": seen_before, "follow": true}),
        WAIT,
    )
    .unwrap();
    let notice2 = loop {
        let line: HistoryLine = serde_json::from_value(
            after_parent_ro
                .next(Some(WAIT))
                .unwrap()
                .expect("history stream closed before owner notice with 0500 agents/"),
        )
        .unwrap();
        if let HistoryLine::Message(msg) = line {
            if msg.notice && msg.to == owner && msg.from == Address::Agent("reviewer".into()) {
                break msg;
            }
        }
    };
    assert!(
        notice2.body.contains("seat reviewer")
            && notice2
                .body
                .contains(&format!("Check `{}`", settings.display())),
        "unexpected lock-kill notice with 0500 agents/: {}",
        notice2.body
    );
    wait_claim_released(&desk, "reviewer");
    assert!(desk.registry().get(&id).unwrap().is_none());
    assert!(!report_path.exists() && !killed_path.exists());
    drop(restore_agents);
}

/// Waits until `clean_exit` has finished clearing files and released its per-name claim.
fn wait_claim_released(desk: &Desk, id: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        match client::call(&desk.paths.socket(), "stop", json!({"id": id}), WAIT) {
            Err(CallError::Daemon(err)) if err.code == atm_protocol::code::NOT_FOUND => return,
            Err(CallError::Daemon(err)) if err.code == atm_protocol::code::CONFLICT => {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {id} claim release"
                );
                std::thread::yield_now();
            }
            other => panic!("expected {id} to be stopped: {other:?}"),
        }
    }
}

fn make_sandbox_fifo(path: &Path) {
    let c_path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: `c_path` is a valid NUL-terminated path.
    assert_eq!(
        unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) },
        0,
        "mkfifo {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

/// A seat with a pending `atm restart` that is killed for a lock detach must deliver the owner
/// notice, fail the pending restart, and stay stopped rather than auto-restarting.
#[test]
fn real_bwrap_pending_restart_does_not_restart_a_lock_killed_seat() {
    use std::io::{BufRead, BufReader};

    let desk = Desk::new();
    let settings = desk.home.join(".claude/settings.json");
    fs::write(&settings, r#"{"v":1}"#).unwrap();

    let owner = Address::Person(own_login().expect("owner login name"));
    let seat_dir = desk.work.to_str().unwrap();
    desk.atm(&["seat", "new", "reviewer", "--dir", seat_dir]);
    desk.atm(&["start", "--seat", "reviewer"]);
    let rec = desk.registry().get(&agent_id("reviewer")).unwrap().unwrap();
    let held = Held::open(rec.launcher).unwrap().unwrap();

    // Hold the seat deterministically mid-turn via two FIFOs (zero sleeps).
    let in_turn_fifo = desk.work.join("in_turn.fifo");
    let gate_fifo = desk.work.join("gate.fifo");
    make_sandbox_fifo(&in_turn_fifo);
    make_sandbox_fifo(&gate_fifo);
    let in_turn_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&in_turn_fifo)
        .unwrap();
    let _gate_hold = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&gate_fifo)
        .unwrap();
    let mut in_turn = BufReader::new(in_turn_file);

    desk.atm(&[
        "send",
        "reviewer",
        "run sh -c 'echo IN_TURN > in_turn.fifo; read _ < gate.fifo'",
    ]);
    let mut marker = String::new();
    in_turn.read_line(&mut marker).unwrap();
    assert_eq!(marker.trim(), "IN_TURN");

    // Queue a pending restart while the seat is mid-turn.
    desk.atm(&["restart", "reviewer"]);
    let mut history = client::open(
        &desk.paths.socket(),
        "history",
        json!({"follow": true}),
        WAIT,
    )
    .unwrap();

    // Detach settings.json on the host while the restart is pending.
    let tmp_settings = settings.with_file_name(".settings.json.replace.tmp");
    fs::write(&tmp_settings, r#"{"v":2}"#).unwrap();
    fs::rename(&tmp_settings, &settings).unwrap();

    assert!(held.exited(WAIT).unwrap());

    let mut saw_lock_notice = false;
    let mut saw_restart_refused = false;
    while !(saw_lock_notice && saw_restart_refused) {
        let line: HistoryLine = serde_json::from_value(
            history
                .next(Some(WAIT))
                .unwrap()
                .expect("history stream closed before both notices arrived"),
        )
        .unwrap();
        if let HistoryLine::Message(msg) = line {
            if msg.notice && msg.to == owner {
                if msg.from == Address::Agent("reviewer".into())
                    && msg.body.contains("seat reviewer")
                    && msg.body.contains(&settings.display().to_string())
                {
                    saw_lock_notice = true;
                } else if msg.from == Address::Agent("atmd".into())
                    && msg.body.contains("Could not restart reviewer")
                {
                    saw_restart_refused = true;
                }
            }
        }
    }
    assert!(
        desk.registry()
            .get(&agent_id("reviewer"))
            .unwrap()
            .is_none(),
        "lock-killed seat must stay stopped when a restart was pending"
    );
}

#[test]
fn real_bwrap_lock_kill_notifies_the_owner_and_any_configured_lead_once() {
    let desk = Desk::new();
    let settings = desk.home.join(".claude/settings.json");
    fs::write(&settings, "{}").unwrap();
    let replacement = settings.with_file_name(".settings.json.replace.tmp");

    // Leave the lead running when the workers' shared default login loses its lock.
    let lead_login = desk.home.join("lead-login");
    fs::create_dir(&lead_login).unwrap();
    desk.atm(&[
        "seat",
        "new",
        "chief",
        "--dir",
        ".",
        "--login",
        lead_login.to_str().unwrap(),
    ]);
    desk.atm(&["start", "--seat", "chief"]);
    let owner = Address::Person(own_login().expect("owner login name"));
    let lead = Address::Agent("chief".into());

    for (name, has_lead) in [("solo", false), ("worker", true)] {
        let mut args = vec!["seat", "new", name, "--dir", "."];
        if has_lead {
            args.extend(["--lead", "chief"]);
        }
        desk.atm(&args);
        desk.atm(&["start", "--seat", name]);
        let id = agent_id(name);
        let record = desk.registry().get(&id).unwrap().unwrap();
        let held = Held::open(record.launcher).unwrap().unwrap();
        fs::write(&replacement, "{}").unwrap();
        fs::rename(&replacement, &settings).unwrap();

        assert!(held.exited(WAIT).unwrap(), "{name} was not stopped");
        // The watcher clears the killed marker after posting the notices.
        until("the lock kill cleanup to finish", || {
            desk.registry().get(&id).unwrap().is_none()
                && !desk.paths.lock_watch_killed(&id).exists()
        });

        let mut history = client::open(&desk.paths.socket(), "history", json!({}), WAIT).unwrap();
        let from = Address::Agent(name.into());
        let mut notices = Vec::new();
        while let Some(line) = history.next(Some(WAIT)).unwrap() {
            if let HistoryLine::Message(msg) = serde_json::from_value(line).unwrap() {
                if msg.notice && msg.from == from {
                    notices.push(msg);
                }
            }
        }
        let (owner_notice, others) = notices.split_first().expect("no lock kill notice");
        assert_eq!(owner_notice.to, owner);
        assert!(owner_notice.body.contains("read-only box lock detached"));
        if has_lead {
            let [lead_notice] = others else {
                panic!("expected one lead notice, got {others:?}")
            };
            assert_eq!(lead_notice.to, lead);
            assert_eq!(lead_notice.body, owner_notice.body);
        } else {
            assert!(others.is_empty(), "unexpected notices: {others:?}");
        }
    }
    assert!(desk.registry().get(&agent_id("chief")).unwrap().is_some());
}

/// A run parked for subscription rollover still announces a lock-detach kill to the owner instead
/// of silently leaving the report unannounced.
#[test]
fn real_bwrap_parked_run_still_notifies_owner_on_lock_kill() {
    let desk = Desk::new();
    let settings = desk.home.join(".claude/settings.json");
    fs::write(&settings, r#"{"v":1}"#).unwrap();

    let owner = Address::Person(own_login().expect("owner login name"));
    let seat_dir = desk.work.to_str().unwrap();
    desk.atm(&["seat", "new", "reviewer", "--dir", seat_dir]);
    desk.atm(&["start", "--seat", "reviewer"]);
    let rec = desk.registry().get(&agent_id("reviewer")).unwrap().unwrap();
    let held = Held::open(rec.launcher).unwrap().unwrap();

    // Complete one turn so `delivery.json` exists on disk for this run, then mark it parked.
    desk.atm(&["send", "reviewer", "--wait", "say ready"]);
    let delivery_path = desk.paths.delivery(&agent_id("reviewer"));
    let mut saved: Value = serde_json::from_slice(&fs::read(&delivery_path).unwrap()).unwrap();
    saved["parked"] = json!({
        "login": desk.home.join(".claude"),
        "observed": 1,
        "reset": Value::Null,
    });
    fs::write(&delivery_path, serde_json::to_vec(&saved).unwrap()).unwrap();

    let mut history = client::open(
        &desk.paths.socket(),
        "history",
        json!({"follow": true}),
        WAIT,
    )
    .unwrap();

    let tmp_settings = settings.with_file_name(".settings.json.replace.tmp");
    fs::write(&tmp_settings, r#"{"v":2}"#).unwrap();
    fs::rename(&tmp_settings, &settings).unwrap();

    assert!(held.exited(WAIT).unwrap());

    let notice = loop {
        let line: HistoryLine = serde_json::from_value(
            history
                .next(Some(WAIT))
                .unwrap()
                .expect("history stream closed before parked lock-kill notice"),
        )
        .unwrap();
        if let HistoryLine::Message(msg) = line {
            if msg.notice && msg.to == owner && msg.from == Address::Agent("reviewer".into()) {
                break msg;
            }
        }
    };
    assert!(
        notice.body.contains("seat reviewer")
            && notice.body.contains(&settings.display().to_string())
            && notice.body.contains("Check "),
        "unexpected parked lock-kill notice: {}",
        notice.body
    );
    wait_claim_released(&desk, "reviewer");
    assert!(desk
        .registry()
        .get(&agent_id("reviewer"))
        .unwrap()
        .is_none());
}
