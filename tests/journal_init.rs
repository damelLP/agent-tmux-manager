#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used)] // test fixtures and subprocess assertions

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn init(root: &Path, state: &Path, base: &str) -> Output {
    Command::new("/usr/bin/timeout")
        .args([
            "--kill-after=5s",
            "30s",
            env!("CARGO_BIN_EXE_atmd"),
            "init-journal",
        ])
        .arg("--state-dir")
        .arg(state)
        .args(["--base", base])
        .current_dir(root)
        .env("ATM_STATE_DIR", root.join("ignored-state"))
        .env("ATM_SOCKET", root.join("unused.sock"))
        .output()
        .unwrap()
}

#[test]
fn init_journal_is_offline_and_uses_explicit_state() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let state = root.join("state");
    fs::create_dir(&state).unwrap();
    for _ in 0..2 {
        let output = init(root, &state, "9007199254740991");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(fs::read(state.join("log/format")).unwrap(), b"1\n");
    let marker = state.join("log/events/9007199254740991.jsonl");
    assert!(fs::read(&marker).unwrap().is_empty());
    assert_eq!(fs::read_dir(state.join("log/events")).unwrap().count(), 2);
    assert!(!state.join("atmd.pid").exists());
    assert!(!root.join("ignored-state").exists());
    assert!(!root.join("unused.sock").exists());
    assert!(!root.join("unused.sock.lock").exists());
}

#[test]
fn init_journal_refuses_invalid_inputs_without_creating_storage() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let state = root.join("state");
    fs::create_dir(&state).unwrap();
    for (path, base, diagnostic) in [
        (state.as_path(), "0", "base"),
        (state.as_path(), "9007199254740992", "base"),
        (Path::new("state"), "1", "absolute"),
        (&root.join("missing"), "1", "missing"),
    ] {
        let output = init(root, path, base);
        assert_eq!(output.status.code(), Some(1));
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(diagnostic), "{error}");
        assert!(!state.join("log").exists());
        assert!(!root.join("missing").exists());
    }
}

#[test]
fn init_journal_refuses_other_segments_without_repairing() {
    for (records, base, extra) in [
        ("", "1000000000", false),
        (
            "{\"seq\":1,\"ts\":\"2023-11-14T22:13:20Z\",\"kind\":\"future.event\",\"body\":{}}\n",
            "1",
            false,
        ),
        ("{\"seq\":1", "1", false),
        ("corrupt\n", "1", false),
        ("", "1", true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let events = root.join("log/events");
        fs::create_dir_all(&events).unwrap();
        fs::write(root.join("log/format"), "1\n").unwrap();
        let old = events.join("00000001.jsonl");
        fs::write(&old, records).unwrap();
        if extra {
            fs::write(events.join("00000002.jsonl"), []).unwrap();
        }
        let output = init(root, root, base);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(fs::read_to_string(old).unwrap(), records);
        assert!(!events.join("1000000000.jsonl").exists());
        assert_eq!(
            fs::read_dir(events).unwrap().count(),
            2 + usize::from(extra)
        );
    }
}

#[test]
fn init_journal_refuses_unsupported_marker_and_incompatible_paths() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let state = root.join("state");
    fs::create_dir(&state).unwrap();
    use std::os::unix::fs::symlink;
    let alias = root.join("alias");
    symlink(&state, &alias).unwrap();
    assert_eq!(init(root, &alias, "1").status.code(), Some(1));
    assert!(!state.join("log").exists());
    assert_eq!(init(root, &alias.join("."), "1").status.code(), Some(1));
    assert!(!state.join("log").exists());

    let log = state.join("log");
    fs::write(&log, "not a dir").unwrap();
    assert_eq!(init(root, &state, "1").status.code(), Some(1));
    assert_eq!(fs::read_to_string(&log).unwrap(), "not a dir");
    fs::remove_file(&log).unwrap();
    fs::create_dir(&log).unwrap();
    let events = log.join("events");
    let outside = root.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &events).unwrap();
    assert_eq!(init(root, &state, "1").status.code(), Some(1));
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    fs::remove_file(&events).unwrap();
    fs::create_dir(&events).unwrap();

    let format = log.join("format");
    fs::write(&format, "2\n").unwrap();
    let output = init(root, &state, "1");
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("unsupported log format"));
    assert_eq!(fs::read_to_string(&format).unwrap(), "2\n");
    fs::write(&format, "1\n").unwrap();
    let segment = events.join("00000001.jsonl");
    symlink(outside.join("untouched"), &segment).unwrap();
    assert_eq!(init(root, &state, "1").status.code(), Some(1));
    assert!(!outside.join("untouched").exists());
    fs::remove_file(&segment).unwrap();
    fs::create_dir(&segment).unwrap();
    assert_eq!(init(root, &state, "1").status.code(), Some(1));
    assert!(segment.is_dir());
}

#[test]
fn init_journal_contends_on_events_lock_not_socket() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path();
    let holder = atmd::eventlog::EventLog::open(state, atmd::eventlog::Stream::Events).unwrap();
    let marker = state.join("log/events/00000001.jsonl");
    // Exact retry would be legal were the writer not holding the stream lock.
    let output = init(state, state, "1");
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("stream already locked"), "{error}");
    assert!(fs::read(&marker).unwrap().is_empty());
    assert!(!state.join("unused.sock.lock").exists());
    drop(holder);
}
