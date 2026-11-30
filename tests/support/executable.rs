//! Only a child opens executable fixtures for writing. A sibling libtest
//! fork can inherit the parent's open files even when they are close-on-exec.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::process::{Child, Command};

pub(crate) fn write(path: &Path, body: &str, mode: u32) {
    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            "umask 077; printf '%s' \"$1\" > \"$2\"",
            "fixture-writer",
            body,
        ])
        .arg(path);
    run_writer(command, path);
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .expect("set executable fixture permissions");
}

#[allow(dead_code)] // Most test targets importing this module only write scripts.
pub(crate) fn copy(source: impl AsRef<Path>, path: &Path) {
    let mut command = Command::new("/bin/cp");
    command.args(["-p", "--"]).arg(source.as_ref()).arg(path);
    run_writer(command, path);
}

fn run_writer(mut command: Command, path: &Path) {
    command
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true);
    // The callers include async tests on a current-thread runtime.
    let status = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut child = command.spawn().expect("start executable fixture writer");
                wait_for_writer(&mut child, Duration::from_secs(60)).await
            })
    })
    .join()
    .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    assert!(
        status.success(),
        "prepare executable {}: {status}",
        path.display()
    );
}

pub(crate) async fn wait_for_writer(child: &mut Child, guard: Duration) -> ExitStatus {
    let status = tokio::time::timeout(guard, child.wait()).await;
    if !matches!(&status, Ok(Ok(_))) {
        // kill().await also waits: reap before unwinding drops this runtime.
        child.kill().await.expect("kill and reap fixture writer");
    }
    status
        .expect("fixture writer timed out")
        .expect("fixture writer wait failed")
}
