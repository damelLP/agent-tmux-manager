//! File replies from a private daemon: stored opt-in, current seat bounds and safe opens.

#![allow(clippy::panic, clippy::unwrap_used)]

mod support;

use atm_cli::client::{self, CallError, Lines};
use atm_core::{id::MessageId, limits::MAX_IMAGE, message::Draft};
use atm_protocol::code;
use atmd::store::Store;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::json;
use std::ffi::CString;
use std::fs;
use std::os::unix::{ffi::OsStrExt, fs::symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;
use support::Sandbox;

const WAIT: Duration = Duration::from_secs(15);

fn store(sb: &Sandbox) -> Store {
    fs::create_dir_all(&sb.paths.root).unwrap();
    Store::open(&sb.paths.root).unwrap()
}

fn seed(store: &Store, from: &str, body: String) -> MessageId {
    store
        .append(Draft {
            firing: None,
            sent_at: None,
            from: from.parse().unwrap(),
            to: "other".parse().unwrap(),
            body,
            reply_to: None,
            blocker: false,
            fyi: false,
            notice: false,
            final_text: false,
        })
        .unwrap()
        .id
}

fn marker(path: &Path) -> String {
    format!("[file] {}", path.display())
}

fn open(sb: &Sandbox, id: MessageId, path: &Path) -> Lines {
    client::open(
        &sb.paths.socket(),
        "history.file",
        json!({"id": id, "path": path}),
        WAIT,
    )
    .unwrap()
}

fn read_file(sb: &Sandbox, id: MessageId, path: &Path, bytes: &[u8]) -> usize {
    let mut lines = open(sb, id, path);
    let name = path.file_name().and_then(|name| name.to_str()).unwrap();
    assert_eq!(
        lines.next(Some(WAIT)).unwrap(),
        Some(json!({"file": {"name": name, "bytes": bytes.len()}}))
    );
    let mut got = Vec::new();
    let mut chunks = 0;
    while let Some(line) = lines.next(Some(WAIT)).unwrap() {
        let chunk = line.get("chunk").and_then(|v| v.as_str()).unwrap();
        let data = STANDARD.decode(chunk).unwrap();
        assert!(!data.is_empty());
        assert_eq!(STANDARD.encode(&data), chunk);
        got.extend(data);
        chunks += 1;
    }
    assert!(got == bytes, "file bytes changed in transit");
    chunks
}

fn rejected(sb: &Sandbox, id: MessageId, path: &Path, expected_code: &str) {
    let mut lines = open(sb, id, path);
    let result = lines.next(Some(WAIT));
    assert!(
        matches!(&result, Err(CallError::Daemon(e)) if e.code == expected_code && !e.message.contains('\n')),
        "{id} {path:?}: {result:?}"
    );
    assert_eq!(lines.next(Some(WAIT)).unwrap(), None);
}

fn start(sb: &Sandbox, id: &str) {
    sb.call("start", json!({"id": id, "dir": sb.dir.path()}))
        .unwrap();
}

fn unboxed(sb: &Sandbox) {
    fs::create_dir_all(&sb.paths.root).unwrap();
    fs::write(sb.paths.config(), "[sandbox]\nprovider = 'none'\n").unwrap();
}

#[test]
fn person_reads_exact_file_bytes_across_chunks_from_a_running_throwaway() {
    let sb = Sandbox::new();
    let path = sb.dir.path().join("quarterly report.html");
    // File streaming is not subject to the image archive limit.
    let bytes: Vec<u8> = (0..251u8).cycle().take(MAX_IMAGE as usize + 1).collect();
    fs::write(&path, &bytes).unwrap();
    let id = seed(
        &store(&sb),
        "writer",
        format!("Report attached:\r\n{}\r\nEnd of report.", marker(&path)),
    );
    let _daemon = sb.atmd(&[]);
    start(&sb, "writer");

    assert!(read_file(&sb, id, &path, &bytes) > 1);
    let got = sb.atm(&["history", "file", &id.to_string(), path.to_str().unwrap()]);
    assert!(got.status.success(), "{got:?}");
    assert!(got.stdout == bytes, "stdout changed file bytes");
    sb.call("stop", json!({"id": "writer"})).unwrap();
    rejected(&sb, id, &path, code::REFUSED);
}

#[test]
fn requires_a_whole_exact_line_in_an_agent_message() {
    let sb = Sandbox::new();
    let path = sb.dir.path().join("report.html");
    let other = sb.dir.path().join("reports.html");
    fs::write(&path, b"report").unwrap();
    fs::write(&other, b"other").unwrap();
    let s = store(&sb);
    let refusals = [
        (
            seed(&s, "writer", path.display().to_string()),
            &path,
            code::FILE_NOT_NAMED,
        ),
        (
            seed(&s, "writer", format!("see {}", marker(&path))),
            &path,
            code::FILE_NOT_NAMED,
        ),
        (
            seed(&s, "writer", format!("{} ", marker(&path))),
            &path,
            code::FILE_NOT_NAMED,
        ),
        (
            seed(&s, "writer", marker(&other)),
            &path,
            code::FILE_NOT_NAMED,
        ),
        (seed(&s, "@visitor", marker(&path)), &path, code::REFUSED),
        (
            seed(&s, "writer", "[file] report.html".into()),
            &PathBuf::from("report.html"),
            code::REFUSED,
        ),
    ];
    let _daemon = sb.atmd(&[]);
    start(&sb, "writer");

    rejected(&sb, "m9999".parse().unwrap(), &path, code::NOT_FOUND);
    for (id, requested, code) in refusals {
        rejected(&sb, id, requested, code);
    }
}

#[test]
fn cli_reports_two_fixed_refusals() {
    let sb = Sandbox::new();
    unboxed(&sb);
    let work = sb.user_home().join("work");
    fs::create_dir(&work).unwrap();
    let path = work.join("a report.bin");
    let outside = sb.dir.path().join("outside.bin");
    let bytes = b"\0\xffdata\n";
    fs::write(&path, bytes).unwrap();
    fs::write(&outside, bytes).unwrap();
    let s = store(&sb);
    let id = seed(&s, "writer", "[file] ~/work/a report.bin".into()).to_string();
    let outside_id = seed(&s, "writer", marker(&outside)).to_string();
    let _daemon = sb.atmd(&[]);
    sb.call("start", json!({"id": "writer", "dir": work}))
        .unwrap();

    for requested in ["~/work/a report.bin", path.to_str().unwrap()] {
        let got = sb.atm(&["history", "file", &id, requested, "--out", "result.bin"]);
        assert!(got.status.success(), "{got:?}");
        assert!(got.stdout.is_empty());
        assert_eq!(fs::read(sb.dir.path().join("result.bin")).unwrap(), bytes);
    }
    for (id, path, code, text) in [
        (&id, &outside, 3, "not on that message's [file] line"),
        (&outside_id, &outside, 4, "outside the sender's folders"),
    ] {
        let got = sb.atm(&[
            "history",
            "file",
            id,
            path.to_str().unwrap(),
            "--out",
            "result.bin",
        ]);
        assert_eq!(got.status.code(), Some(code), "{got:?}");
        assert_eq!(got.stderr, format!("atm: {text}\n").as_bytes());
        assert!(got.stdout.is_empty());
        assert_eq!(fs::read(sb.dir.path().join("result.bin")).unwrap(), bytes);
    }
    let help = sb.atm(&["history", "file", "--help"]);
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(
        help.contains("Exit 3:") && help.contains("Exit 4:"),
        "{help}"
    );
}

#[test]
fn daemon_expands_only_the_leading_home_marker_without_normalizing_the_rest() {
    let sb = Sandbox::new();
    unboxed(&sb);
    let work = sb.user_home().join("work");
    fs::create_dir(&work).unwrap();
    let path = work.join("report.bin");
    fs::write(&path, b"report").unwrap();
    let s = store(&sb);
    let absolute = seed(&s, "writer", marker(&path));
    let other = "~other/work/report.bin";
    let other_id = seed(&s, "writer", format!("[file] {other}"));
    let _daemon = sb.atmd(&[]);
    sb.call("start", json!({"id": "writer", "dir": work}))
        .unwrap();

    read_file(&sb, absolute, Path::new("~/work/report.bin"), b"report");
    for alias in ["~//work/report.bin", "~/work/./report.bin", other] {
        rejected(&sb, absolute, Path::new(alias), code::FILE_NOT_NAMED);
    }
    rejected(&sb, other_id, Path::new(other), code::REFUSED);
    rejected(&sb, other_id, &path, code::FILE_NOT_NAMED);
}

#[test]
fn refuses_outside_paths_links_special_files_and_state_even_when_unboxed() {
    let sb = Sandbox::new();
    unboxed(&sb);
    let inside = sb.dir.path().join("report.html");
    let outside_dir = tempfile::tempdir().unwrap();
    let outside = outside_dir.path().join("report.html");
    let state = sb.paths.root.join("private.txt");
    for path in [&inside, &outside, &state] {
        fs::write(path, b"file contents").unwrap();
    }
    let inside_link = sb.dir.path().join("inside-link");
    let outside_link = sb.dir.path().join("outside-link");
    let dir_link = sb.dir.path().join("folder-link");
    symlink(&inside, &inside_link).unwrap();
    symlink(&outside, &outside_link).unwrap();
    symlink(sb.dir.path(), &dir_link).unwrap();
    let root_link = sb.dir.path().join("grant-link");
    symlink(outside_dir.path(), &root_link).unwrap();
    let rw = sb.paths.root.parent().unwrap();
    let parent_alias = sb.dir.path().join("state-parent-alias");
    symlink(rw, &parent_alias).unwrap();
    let state_alias = parent_alias.join(sb.paths.root.file_name().unwrap());
    let fifo = sb.dir.path().join("pipe");
    let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: name is a live NUL-terminated path inside the test fixture.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);

    let allowed = rw.join("allowed.txt");
    fs::write(&allowed, b"").unwrap();
    let s = store(&sb);
    let allowed_id = seed(&s, "writer", marker(&allowed));
    let refusals = [
        sb.dir
            .path()
            .join("..")
            .join(outside_dir.path().file_name().unwrap())
            .join("report.html"),
        inside_link,
        outside_link,
        dir_link.join("report.html"),
        root_link.join("report.html"),
        fifo,
        sb.dir.path().join("bin"),
    ]
    .map(|path| (seed(&s, "writer", marker(&path)), path));
    let outside = [outside, state_alias.join("private.txt"), state]
        .map(|path| (seed(&s, "writer", marker(&path)), path));
    let _daemon = sb.atmd(&[("ATM_CORE_HOME", state_alias.to_str().unwrap())]);
    sb.call(
        "start",
        json!({"id": "writer", "dir": sb.dir.path(), "sandbox": {"ro": [root_link], "rw": [rw]}}),
    )
    .unwrap();

    for (id, path) in refusals {
        rejected(&sb, id, &path, code::REFUSED);
    }
    for (id, path) in outside {
        rejected(&sb, id, &path, code::FILE_OUTSIDE_FOLDERS);
    }
    assert_eq!(read_file(&sb, allowed_id, &allowed, b""), 0);
}

