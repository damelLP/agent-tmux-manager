//! Snapshot the mounts and ordering for an ordinary seat's box.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use atm_core::paths::Paths;
use atm_sandbox::{prepare, HarnessKind, SandboxConfig, SandboxSpec, SeatMounts};
use std::fs;
use std::path::Path;

#[test]
fn an_offline_seat_with_grants_and_logins_masks_state_in_bwrap_argv() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(fixture.path()).unwrap();
    // Login roots cannot be under /tmp, even if the fake home is there.
    let accounts = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let accounts_root = fs::canonicalize(accounts.path()).unwrap();
    let home = root.join("home");
    let state = home.join(".local/state/atm-core");
    let seat = state.join("seats/reviewer");
    let work = home.join("work");
    let read = home.join("docs");
    let write = home.join("reports");
    let atm = home.join(".cargo/bin/atm");
    let logins = [accounts_root.join("selected"), accounts_root.join("hidden")];
    for dir in [
        work.join(".git"),
        read.clone(),
        write.clone(),
        state.join("run"),
        seat.join("notes"),
        seat.join("skills"),
        logins[0].join("agent"),
        logins[1].clone(),
        atm.parent().unwrap().to_owned(),
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(&atm, "#!/bin/sh\n").unwrap();
    let prepared = prepare(&SandboxSpec {
        bwrap_program: "/usr/bin/bwrap".into(),
        host_home: home,
        paths: Paths::at(&state),
        state_run: state.join("run"),
        scratch_dir: state.join("agents/reviewer/scratch"),
        image_inbox: None,
        atm_bin: atm,
        harness: HarnessKind::Pi,
        harness_bin: "/bin/sh".into(),
        dir: work,
        wrapper: vec!["/bin/sh".into(), "-c".into()],
        harness_argv: vec!["true".into()],
        manage: false,
        config: SandboxConfig {
            ro: vec![read],
            rw: vec![write],
            logins: Some(logins.to_vec()),
            offline: true,
            env: [("SEAT_FIXTURE".into(), "value".into())].into(),
            ..Default::default()
        },
        known_logins: Vec::new(),
        login_masks: Vec::new(),
        agent: None,
        seat: Some(SeatMounts {
            rw_paths: vec![seat.join("notes"), seat.join("skills")],
            mask_harness_personal: true,
            ..Default::default()
        }),
    })
    .unwrap();

    let actual = snapshot(&prepared.argv, &root, &accounts_root);
    // The state mask must precede the run and seat mounts; its read-only remount follows them.
    assert_eq!(actual, include_str!("fixtures/offline-seat.argv"));
}

fn snapshot(argv: &[String], root: &Path, accounts: &Path) -> String {
    let mut words = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        // The host-dependent resolver bind is covered with a sealed fixture in bwrap.rs.
        if i >= 2
            && argv[i - 2..i] == ["--tmpfs", "/run"]
            && argv[i] == "--ro-bind-fd"
            && argv
                .get(i + 2)
                .is_some_and(|dst| Path::new(dst).starts_with("/run"))
        {
            i += 3;
            continue;
        }
        if argv[i] == "--setenv"
            && matches!(argv[i + 1].as_str(), "LANG" | "TERM" | "USER" | "SHELL")
        {
            // The only entries taken verbatim (and sometimes omitted) from the host environment.
            i += 3;
            continue;
        }
        let word = match i.checked_sub(1).map(|prev| argv[prev].as_str()) {
            Some("--bind-fd" | "--ro-bind-fd") => {
                fs::read_link(format!("/proc/self/fd/{}", argv[i]))
                    .unwrap()
                    .into_os_string()
                    .into_string()
                    .unwrap()
            }
            Some("--ro-bind-data") => "<data-pipe>".into(),
            _ => argv[i].clone(),
        };
        words.push(
            word.replace(root.to_str().unwrap(), "<fixture>")
                .replace(accounts.to_str().unwrap(), "<accounts>"),
        );
        i += 1;
    }
    words.push(String::new());
    words.join("\n")
}
