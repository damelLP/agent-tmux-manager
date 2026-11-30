#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use std::{
    future::pending,
    os::unix::{fs::symlink, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::oneshot,
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(30);

tokio::task_local! { pub(super) static GETENT: (std::path::PathBuf, CancellationToken); }

#[tokio::test]
async fn page_joins_the_killed_lookup_when_its_future_is_dropped() {
    // Synthetic: a getent stand-in reports its pid, then blocks opening an unwritten FIFO.
    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("getent.ready");
    let hold = dir.path().join("getent.hold");
    assert!(std::process::Command::new("mkfifo")
        .args([&ready, &hold])
        .status()
        .unwrap()
        .success());
    let reader = tokio::net::unix::pipe::OpenOptions::new()
        .read_write(true)
        .open_receiver(ready)
        .unwrap();
    let exe = stand_in(
        dir.path(),
        "printf '%s\\n' \"$$\" > \"$0.ready\"\nread -r line < \"$0.hold\"\n",
    );
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    let permit = slots.clone().acquire_owned().await.unwrap();
    let stop = CancellationToken::new();
    let worker_stop = CancellationToken::new();
    timeout(
        DEADLINE,
        GETENT.scope((exe, worker_stop.clone()), async {
            let mut page = Box::pin(page(
                "https://fixture.invalid/",
                "own.invalid",
                &stop,
                permit,
            ));
            assert!(futures_util::poll!(&mut page).is_pending());
            let mut pid = String::new();
            let mut reader = BufReader::new(reader);
            tokio::select! {
                result = &mut page => panic!("page returned {result:?} before getent reported its pid"),
                line = reader.read_line(&mut pid) => line.unwrap(),
            };
            let proc =
                std::path::Path::new("/proc").join(pid.trim().parse::<u32>().unwrap().to_string());
            assert!(proc.exists());
            // Same-thread runtime: the worker cannot clean up inside this poll. The join must wait.
            stop.cancel();
            assert!(futures_util::poll!(&mut page).is_pending());
            assert!(
                worker_stop.is_cancelled(),
                "dropping lookup must signal its worker"
            );
            assert_eq!(slots.available_permits(), 0);
            assert!(page.await.is_none());
            assert!(!proc.exists(), "getent still exists after page returned");
            assert_eq!(slots.available_permits(), 1);
        }),
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn lookup_grace_releases_its_join_but_not_its_slot_without_exit() {
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
    let permit = std::sync::Arc::new(slots.clone().acquire_owned().await.unwrap());
    let (answer, mut result) = oneshot::channel();
    let (done, mut joined) = oneshot::channel();
    let (exit, pending) = oneshot::channel();
    let mut worker = Box::pin(finish_lookup(None, answer, done, permit, async {
        pending.await.unwrap()
    }));
    assert!(futures_util::poll!(&mut worker).is_pending());
    tokio::time::advance(Duration::from_secs(3)).await;
    assert!(futures_util::poll!(&mut worker).is_pending());
    assert!(result.try_recv().unwrap().is_none());
    joined.try_recv().unwrap();
    assert_eq!(slots.available_permits(), 0);
    exit.send(()).unwrap();
    worker.await;
    assert_eq!(slots.available_permits(), 1);
}

#[test]
fn ahosts_parsing_is_strict_and_preserves_first_address_order() {
    // Synthetic: same three socket types as getent, with an IPv4/IPv6 mix and duplicate rows.
    let output = b"2001:4860::42   STREAM fixture.invalid\n2001:4860::42   DGRAM   \n8.8.8.1         RAW    \n8.8.8.1         STREAM fixture.invalid\n";
    assert_eq!(
        parse(output).unwrap(),
        [
            "2001:4860::42".parse::<IpAddr>().unwrap(),
            "8.8.8.1".parse().unwrap()
        ]
    );
    for bad in [
        &b""[..],
        &b"\n"[..],
        &b"invalid STREAM fixture.invalid\n"[..],
        &b"8.8.8.1 STREAM ok.invalid\n127.0.0.1 bad\n"[..],
        &b"::1%lo STREAM fixture.invalid\n"[..],
        &b"8.8.8.1\n"[..],
        &b"8.8.8.1 PRIVATE\n"[..],
        &b"8.8.8.1 STREAM name trailing\n"[..],
        &b"8.8.8.1 STREAM name\x00\n"[..],
        &b"8.8.8.1 RAW \xff\n"[..],
        &b"8.8.8.1 STREAM incomplete"[..],
    ] {
        assert_eq!(parse(bad), None, "{:?}", String::from_utf8_lossy(bad));
    }
}

async fn run(child: &mut Child, expire: impl Future<Output = ()>) -> Option<Vec<IpAddr>> {
    let (answer, read) = oneshot::channel();
    let (done, _joined) = oneshot::channel();
    let permit = Arc::new(tokio::sync::Semaphore::new(1))
        .acquire_owned()
        .await
        .unwrap();
    let result = read_or_kill(child, expire).await;
    finish_lookup(
        result,
        answer,
        done,
        Arc::new(permit),
        fetch::wait_for_exit(child),
    )
    .await;
    read.await.unwrap()
}

// A sibling fork can inherit a writer until exec. Only the sourced data file is
// written at runtime, never the executable that the kernel must open for exec.
fn stand_in(dir: &Path, script: &str) -> PathBuf {
    let exe = dir.join("getent");
    std::fs::write(exe.with_extension("sh"), script).unwrap();
    symlink(
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/getent"),
        &exe,
    )
    .unwrap();
    exe
}

fn fake(script: &str) -> (tempfile::TempDir, Command) {
    let dir = tempfile::tempdir().unwrap();
    let prefix = "[ \"$#\" -eq 2 ] && [ \"$1\" = ahosts ] && [ \"$2\" = fixture.invalid ] && [ -z \"${HOME+x}\" ] || exit 79\n";
    stand_in(dir.path(), &format!("{prefix}{script}"));
    let mut cmd = command("fixture.invalid");
    cmd.env("PATH", dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    (dir, cmd)
}

#[tokio::test]
async fn waits_for_success_and_refuses_a_valid_prefix_from_a_nonzero_exit() {
    for (script, expected) in [
        ("printf '8.8.8.1 STREAM fixture.invalid\\n'; exit 0", true),
        ("printf '8.8.8.1 STREAM fixture.invalid\\n'; exit 2", false),
    ] {
        let (_dir, mut cmd) = fake(script);
        let mut child = cmd.spawn().unwrap();
        let found = timeout(DEADLINE, run(&mut child, pending())).await.unwrap();
        assert_eq!(found, expected.then(|| vec!["8.8.8.1".parse().unwrap()]));
        assert!(
            child.id().is_none(),
            "resolver did not reap a completed child"
        );
    }
}

#[tokio::test]
async fn held_getent_is_killed_and_reaped_at_an_injected_deadline() {
    let (_dir, mut cmd) = fake("printf '8.8.8.1 STREAM fixture.invalid\\n'\nprintf 'ready\\n' >&2\nIFS= read -r line\nexit 0\n");
    let mut child = cmd.spawn().unwrap();
    let _hold = child.stdin.take().unwrap();
    let mut seen = BufReader::new(child.stderr.take().unwrap());
    let (expired, deadline) = oneshot::channel();
    timeout(DEADLINE, async {
        let proof = async {
            let mut ready = String::new();
            seen.read_line(&mut ready).await.unwrap();
            assert_eq!(ready, "ready\n");
            expired.send(()).unwrap();
        };
        let (answer, ()) = tokio::join!(run(&mut child, async { deadline.await.unwrap() }), proof);
        assert_eq!(answer, None);
        assert_eq!(child.id(), None, "the run returned before reaping");
        assert_eq!(
            child.try_wait().unwrap().unwrap().signal(),
            Some(libc::SIGKILL)
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn oversized_stdout_cannot_be_used_as_a_partial_answer() {
    let (_dir, mut cmd) = fake("i=0\nwhile [ \"$i\" -lt 1000 ]; do printf '8.8.8.1 STREAM fixture.invalid\\n'; i=$((i+1)); done\n");
    let mut child = cmd.spawn().unwrap();
    assert_eq!(
        timeout(DEADLINE, run(&mut child, pending())).await.unwrap(),
        None
    );
    assert_eq!(child.id(), None);
}