#[test]
fn uses_running_bounds_then_current_seat_configuration_after_stop() {
    let sb = Sandbox::new();
    let work = tempfile::tempdir().unwrap();
    let ro = tempfile::tempdir().unwrap();
    let rw = tempfile::tempdir().unwrap();
    let launched_ro = tempfile::tempdir().unwrap();
    let s = store(&sb);
    let [seat_work, configured_ro, shared_rw, run_work, run_ro] = [
        work.path(),
        ro.path(),
        rw.path(),
        sb.dir.path(),
        launched_ro.path(),
    ]
    .map(|dir| {
        let path = dir.join("report.html");
        fs::write(&path, b"report").unwrap();
        (seed(&s, "writer", marker(&path)), path)
    });
    let _daemon = sb.atmd(&[]);
    sb.call(
        "seat.new",
        json!({"name": "writer", "dir": work.path(), "sandbox": {"ro": [ro.path()], "rw": [rw.path()]}}),
    )
    .unwrap();
    sb.call(
        "start",
        json!({"seat": "writer", "dir": sb.dir.path(), "dir_explicit": true,
               "sandbox": {"ro": [launched_ro.path()]}}),
    )
    .unwrap();

    for (id, path) in [&seat_work, &configured_ro] {
        rejected(&sb, *id, path, code::FILE_OUTSIDE_FOLDERS);
    }
    for (id, path) in [&run_work, &run_ro, &shared_rw] {
        read_file(&sb, *id, path, b"report");
    }
    sb.call("stop", json!({"id": "writer"})).unwrap();
    for (id, path) in [&run_work, &run_ro] {
        rejected(&sb, *id, path, code::FILE_OUTSIDE_FOLDERS);
    }
    for (id, path) in [&seat_work, &configured_ro, &shared_rw] {
        read_file(&sb, *id, path, b"report");
    }
}

