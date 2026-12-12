//! Loopback web server and pairing over HTTP, backed by a private real daemon.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;

use atm_cli::client;
use atm_core::limits::MAX_IMAGE_COUNT;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpStream},
    os::unix::fs::{symlink, PermissionsExt},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use support::Sandbox;

const WAIT: Duration = Duration::from_secs(5);
const HOST: &str = "desk.example.test";
const LOGIN: &str = "reader@example.test";

struct Web {
    child: Child,
    port: u16,
}

impl Drop for Web {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn cmd(sb: &Sandbox, state: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_atm"));
    cmd.env_remove("ATM_AGENT")
        .env_remove("ATM_SOCKET")
        .env("ATM_CORE_HOME", &sb.paths.root)
        .env("XDG_STATE_HOME", state)
        .env("HOME", sb.user_home());
    cmd
}

impl Web {
    fn start(sb: &Sandbox, state: &Path) -> Self {
        Self::start_with_config(sb, state, "")
    }

    fn start_with_config(sb: &Sandbox, state: &Path, extra: &str) -> Self {
        fs::create_dir_all(&sb.paths.root).unwrap();
        fs::write(
            sb.paths.preferred_config(),
            format!("[web]\nport = 0\npublic_url = 'https://{HOST}'\nlogin = '{LOGIN}'\n{extra}"),
        )
        .unwrap();
        let log = state.join("web.log");
        let mut web = Self {
            child: cmd(sb, state)
                .arg("web")
                .stderr(Stdio::from(fs::File::create(&log).unwrap()))
                .spawn()
                .unwrap(),
            port: 0,
        };
        let until = Instant::now() + WAIT;
        loop {
            let log = fs::read_to_string(&log).unwrap();
            if let Some(port) = log
                .lines()
                .find_map(|l| l.strip_prefix("atm web: listening on http://127.0.0.1:"))
            {
                web.port = port.parse().unwrap();
                assert_eq!(
                    log.matches(atm_cli::web::DEDICATED_HOST).count(),
                    1,
                    "{log}"
                );
                return web;
            }
            assert!(
                web.child.try_wait().unwrap().is_none() && Instant::now() < until,
                "{log}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn connect(&self, method: &str, route: &str, cookie: &str, body: Option<Value>) -> TcpStream {
        self.connect_as(method, route, LOGIN, cookie, body)
    }

    fn connect_as(
        &self,
        method: &str,
        route: &str,
        login: &str,
        cookie: &str,
        body: Option<Value>,
    ) -> TcpStream {
        let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let cookie = if cookie.is_empty() {
            String::new()
        } else {
            format!("Cookie: {cookie}\r\n")
        };
        write!(socket, "{method} {route} HTTP/1.1\r\nHost: {HOST}\r\nTailscale-User-Login: {login}\r\nConnection: close\r\nOrigin: https://{HOST}\r\n{cookie}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        socket
    }

    fn request(
        &self,
        method: &str,
        route: &str,
        cookie: &str,
        body: Option<Value>,
    ) -> (String, Vec<u8>) {
        read_response(self.connect(method, route, cookie, body))
    }

    fn pair(&self, sb: &Sandbox, state: &Path) -> String {
        let code = cmd(sb, state).args(["web", "pair"]).output().unwrap();
        assert!(code.status.success(), "{code:?}");
        let code = String::from_utf8(code.stdout).unwrap();
        let (headers, _) = self.request("POST", "/api/pair", "", Some(json!({"code":code.trim()})));
        assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
        headers
            .lines()
            .find_map(|h| h.strip_prefix("Set-Cookie: "))
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    }

    fn signal_and_wait(&mut self) {
        let pid = i32::try_from(self.child.id()).unwrap();
        // SAFETY: signal just the web child created by this fixture.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        let until = Instant::now() + WAIT;
        loop {
            if let Some(exit) = self.child.try_wait().unwrap() {
                assert!(exit.success(), "{exit}");
                return;
            }
            assert!(Instant::now() < until, "web did not stop promptly");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn read_response(mut socket: TcpStream) -> (String, Vec<u8>) {
    let mut response = Vec::new();
    socket.read_to_end(&mut response).unwrap();
    let at = response
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    let data = response.split_off(at + 4);
    (String::from_utf8(response).unwrap(), data)
}

fn wait_for(stream: &mut BufReader<TcpStream>, pattern: &str) {
    let until = Instant::now() + WAIT;
    let mut got = String::new();
    while !got.contains(pattern) {
        assert!(
            Instant::now() < until && stream.read_line(&mut got).unwrap() > 0,
            "expected {pattern}, got {got}"
        );
    }
}

#[test]
fn the_paired_update_button_result_is_on_web_and_terminal_status() {
    let sb = Sandbox::new();
    let bin = sb.dir.path().join("bin");
    let stub = |name, body| {
        let path = bin.join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    };
    stub("systemctl", "#!/bin/sh\ncat \"$FAKE_LOG.pid\"\n");
    // This fake unit completes before returning. It leaves the outcome the updater would have written.
    stub(
        "systemd-run",
        r#"#!/usr/bin/env python3
import json, os, pathlib, sys
if sys.argv[1:] == ['--version']:
    print('systemd 257')
else:
    path = pathlib.Path(os.environ['ATM_CORE_HOME']) / 'update' / 'outcome.json'
    queued = json.loads(path.read_text())
    assert queued['state'] == 'started' and queued['step'] == 'queued'
    assert queued['commit'] in sys.argv and queued['notify'] == [] and queued['run_id']
    ended = path.with_suffix('.new')
    ended.write_text(json.dumps(dict(queued, state='live', step='health', version='9.9.9', swapped=True)))
    ended.replace(path)
"#,
    );
    let repo = sb.dir.path().join("checkout");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let done = Command::new("git")
            .args([
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=tester@example.test",
            ])
            .args(args)
            .current_dir(&repo)
            .env_clear()
            .env("HOME", sb.user_home())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(done.status.success(), "git {args:?}: {done:?}");
        String::from_utf8(done.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "--initial-branch=main", "--quiet"]);
    git(&[
        "commit",
        "--allow-empty",
        "--quiet",
        "-m",
        "a local test update",
    ]);
    let commit = git(&["rev-parse", "HEAD"]);
    let daemon = sb.atmd(&[]);
    fs::write(sb.log.with_extension("pid"), daemon.child.id().to_string()).unwrap();
    let state = sb.user_home().join("state");
    fs::create_dir(&state).unwrap();
    let web = Web::start_with_config(&sb, &state, &format!("[update]\nrepo = {}\n", json!(repo)));
    let cookie = web.pair(&sb, &state);
    let request = |method, path, body| {
        let (headers, bytes) = web.request(method, path, &cookie, body);
        assert!(headers.starts_with("HTTP/1.1 200"), "{headers} {bytes:?}");
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    let candidate = request("GET", "/api/update", None);
    assert_eq!(candidate["head"]["commit"], commit);
    assert!(candidate["last"].is_null());
    let mut terminal =
        client::open(&sb.paths.socket(), "status", json!({"follow":true}), WAIT).unwrap();
    assert!(terminal.next(Some(WAIT)).unwrap().unwrap()["last_update"].is_null());
    let started = request(
        "POST",
        "/api/update/install",
        Some(json!({"commit":commit})),
    );
    assert_eq!(started["commit"], commit);
    let after = request("GET", "/api/update/status", None);
    let line = format!("atm 9.9.9 ({}) live", commit.get(..12).unwrap());
    assert_eq!(after["last"]["line"], line);
    let snapshot = terminal.next(Some(WAIT)).unwrap().unwrap();
    assert_eq!(snapshot["last_update"], line);
    assert!(after["last"]["run_id"].is_string());
    assert_eq!(snapshot["last_update_run"], after["last"]["run_id"]);
}

#[test]
fn paired_web_sends_and_follows_messages_and_reads_pictures() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    sb.call(
        "start",
        json!({"id":"reader", "harness":"claude", "dir": sb.dir.path()}),
    )
    .unwrap();
    let state = &sb.user_home().join("state");
    fs::create_dir(state).unwrap();
    let private = state.join("atm-web");
    let uploads = private.join("uploads");
    for folder in [&private, &uploads] {
        fs::create_dir(folder).unwrap();
        fs::set_permissions(folder, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(uploads.join("upload-leftover"), b"old draft").unwrap();
    let mut web = Web::start(&sb, state);
    assert!(!uploads.join("upload-leftover").exists());
    let cookie = &web.pair(&sb, state);
    let mut status = BufReader::new(web.connect("GET", "/api/status", cookie, None));
    wait_for(&mut status, "event: status");
    wait_for(&mut status, "\"id\":\"reader\"");
    let mut history =
        BufReader::new(web.connect("GET", "/api/history/reader?last=20", cookie, None));
    wait_for(&mut history, "data: {\"connected\":true}");
    let pictures: [(&[u8], &str); 2] = [
        (b"\x89PNG\r\n\x1a\n", "image/png"),
        (b"GIF89a", "image/gif"),
    ];
    let encoded = pictures.map(|(bytes, _)| STANDARD.encode(bytes));
    let (headers, body) = web.request(
        "POST",
        "/api/send",
        cookie,
        Some(json!({"to":"reader","body":"from web [Image #1]","pictures":encoded})),
    );
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers} {body:?}");
    let sent: Value = serde_json::from_slice(&body).unwrap();
    let id = sent["id"].as_str().unwrap();
    wait_for(&mut history, "event: message");
    wait_for(&mut history, "from web");
    let saved = client::call(
        &sb.paths.socket(),
        "history",
        json!({"with":["reader"], "last": 10}),
        WAIT,
    )
    .unwrap();
    assert_eq!(saved["message"]["id"], id);
    assert_eq!(
        saved["message"]["body"],
        "from web [Image #1]\n[Image #2]\n[Image #3]"
    );
    for ((picture, mime), number) in pictures.into_iter().zip([2, 3]) {
        let (headers, body) =
            web.request("GET", &format!("/api/pictures/{id}/{number}"), cookie, None);
        assert!(
            headers.contains(&format!("Content-Type: {mime}"))
                && headers.contains("X-Content-Type-Options: nosniff"),
            "{headers}"
        );
        assert_eq!(body, picture);
    }
    let (headers, body) = web.request(
        "POST",
        "/api/send",
        cookie,
        Some(json!({"to":"reader","body":"kept","pictures":[encoded[0], STANDARD.encode("not a picture")]})),
    );
    assert!(headers.starts_with("HTTP/1.1 400"));
    assert!(String::from_utf8(body)
        .unwrap()
        .contains("Image #2 is not a PNG, JPEG, GIF or WebP"));
    assert_eq!(fs::read_dir(&uploads).unwrap().count(), 0);
    let unpair = cmd(&sb, state).args(["web", "unpair"]).output().unwrap();
    assert!(unpair.status.success(), "{unpair:?}");
    let mut left = String::new();
    status.read_to_string(&mut left).unwrap();
    assert!(left.ends_with("0\r\n\r\n"));
    assert!(web
        .request("GET", &format!("/api/pictures/{id}/2"), cookie, None)
        .0
        .starts_with("HTTP/1.1 401"));
    web.signal_and_wait();
}

#[test]
fn only_the_owner_can_follow_a_trace_and_read_step_bodies() {
    let sb = Sandbox::scripted();
    // The scripted fixture supplies Claude and Pi; explicitly add a fake for the untraced harness.
    #[cfg(feature = "codex")]
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/bin/fake-harness"),
        sb.dir.path().join("bin/codex"),
    )
    .unwrap();
    let _daemon = sb.atmd(&[]);
    let agents = [
        ("reader", "claude"),
        #[cfg(feature = "codex")]
        ("untraced", "codex"),
    ];
    for (id, harness) in agents {
        sb.call(
            "start",
            json!({"id":id, "harness":harness, "dir": sb.dir.path()}),
        )
        .unwrap();
    }
    for body in [
        "tool Read older.txt ; say first",
        "say second",
        "say third",
        "say fourth",
    ] {
        let mut answer = client::open(
            &sb.paths.socket(),
            "send",
            json!({"to":"reader","body":body,"wait":true}),
            WAIT,
        )
        .unwrap();
        assert!(answer.next(Some(WAIT)).unwrap().unwrap()["id"].is_string());
        assert!(answer.next(Some(WAIT)).unwrap().unwrap()["reply"].is_object());
    }
    let state = &sb.user_home().join("state");
    fs::create_dir(state).unwrap();
    let web = Web::start(&sb, state);
    let cookie = &web.pair(&sb, state);
    let run = sb.call("trace", json!({"id":"reader"})).unwrap()["run"]
        .as_str()
        .unwrap()
        .to_owned();
    let step = format!("/api/trace/reader/step/2?run={run}");
    for path in ["/api/trace/reader", &step] {
        for (login, cookie, status) in [
            (LOGIN, "", 401),
            ("other@example.test", cookie.as_str(), 403),
        ] {
            let (headers, body) = read_response(web.connect_as("GET", path, login, cookie, None));
            assert!(
                headers.starts_with(&format!("HTTP/1.1 {status}")),
                "{headers}"
            );
            assert!(!headers.contains("text/event-stream"));
            let value: Value = serde_json::from_slice(&body).unwrap();
            assert!(
                value["error"].is_string() && value["body"].is_null() && value["run"].is_null(),
                "{value}"
            );
        }
    }
    #[cfg(feature = "codex")]
    {
        // Use the untraced agent's actual run to reach the daemon's unsupported-harness refusal.
        let record = atmd::registry::Registry::new(sb.paths.clone())
            .get(&"untraced".parse().unwrap())
            .unwrap()
            .unwrap();
        let untraced_step = format!(
            "/api/trace/untraced/step/1?run={}.{}",
            record.launcher.pid, record.launcher.start
        );
        for path in ["/api/trace/untraced", &untraced_step] {
            let (headers, body) = web.request("GET", path, cookie, None);
            assert!(headers.starts_with("HTTP/1.1 403"), "{headers} {body:?}");
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["error"],
                "untraced runs on codex, which atm does not follow"
            );
        }
    }
    let mut trace = BufReader::new(web.connect("GET", "/api/trace/reader", cookie, None));
    let mut backlog = String::new();
    while !backlog.contains(r#"data: {"live":true}"#) {
        assert!(trace.read_line(&mut backlog).unwrap() > 0, "{backlog}");
    }
    assert!(
        backlog.starts_with("HTTP/1.1 200") && backlog.contains("Content-Type: text/event-stream")
    );
    assert!(backlog.contains(&format!(r#"data: {{"run":"{run}"}}"#)));
    for n in [2, 3, 4] {
        assert!(backlog.contains(&format!(r#""turn":{n},"#)), "{backlog}");
    }
    assert!(!backlog.contains(r#""turn":1,"#));

    let earlier = format!("/api/trace/reader?before=2&run={run}");
    let (headers, body) = web.request("GET", &earlier, cookie, None);
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains(r#""turn":1,"#) && !body.contains(r#""turn":2,"#));
    assert!(
        !body.contains("result 1"),
        "tool bodies do not travel in the stream"
    );
    assert!(body.contains(r#"data: {"end":true}"#) && body.ends_with("0\r\n\r\n"));
    let (headers, body) = web.request("GET", &step, cookie, None);
    assert!(headers.starts_with("HTTP/1.1 200") && headers.contains("Cache-Control: no-store"));
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"step":2,"body":"Read older.txt: result 1","truncated":false})
    );
    let (headers, body) = web.request("GET", "/api/trace/reader/step/2?run=old", cookie, None);
    assert!(headers.starts_with("HTTP/1.1 404"), "{headers}");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        "reader's run you are reading has ended"
    );

    sb.call(
        "send",
        json!({"to":"reader","body":"tool Read live-trace.txt ; gate trace-stop ; say later"}),
    )
    .unwrap();
    wait_for(&mut trace, "live-trace.txt");
    sb.call("stop", json!({"id":"reader"})).unwrap();
    let mut end = String::new();
    trace.read_to_string(&mut end).unwrap();
    assert!(
        end.contains(r#"data: {"end":true}"#) && end.ends_with("0\r\n\r\n"),
        "{end}"
    );
}

#[test]
fn a_pre_update_page_can_send_text_or_a_single_picture() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    sb.call(
        "start",
        json!({"id":"reader", "harness":"claude", "dir": sb.dir.path()}),
    )
    .unwrap();
    let state = &sb.user_home().join("state");
    fs::create_dir(state).unwrap();
    let web = Web::start(&sb, state);
    let cookie = web.pair(&sb, state);
    let send = |request| {
        let (headers, body) = web.request("POST", "/api/send", &cookie, Some(request));
        assert!(headers.starts_with("HTTP/1.1 200"), "{headers} {body:?}");
        serde_json::from_slice::<Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let picture = |id: &str, number| {
        web.request(
            "GET",
            &format!("/api/pictures/{id}/{number}"),
            &cookie,
            None,
        )
    };
    let id = send(json!({"to":"reader","body":"text only","picture":null}));
    assert!(picture(&id, 1).0.starts_with("HTTP/1.1 404"));

    let png = b"\x89PNG\r\n\x1a\n";
    let gif = b"GIF89a";
    let id = send(json!({"to":"reader","body":"one picture","picture":STANDARD.encode(png)}));
    assert_eq!(picture(&id, 1).1, png);
    let id = send(
        json!({"to":"reader","body":"mixed fields","picture":STANDARD.encode(png),
        "pictures":[STANDARD.encode(gif)]}),
    );
    assert_eq!(picture(&id, 1).1, png);
    assert_eq!(picture(&id, 2).1, gif);

    let (headers, body) = web.request(
        "POST",
        "/api/send",
        &cookie,
        Some(json!({
            "to":"reader", "body":"too many", "picture":STANDARD.encode(png),
            "pictures":vec![STANDARD.encode(gif); MAX_IMAGE_COUNT]
        })),
    );
    assert!(headers.starts_with("HTTP/1.1 400"), "{headers}");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        format!("A message can have at most {MAX_IMAGE_COUNT} pictures.")
    );
}

#[test]
fn web_pairing_refuses_to_touch_state_without_atmd() {
    let sb = Sandbox::new();
    let state = sb.user_home().join("state");
    for action in ["pair", "unpair"] {
        let refused = cmd(&sb, &state).args(["web", action]).output().unwrap();
        assert!(
            !refused.status.success(),
            "atm web {action} succeeded without atmd"
        );
        assert!(refused.stdout.is_empty());
        assert!(String::from_utf8_lossy(&refused.stderr)
            .contains("atm web cannot verify caller identity: atmd is not running"));
        assert!(!state.exists());
    }
}

#[test]
fn web_commands_refuse_wrong_private_folder_mode() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    let state = &sb.user_home().join("state");
    fs::create_dir(state).unwrap();
    let path = state.join("atm-web");
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    for args in [&["web"][..], &["web", "pair"], &["web", "unpair"]] {
        let refused = cmd(&sb, state).args(args).output().unwrap();
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("mode 0700"));
    }
}

#[test]
fn the_canonical_web_state_must_be_strictly_inside_home() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    let outside = tempfile::tempdir().unwrap();
    let local = sb.user_home().join(".local");
    fs::create_dir_all(&local).unwrap();
    symlink(outside.path(), local.join("state")).unwrap();
    let home_is_atm_web = outside.path().join("atm-web");
    for args in [&["web"][..], &["web", "pair"], &["web", "unpair"]] {
        for (fallback, home) in [
            (false, sb.user_home()),
            (true, sb.user_home()),
            (false, home_is_atm_web.clone()),
        ] {
            if home == home_is_atm_web {
                fs::create_dir_all(&home).unwrap();
            }
            let mut command = cmd(&sb, outside.path());
            command.args(args).env("HOME", home);
            if fallback {
                command.env_remove("XDG_STATE_HOME");
            }
            let refused = command.output().unwrap();
            assert!(!refused.status.success());
            assert!(
                String::from_utf8_lossy(&refused.stderr).contains("must be inside HOME"),
                "{refused:?}"
            );
        }
    }
    assert_eq!(fs::read_dir(&home_is_atm_web).unwrap().count(), 0);
}

#[test]
fn web_caps_open_streams_without_blocking_ordinary_requests() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    let state = &sb.user_home().join("state");
    fs::create_dir(state).unwrap();
    let mut web = Web::start(&sb, state);
    let cookie = web.pair(&sb, state);
    let mut streams = Vec::new();
    for _ in 0..64 {
        let mut stream = BufReader::new(web.connect("GET", "/api/status", &cookie, None));
        wait_for(&mut stream, "event: status");
        streams.push(stream);
    }
    assert!(web
        .request("GET", "/api/status", &cookie, None)
        .0
        .starts_with("HTTP/1.1 503"));
    assert!(web
        .request("GET", "/", "", None)
        .0
        .starts_with("HTTP/1.1 200"));
    let clear = cmd(&sb, state).args(["web", "unpair"]).output().unwrap();
    assert!(clear.status.success());
    for mut stream in streams {
        let mut tail = String::new();
        stream.read_to_string(&mut tail).unwrap();
        assert!(tail.ends_with("0\r\n\r\n"));
    }
    assert!(web
        .request("GET", "/", "", None)
        .0
        .starts_with("HTTP/1.1 200"));
    web.signal_and_wait();
}
