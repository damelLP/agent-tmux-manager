//! One detached server per layout test. Only the thread in `with_server` can reach its socket.

use super::{run, Tmux};
use std::cell::RefCell;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

thread_local! {
    static SOCKET: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

pub(super) fn bind(tmux: &mut Command) -> Result<(), String> {
    let socket = SOCKET
        .with_borrow(Clone::clone)
        .ok_or("no private tmux server set for this test")?;
    // Also applies to new-session: no login config, ATM settings or outer TMUX reach the server.
    tmux.arg("-S")
        .arg(&socket)
        .env_clear()
        .env(
            "HOME",
            socket.parent().ok_or("test socket needs a directory")?,
        )
        // The chat runs inside tmux, which treats a client with TMUX set as UTF-8. The fixture clears TMUX,
        // so use a UTF-8 locale to reproduce the chat's client behavior.
        .env("LC_ALL", "C.UTF-8")
        .env("SHELL", "/bin/sh")
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into()),
        );
    Ok(())
}

pub fn ask(args: &[&str]) -> String {
    run(args).unwrap_or_else(|why| panic!("private tmux: {why}"))
}

struct Server(tempfile::TempDir);

impl Drop for Server {
    fn drop(&mut self) {
        let killed = run(&["kill-server"]);
        SOCKET.take();
        if !std::thread::panicking() {
            killed.expect("stop private tmux");
        }
    }
}

pub fn with_server(columns: u16, rows: u16, test: impl FnOnce(&Path, &Tmux)) {
    // Keep the Unix socket short even if the test runner has a long TMPDIR.
    let dir = tempfile::Builder::new()
        .prefix("atm-layout-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    SOCKET.with_borrow_mut(|socket| {
        assert!(socket.is_none(), "a server is already bound on this thread");
        *socket = Some(dir.path().join("t.sock"));
    });
    // The guard never leaves this thread and outlives every tmux call, even on panic in setup.
    let server = Server(dir);
    let pane = ask(&[
        "-f",
        "/dev/null",
        "new-session",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-x",
        &columns.to_string(),
        "-y",
        &rows.to_string(),
        "exec cat",
    ]);
    test(server.0.path(), &Tmux { pane });
}

#[test]
fn a_panic_unbinds_the_thread_and_removes_the_server_directory() {
    // Carry the directory out with the panic so a panic during setup can't satisfy the test.
    let panic = std::panic::catch_unwind(|| {
        with_server(80, 24, |dir, _| std::panic::panic_any(dir.to_path_buf()));
    })
    .unwrap_err();
    let dir = panic
        .downcast::<PathBuf>()
        .expect("panic from the test body");
    let t = Tmux { pane: "%0".into() };
    assert_eq!(
        t.panes(),
        Err("no private tmux server set for this test".into())
    );
    assert!(!dir.try_exists().unwrap(), "{} still exists", dir.display());
}