#[test]
fn an_agent_cannot_read_its_own_attachment() {
    let sb = Sandbox::scripted();
    let path = sb.dir.path().join("report.html");
    fs::write(&path, b"report").unwrap();
    let id = seed(&store(&sb), "writer", marker(&path));
    fs::write(
        sb.dir.path().join("check-file.py"),
        r#"import json, os, socket, sys
endpoint, mid = sys.argv[1:]
with socket.socket(socket.AF_UNIX) as conn:
    conn.settimeout(10)
    conn.connect(endpoint)
    params = dict(id=mid, path=os.path.abspath('report.html'))
    conn.sendall(json.dumps(dict(id='check', method='history.file', params=params)).encode() + b'\n')
    with conn.makefile() as lines:
        reply = [json.loads(line) for line in lines]
print(reply)
assert len(reply) == 1 and reply[0]['error']['code'] == 'refused', reply
print('checked')
"#,
    )
    .unwrap();
    let _daemon = sb.atmd(&[]);
    start(&sb, "writer");
    let command = format!(
        "python3 check-file.py '{}' {id}",
        sb.paths.socket().display()
    );
    let mut lines = client::open(
        &sb.paths.socket(),
        "send",
        json!({"to": "writer", "body": format!("run {command} ; say done"), "wait": true}),
        WAIT,
    )
    .unwrap();
    assert!(lines.next(Some(WAIT)).unwrap().is_some(), "send ack");
    assert!(lines.next(Some(WAIT)).unwrap().is_some(), "turn answer");
    let log = fs::read_to_string(&sb.log).unwrap();
    assert!(
        log.contains(&format!("{command} -> 0:")) && log.contains("\nchecked\n"),
        "{log}"
    );
}
