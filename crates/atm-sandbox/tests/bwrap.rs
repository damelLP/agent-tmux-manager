//! `bwrap` argv order and real `/usr/bin/bwrap` namespace tests.
//! Captured: bubblewrap 0.13.1, git 2.56.1, Linux 7.3, 2026-12-02.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use atm_core::{id::SeatName, paths::Paths};
use atm_sandbox::{
    prepare, prepare_check, resolve, CheckSpec, HarnessKind, PreparedSandbox, SandboxConfig,
    SandboxError, SandboxSpec, SeatMounts,
};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const SH: &str = "/usr/bin/sh";

/// A fake host: `home` (with `~/.claude`), `<state>/run`, and an `atm` binary, all inside one temp folder.
struct Host {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    atm: PathBuf,
}

impl Host {
    fn new() -> Host {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let home = root.join("home");
        let state = root.join("state");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(state.join("run")).unwrap();
        let atm = root.join("bin/atm");
        fs::create_dir_all(atm.parent().unwrap()).unwrap();
        fs::write(&atm, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&atm, fs::Permissions::from_mode(0o755)).unwrap();
        Host {
            _tmp: tmp,
            root,
            home,
            state,
            atm,
        }
    }

    fn sock(&self) -> PathBuf {
        self.state.join("run/atmd.sock")
    }

    fn spec(&self, dir: &Path, script: &str, config: SandboxConfig) -> SandboxSpec {
        SandboxSpec {
            bwrap_program: "/usr/bin/bwrap".into(),
            host_home: self.home.clone(),
            paths: Paths::at(&self.state),
            state_run: self.state.join("run"),
            scratch_dir: self.state.join("agents/a/scratch"),
            image_inbox: None,
            atm_bin: self.atm.clone(),
            harness: HarnessKind::Claude,
            harness_bin: SH.into(),
            dir: dir.to_path_buf(),
            wrapper: Vec::new(),
            harness_argv: vec![SH.into(), "-c".into(), script.into()],
            manage: false,
            config,
            known_logins: Vec::new(),
            login_masks: Vec::new(),
            agent: None,
            seat: None,
        }
    }

    /// A folder under home for the box to work in.
    fn work(&self, name: &str) -> PathBuf {
        let dir = self.home.join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}

#[test]
fn resolved_default_login_is_the_one_mounted() {
    let host = Host::new();
    let spec = host.spec(
        &host.work("repo"),
        "test \"$CLAUDE_CONFIG_DIR\" = \"$HOME/.claude\" && test -f \"$CLAUDE_CONFIG_DIR/settings.json\"",
        SandboxConfig::default(),
    );
    let resolved = resolve(&spec).unwrap();
    assert_eq!(resolved.grants().custom_auth_dir, None);
    let login = host.home.join(".claude");
    assert_eq!(resolved.grants().active_login.as_ref(), Some(&login));
    let prepared = resolved.prepare().unwrap();
    assert_eq!(prepared.grants.active_login, Some(login));
    assert_ok(&run_boxed(&prepared));
}

#[test]
fn ro_and_rw_grants_refuse_a_sensitive_folders_resolved_target() {
    let host = Host::new();
    let repo = host.work("repo");
    let ssh = host.work("dotfiles/ssh");
    let project = host.work("project");
    symlink(&ssh, host.home.join(".ssh")).unwrap();

    for config in [
        SandboxConfig {
            ro: vec![ssh.clone()],
            ..SandboxConfig::default()
        },
        SandboxConfig {
            rw: vec![ssh.clone()],
            ..SandboxConfig::default()
        },
    ] {
        let spec = host.spec(&repo, "", config);
        assert!(
            matches!(resolve(&spec), Err(SandboxError::ForbiddenPath { path, why })
            if path == ssh && why.contains("sensitive folder ~/.ssh"))
        );
    }
    let config = SandboxConfig {
        ro: vec![project.clone()],
        rw: vec![project],
        ..SandboxConfig::default()
    };
    assert!(resolve(&host.spec(&repo, "", config)).is_ok());
}

#[test]
fn default_login_missing_at_resolve_cannot_be_added_during_prepare() {
    let host = Host::new();
    let login = host.home.join(".claude");
    fs::remove_dir(&login).unwrap();
    let spec = host.spec(&host.work("repo"), "", SandboxConfig::default());
    let resolved = resolve(&spec).unwrap();
    fs::create_dir(&login).unwrap();
    assert!(matches!(
        resolved.prepare(),
        Err(SandboxError::ForbiddenPath { path, why })
            if path == login && why == "auth_dir changed while the start was being checked"
    ));
    assert_eq!(fs::read_dir(login).unwrap().count(), 0);
    assert!(!spec.scratch_dir.exists());
}

#[test]
fn agent_refuses_state_over_required_mounts_and_a_redirected_run() {
    let host = Host::new();
    let mut spec = host.spec(&host.work("repo"), "", SandboxConfig::default());
    for (root, reason) in [
        (PathBuf::from("/"), "covers the home folder"),
        (host.root.clone(), "covers the home folder"),
        (
            PathBuf::from("/var/tmp"),
            "overlaps the box's required filesystem",
        ),
        (host.home.join(".claude"), "overlaps a harness mount"),
    ] {
        spec.paths = Paths::at(&root);
        spec.state_run = spec.paths.run();
        if root.starts_with(&host.root) {
            fs::create_dir_all(&spec.state_run).unwrap();
        }
        assert_eq!(
            prepare(&spec).err().unwrap().to_string(),
            format!("cannot box an agent: atm state {reason}")
        );
        assert!(!spec.scratch_dir.exists());
    }
    spec.paths = Paths::at(&host.state);
    spec.state_run = host.state.join("run");
    fs::remove_dir(&spec.state_run).unwrap();
    symlink(&host.state, &spec.state_run).unwrap();
    assert_eq!(
        prepare(&spec).err().unwrap().to_string(),
        "cannot box an agent: atm state run folder must be a real directory inside state"
    );
    assert!(!spec.scratch_dir.exists());

    spec.paths = Paths::at(host.state.join("long".repeat(25)));
    spec.state_run = spec.paths.run();
    fs::create_dir_all(&spec.state_run).unwrap();
    assert_eq!(
        prepare(&spec).err().unwrap().to_string(),
        "cannot box an agent: atm state socket path is too long inside the box"
    );
}

#[test]
fn prepare_does_not_widen_a_writable_workspace_to_its_package_parent() {
    let host = Host::new();
    let work = host.work("install/node_modules/tool");
    let tool = work.join("tool");
    fs::write(&tool, format!("#!{SH}\n")).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    let mut spec = host.spec(&work, "", SandboxConfig::default());
    spec.harness_bin = tool;
    let package = host.home.join("install");
    assert!(matches!(prepare(&spec),
        Err(SandboxError::ForbiddenPath { path, why })
            if path == package && why.contains("outside its writable grants")));
    assert!(!spec.scratch_dir.exists());

    spec.config.rw.push(package);
    assert!(prepare(&spec).is_ok());
}

#[test]
fn prepare_requires_a_regular_file_for_a_host_config_mount() {
    let host = Host::new();
    let config = host.home.join(".gitconfig");
    fs::create_dir(&config).unwrap();
    let spec = host.spec(&host.work("project"), "", SandboxConfig::default());
    assert!(matches!(prepare(&spec),
        Err(SandboxError::ForbiddenPath { path, why })
            if path == config && why.contains("not a regular file")));
}

#[test]
fn prepare_requires_write_access_to_a_config_reached_through_a_writable_link() {
    let host = Host::new();
    let work = host.work("project");
    let config_dir = host.work("config-fixture");
    let config = config_dir.join("settings");
    fs::write(&config, "# test config\n").unwrap();
    let project_config = work.join("settings");
    symlink(&config, &project_config).unwrap();
    symlink(&project_config, host.home.join(".gitconfig")).unwrap();
    // The fixture is already readable. What must be refused is the extra bind selected by a mutable path.
    let mut spec = host.spec(
        &work,
        "",
        SandboxConfig {
            ro: vec![config_dir.clone()],
            ..SandboxConfig::default()
        },
    );
    assert!(matches!(prepare(&spec),
        Err(SandboxError::ForbiddenPath { path, why })
            if path == config && why.contains("outside its writable grants")));
    assert!(!spec.scratch_dir.exists());

    spec.config.ro.clear();
    spec.config.rw.push(config_dir);
    assert!(prepare(&spec).is_ok());
}

#[test]
fn prepare_carries_writable_launch_provenance_into_the_interpreter_check() {
    let host = Host::new();
    let work = host.work("project");
    let venv = host.work("tool-fixture");
    let runtime = host.work("runtime-fixture");
    let bin = venv.join("bin");
    let python = runtime.join("bin/python3.12");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(python.parent().unwrap()).unwrap();
    fs::create_dir_all(runtime.join("lib/python3.12")).unwrap();
    fs::copy(SH, &python).unwrap();
    fs::write(
        venv.join("pyvenv.cfg"),
        "include-system-site-packages = false\n",
    )
    .unwrap();
    symlink(&python, bin.join("python")).unwrap();
    let tool = bin.join("tool");
    fs::write(&tool, format!("#!{}/python\n", bin.display())).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    let entry = work.join("tool");
    symlink(&tool, &entry).unwrap();
    // Both installations are already readable. Only the outer launch link is writable, so
    // the interpreter check must inherit that fact rather than rediscovering it in bin/python.
    let mut spec = host.spec(
        &work,
        "",
        SandboxConfig {
            ro: vec![venv, runtime.clone()],
            ..SandboxConfig::default()
        },
    );
    spec.harness_bin = entry;
    assert!(matches!(prepare(&spec),
        Err(SandboxError::ForbiddenPath { path, why })
            if path == runtime && why.contains("outside its writable grants")));
    assert!(!spec.scratch_dir.exists());
}

#[test]
fn home_relative_wrapper_is_mounted_and_executed_by_its_expanded_path() {
    let host = Host::new();
    let wrapper = host.work("bin").join("wrapper");
    fs::write(&wrapper, "#!/bin/sh\n").unwrap();
    let mut spec = host.spec(&host.work("repo"), "", SandboxConfig::default());
    spec.wrapper = vec!["~/bin/wrapper".into(), "~/literal-arg".into()];
    let prepared = prepare(&spec).unwrap();
    let path = wrapper.to_str().unwrap();
    let bin = wrapper.parent().unwrap();
    assert_eq!(pos(&prepared.argv, mount("--ro-bind-fd", bin)).len(), 1);
    assert!(prepared
        .argv
        .windows(3)
        .any(|a| a == ["--", path, "~/literal-arg"]));
}

#[test]
fn real_boxes_restore_only_the_resolver_file() {
    const CASE: &str = "ATM_TEST_RESOLVER_CASE";
    if let Ok(case) = std::env::var(CASE) {
        check_resolver_fixture(&case);
        return;
    }

    let probe = Command::new("/usr/bin/bwrap")
        .args([
            "--die-with-parent",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--",
            "/usr/bin/bwrap",
            "--die-with-parent",
            "--unshare-pid",
            "--unshare-ipc",
            "--ro-bind",
            "/",
            "/",
            "--",
            "/usr/bin/true",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&probe.stderr);
    if !probe.status.success()
        && (stderr.contains("No permissions to create a new namespace")
            || stderr.contains("Creating new namespace failed: Operation not permitted"))
    {
        writeln!(
            std::io::stderr().lock(),
            "skipped resolver fixture: nested bubblewrap namespaces are unavailable: {stderr}"
        )
        .unwrap();
        return;
    }
    assert_ok(&probe);

    let exe = std::env::current_exe().unwrap();
    for (case, entry, next) in [
        ("absolute", "/run/resolver/config", None),
        ("relative", "../run/resolver/config", None),
        ("chained", "hop", Some(("etc/hop", "/run/resolver/hop"))),
        ("backtrack", "/run/dir-alias/../resolver/config", None),
        (
            "directory",
            "run-alias/dir-alias/config",
            Some(("etc/run-alias", "/run")),
        ),
        (
            "outside",
            "/run/resolver/outside",
            Some(("run/resolver/outside", "/etc/upstream")),
        ),
        (
            "state",
            "/run/resolver/state",
            Some(("run/resolver/state", "/etc/atm-state/private")),
        ),
        ("dangling", "/run/resolver/missing", None),
        ("socket", "/run/resolver/private.sock", None),
        ("regular", "", None),
    ] {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        let etc = root.join("etc");
        let run = root.join("run");
        let paths = Paths::at(etc.join("atm-state"));
        let seat = "checker".parse().unwrap();
        for dir in [
            paths.run(),
            paths.seat_notes(&seat),
            paths.seat_skills(&seat),
            run.join("resolver"),
            root.join("home/work"),
            root.join("home/.claude"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        let config = b"nameserver 192.0.2.53\n";
        fs::write(run.join("resolver/config"), config).unwrap();
        fs::write(etc.join("upstream"), config).unwrap();
        fs::write(paths.root.join("private"), b"private state\n").unwrap();
        fs::write(run.join("resolver/private"), b"sibling\n").unwrap();
        fs::write(run.join("unrelated"), b"unrelated\n").unwrap();
        symlink("resolver", run.join("dir-alias")).unwrap();
        symlink("config", run.join("resolver/hop")).unwrap();
        let _socket = UnixListener::bind(run.join("resolver/private.sock")).unwrap();
        if let Some((path, target)) = next {
            symlink(target, root.join(path)).unwrap();
        }
        if case == "regular" {
            fs::write(etc.join("resolv.conf"), config).unwrap();
        } else {
            symlink(entry, etc.join("resolv.conf")).unwrap();
        }

        // The nested test sees only these fixtures at /etc and /run. In particular it
        // cannot depend on the host's DNS configuration or touch its resolver files.
        let out = Command::new("/usr/bin/bwrap")
            .args([
                "--die-with-parent",
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--bind",
            ])
            .arg(root)
            .arg(root)
            .arg("--bind")
            .arg(&etc)
            .arg("/etc")
            .arg("--ro-bind")
            .arg(&run)
            .arg("/run")
            .arg("--chdir")
            .arg(root)
            .arg("--")
            .arg(&exe)
            .args([
                "--exact",
                "real_boxes_restore_only_the_resolver_file",
                "--nocapture",
            ])
            .env(CASE, case)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "resolver case {case}:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

fn check_resolver_fixture(case: &str) {
    let root = std::env::current_dir().unwrap();
    let identity = |path: &Path| {
        let meta = fs::metadata(path).unwrap();
        (meta.dev(), meta.ino())
    };
    assert_eq!(identity(Path::new("/etc")), identity(&root.join("etc")));
    assert_eq!(identity(Path::new("/run")), identity(&root.join("run")));
    let home = root.join("home");
    let paths = Paths::at("/etc/atm-state");
    let sees_resolver = !matches!(case, "backtrack" | "dangling" | "socket" | "state");
    let resolver_check = if sees_resolver {
        r#"test "$(cat /etc/resolv.conf)" = 'nameserver 192.0.2.53';
        if (printf bad > /etc/resolv.conf) 2>/dev/null; then exit 21; fi;"#
    } else {
        "test ! -e /etc/resolv.conf;"
    };
    let run_entries = match case {
        "absolute" | "relative" | "chained" | "outside" => "resolver",
        "directory" => "dir-alias",
        _ => "",
    };
    let command = format!(
        r#"set -eu
        {resolver_check}
        test "$(ls -A /run)" = '{run_entries}'
        if test -d /run/resolver; then
            test "$(ls -A /run/resolver)" = "$(basename "$(readlink -f /etc/resolv.conf)")"
        fi
        if test -d /run/dir-alias; then test "$(ls -A /run/dir-alias)" = config; fi
        test ! -e /etc/atm-state/private
        printf 'ok\n'"#
    );
    let check = CheckSpec {
        bwrap_program: "/usr/bin/bwrap".into(),
        host_home: home.clone(),
        paths: paths.clone(),
        atm_bin: "/usr/bin/true".into(),
        dir: home.join("work"),
        seat: "checker".parse().unwrap(),
        known_logins: Vec::new(),
        config: SandboxConfig::default(),
        command,
    };
    let agent = SandboxSpec {
        bwrap_program: check.bwrap_program.clone(),
        host_home: home,
        paths: paths.clone(),
        state_run: paths.run(),
        scratch_dir: root.join("scratch"),
        image_inbox: None,
        atm_bin: check.atm_bin.clone(),
        harness: HarnessKind::Claude,
        harness_bin: SH.into(),
        dir: check.dir.clone(),
        wrapper: Vec::new(),
        harness_argv: vec![SH.into(), "-c".into(), check.command.clone()],
        manage: false,
        config: SandboxConfig::default(),
        known_logins: Vec::new(),
        login_masks: Vec::new(),
        agent: None,
        seat: None,
    };
    for prepared in [prepare(&agent).unwrap(), prepare_check(&check).unwrap()] {
        let out = run_boxed(&prepared);
        assert_ok(&out);
        assert_eq!(out.stdout, b"ok\n");
    }
}

fn run_boxed(prepared: &PreparedSandbox) -> Output {
    let mut command = Command::new(&prepared.argv[0]);
    command.args(&prepared.argv[1..]).stdin(Stdio::null());
    keep_fds(&mut command, prepared);
    command.output().unwrap()
}

/// Like the launcher, lets `bwrap` inherit only stdio and the descriptors it mounts.
fn keep_fds(command: &mut Command, prepared: &PreparedSandbox) {
    let fds: Vec<i32> = prepared.fds.iter().map(|fd| fd.as_raw_fd()).collect();
    // SAFETY: the closure runs in the child before exec. These calls only change descriptor flags.
    unsafe {
        command.pre_exec(move || {
            if libc::close_range(
                3,
                libc::c_uint::MAX,
                libc::CLOSE_RANGE_CLOEXEC as libc::c_int,
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            for &fd in &fds {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        })
    };
}

fn assert_ok(out: &Output) {
    assert!(
        out.status.success(),
        "boxed run failed ({}):\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args(["-c", "user.name=Host", "-c", "user.email=host@x"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn repo_with_worktree(repo: &Path, wt: &Path) {
    fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-q"]);
    git(repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    git(
        repo,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "wt"],
    );
}

fn pos(argv: &[String], pred: impl Fn(&[String]) -> bool) -> Vec<usize> {
    (0..argv.len()).filter(|&i| pred(&argv[i..])).collect()
}

fn mount(flag: &str, path: &Path) -> impl Fn(&[String]) -> bool {
    let (flag, path) = (flag.to_owned(), path.to_str().unwrap().to_owned());
    move |w: &[String]| w.len() >= 3 && w[0] == flag && w[2] == path
}

#[test]
fn argv_puts_git_and_harness_ro_locks_after_all_rw_binds() {
    let host = Host::new();
    // A plain repo as `dir` and a linked worktree as an extra `rw` grant.
    let dir = host.work("proj");
    git(&dir, &["init", "-q"]);
    let repo = host.work("repo");
    let wt = host.home.join("wt");
    repo_with_worktree(&repo, &wt);
    // ~/.cargo/bin holds an `atm` other than the box's beside rustup's proxies.
    let cargo_bin = host.home.join(".cargo/bin");
    fs::create_dir_all(&cargo_bin).unwrap();
    for tool in ["atm", "cargo"] {
        fs::write(cargo_bin.join(tool), "").unwrap();
    }

    let config = SandboxConfig {
        rw: vec![wt.clone()],
        git: Some("Bot <b@x>".into()),
        ..SandboxConfig::default()
    };
    let prepared = prepare(&host.spec(&dir, "true", config)).unwrap();
    let argv = &prepared.argv;

    // Only the box's own claude project folder is bound again after the locks (then its memory locked on top).
    let projects = host.home.join(".claude/projects");
    let reopened = |w: &[String]| Path::new(&w[2]).starts_with(&projects);
    let binds = pos(argv, |w| w[0] == "--bind-fd" && !reopened(w));
    let last_bind = *binds.last().unwrap();
    assert!(
        last_bind > pos(argv, |w| w[0] == "--bind")[0],
        "scratch first"
    );
    let own = pos(argv, |w| w[0] == "--bind-fd" && reopened(w));
    assert_eq!(own.len(), 1, "{argv:?}");
    let own_dir = PathBuf::from(&argv[own[0] + 2]);
    assert!(pos(argv, mount("--ro-bind-fd", &projects))[0] < own[0]);
    assert!(pos(argv, mount("--ro-bind-fd", &own_dir.join("memory")))[0] > own[0]);
    let common = repo.join(".git");
    let locks = [
        dir.join(".git/hooks"),
        dir.join(".git/config"),
        wt.join(".git"),
        common.join("hooks"),
        common.join("config"),
        host.home.join(".claude/settings.json"),
        host.home.join(".claude/hooks"),
    ];
    for lock in &locks {
        let at = pos(argv, mount("--ro-bind-fd", lock));
        assert_eq!(at.len(), 1, "{} locked once in {argv:?}", lock.display());
        assert!(
            at[0] > last_bind,
            "{} locked before a --bind",
            lock.display()
        );
    }
    // Writable mounts shallowest first, with `dir/.git` pinned onto itself above its locks.
    for path in [&dir, &wt, &common, &dir.join(".git")] {
        assert_eq!(
            pos(argv, mount("--bind-fd", path)).len(),
            1,
            "{}",
            path.display()
        );
    }
    let depths: Vec<usize> = binds
        .iter()
        .map(|&i| Path::new(&argv[i + 2]).components().count())
        .collect();
    assert!(depths.windows(2).all(|d| d[0] <= d[1]), "{argv:?}");

    // Everything is mounted before --chdir; the command follows `--`.
    let chdir = pos(argv, |w| w[0] == "--chdir")[0];
    assert!(chdir > *pos(argv, |w| w[0].starts_with("--ro-bind")).last().unwrap());
    // Each mount by descriptor names its own, open, descriptor.
    let named: Vec<String> = pos(argv, |w| w[0].ends_with("-fd"))
        .into_iter()
        .map(|i| argv[i + 1].clone())
        .collect();
    let open: Vec<String> = prepared
        .fds
        .iter()
        .map(|fd| fd.as_raw_fd().to_string())
        .collect();
    assert_eq!(named, open);
    assert_eq!(argv[chdir + 1], dir.to_str().unwrap());
    let dashes = pos(argv, |w| w[0] == "--")[0];
    assert_eq!(&argv[dashes + 1..], [SH, "-c", "true"]);

    // rustup's cargo proxy is mounted; that other atm, and ~/.cargo/bin on PATH, are not.
    assert_eq!(
        pos(argv, mount("--ro-bind-fd", &cargo_bin.join("cargo"))).len(),
        1
    );
    assert!(!argv.iter().any(|w| w.ends_with(".cargo/bin/atm")));
    let path_at = pos(argv, |w| {
        w.len() >= 3 && w[0] == "--setenv" && w[1] == "PATH"
    })[0];
    assert!(
        !argv[path_at + 2].contains(".cargo/bin"),
        "{}",
        argv[path_at + 2]
    );
    assert!(argv[path_at + 2].starts_with(host.atm.parent().unwrap().to_str().unwrap()));

    assert_eq!(prepared.dir, dir);
    assert_eq!(prepared.grants.writable, vec![dir.clone(), wt, common]);
    assert_eq!(prepared.grants.harness, Some(HarnessKind::Claude));
    assert!(!prepared.grants.has_wrapper && !prepared.grants.offline);
}

#[test]
fn real_bwrap_hides_home_and_agents_but_reaches_run_socket() {
    let host = Host::new();
    fs::create_dir_all(host.home.join(".ssh")).unwrap();
    fs::write(host.home.join(".ssh/secret"), "key").unwrap();
    let agent = host.state.join("agents/a");
    fs::create_dir_all(&agent).unwrap();
    let mkfifo = Command::new("mkfifo")
        .arg(agent.join("in"))
        .status()
        .unwrap();
    assert!(mkfifo.success());
    let listener = UnixListener::bind(host.sock()).unwrap();

    let dir = host.work("proj");
    let script = format!(
        r#"[ ! -e "$HOME/.ssh" ] && [ ! -e '{agents}' ] && [ ! -e '{agents}/a/in' ] && [ -d /var/tmp/tmp ] &&
python3 -c 'import socket; s = socket.socket(socket.AF_UNIX); s.connect("{sock}"); s.sendall(b"hi")'"#,
        agents = host.state.join("agents").display(),
        sock = host.sock().display(),
    );
    let prepared = prepare(&host.spec(&dir, &script, SandboxConfig::default())).unwrap();
    assert_ok(&run_boxed(&prepared));

    listener.set_nonblocking(true).unwrap();
    listener
        .accept()
        .expect("boxed client connected to atmd.sock");
}

#[test]
fn real_check_box_hides_default_state() {
    check_box(false);
}

#[test]
fn real_check_box_hides_external_state() {
    check_box(true);
}

fn check_box(external: bool) {
    let host = Host::new();
    // Outside /tmp, /var/tmp (the box's scratch mount) and the fake home, so the root bind
    // would expose these without masks. Keep it at the target dir root with short names so
    // `<state>/run/atmd.sock` stays under Linux's 108-byte Unix socket limit in deep worktrees.
    let target_root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .parent()
        .unwrap_or_else(|| Path::new(env!("CARGO_TARGET_TMPDIR")));
    let outside = tempfile::Builder::new()
        .prefix("b")
        .rand_bytes(5)
        .tempdir_in(target_root)
        .unwrap();
    let outside_canonical = fs::canonicalize(outside.path()).unwrap();
    assert!(
        !outside_canonical.starts_with(&host.home)
            && !["/tmp", "/var/tmp", "/run", "/dev", "/proc"]
                .iter()
                .any(|root| outside_canonical.starts_with(root)),
        "external fixture must be outside HOME and the box's standard masks: {outside_canonical:?}"
    );
    let state = if external {
        outside.path().join("s")
    } else {
        host.home.join(".local/state/atm-core")
    };
    let configured_state = if external {
        let alias = outside.path().join("alias");
        symlink(&state, &alias).unwrap();
        alias
    } else {
        state.clone()
    };
    let paths = Paths::at(&state);
    let name: SeatName = "checker".parse().unwrap();
    let notes = paths.seat_notes(&name);
    let skills = paths.seat_skills(&name);
    let project = host.work("project");
    let readable = host.work("readable");
    let writable = host.work("writable");
    let ungranted = host.work("ungranted");
    let accounts = outside.path().join("accounts");
    let logins = [accounts.join("login-a"), accounts.join("login-b")];
    let default_login = accounts.join("default-login");
    let agy_root = accounts.join("agy");
    let other_seat_login = accounts.join("other-seat-login");
    // Freehand's default login, kept behind a link as pi's is.
    let own_freehand = accounts.join("own-freehand");
    for dir in [
        &notes,
        &skills,
        &paths.run(),
        &default_login,
        &agy_root.join("antigravity-cli"),
        &other_seat_login,
        &own_freehand,
        &logins[0],
        &logins[1],
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    for dir in [
        &ungranted,
        &readable,
        &logins[0],
        &logins[1],
        &default_login,
        &agy_root,
        &other_seat_login,
        &own_freehand,
    ] {
        fs::write(dir.join("fixture"), "fixture\n").unwrap();
    }
    fs::write(paths.seat_config(&name), "private fixture\n").unwrap();
    symlink(&default_login, host.home.join(".pi")).unwrap();
    symlink(&agy_root, host.home.join(".gemini")).unwrap();
    symlink(&own_freehand, host.home.join(".freehand")).unwrap();
    let cargo_bin = host.home.join(".cargo/bin");
    fs::create_dir_all(&cargo_bin).unwrap();
    fs::copy(&host.atm, cargo_bin.join("atm")).unwrap();
    // The usual cargo cache mount must not re-export state at another path.
    symlink(&state, host.home.join(".cargo/git")).unwrap();
    let registry = host.home.join(".cargo/registry");
    fs::create_dir_all(&registry).unwrap();
    fs::write(registry.join("fixture"), "cache\n").unwrap();
    let socket = paths.socket();
    let run = fs::File::open(paths.run()).unwrap();
    let unix = UnixListener::bind(format!("/proc/self/fd/{}/atmd.sock", run.as_raw_fd())).unwrap();
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    // The workspace schedule test exercises the real CLI. Probe the socket directly here.
    let command = format!(
        r#"set -eu
        test "$PWD" = '{project}'
        test "$CHECK_BOX_FIXTURE" = 'from seat'
        test "$(cat "$CARGO_HOME/registry/fixture")" = cache
        test -z "${{ATM_SOCKET+x}}${{CLAUDE_CONFIG_DIR+x}}${{OTEL_RESOURCE_ATTRIBUTES+x}}"
        test "$ATM_CORE_HOME" = '{state}'
        test "$(command -v atm)" = "$HOME/.cargo/bin/atm"
        test -S '{socket}'
        if touch "$ATM_CORE_HOME/run/not-writable" 2>/dev/null; then exit 24; fi;
        test ! -e /var/tmp/cargo-home/git/run/atmd.sock
        test ! -e '{state}/seats/checker/seat.toml'
        for login in '{login_a}' '{login_b}' '{default_login}' '{agy_root}' '{other_seat_login}' \
            '{own_freehand}'; do
            test -z "$(ls -A "$login")"
            if touch "$login/not-writable" 2>/dev/null; then exit 23; fi
        done
        touch '{accounts}/written'
        test ! -e '{ungranted}/fixture'
        test "$(cat '{readable}/fixture')" = fixture
        if (touch '{readable}/not-writable'); then exit 21; fi
        touch '{writable}/written' "$TMPDIR/scratch"
        if read -r line; then exit 22; fi
        printf 'note\n' > '{notes}/written'
        printf 'skill\n' > '{skills}/written'
        python3 - <<'EOF'
import errno, os, socket
scratch = os.statvfs(os.environ['TMPDIR'])
assert scratch.f_blocks * scratch.f_frsize == 256 * 1024 * 1024
# listdir opens (and closes) a transient FD of its own. Only count FDs still open after it returns.
assert not [fd for fd in os.listdir('/proc/self/fd') if int(fd) > 2 and os.path.lexists('/proc/self/fd/' + fd)]
with socket.socket(socket.AF_UNIX) as sock:
    sock.connect(os.path.join(os.environ['ATM_CORE_HOME'], 'run/atmd.sock'))
try:
    socket.create_connection(("127.0.0.1", {port}), timeout=5)
except OSError as err:
    assert err.errno in (errno.ECONNREFUSED, errno.ENETUNREACH, errno.EPERM), err
else:
    raise AssertionError("host network is reachable")
EOF
        printf 'ok\n'"#,
        state = state.display(),
        socket = socket.display(),
        project = project.display(),
        notes = notes.display(),
        skills = skills.display(),
        ungranted = ungranted.display(),
        readable = readable.display(),
        writable = writable.display(),
        accounts = accounts.display(),
        login_a = logins[0].display(),
        login_b = logins[1].display(),
        default_login = default_login.display(),
        agy_root = agy_root.display(),
        other_seat_login = other_seat_login.display(),
        own_freehand = own_freehand.display(),
        port = tcp.local_addr().unwrap().port(),
    );
    let mut spec = CheckSpec {
        bwrap_program: "/usr/bin/bwrap".into(),
        host_home: host.home.clone(),
        paths: Paths::at(configured_state),
        atm_bin: cargo_bin.join("atm"),
        dir: project,
        seat: name,
        known_logins: vec![other_seat_login.clone()],
        config: SandboxConfig {
            logins: Some(logins.to_vec()),
            // These ordinary grants must not restore a login, whether direct or via its parent.
            ro: vec![readable, logins[0].clone(), other_seat_login.clone()],
            rw: vec![writable.clone(), logins[1].clone(), accounts.clone()],
            env: [("CHECK_BOX_FIXTURE".into(), "from seat".into())].into(),
            offline: true,
            ..SandboxConfig::default()
        },
        command,
    };
    if external {
        // Refuse an ordinary grant that would expose the external state through its parent.
        spec.config.rw.push(outside.path().to_path_buf());
        assert_eq!(
            prepare_check(&spec).err().unwrap().to_string(),
            "a configured folder grant cannot be mounted"
        );
        spec.config.rw.pop();
    }
    let work = std::mem::replace(&mut spec.dir, logins[0].clone());
    assert_eq!(
        prepare_check(&spec).err().unwrap().to_string(),
        "the seat's working folder is inside a login"
    );
    spec.dir = work;
    spec.config.git = Some("invalid private Git identity fixture".into());
    assert_eq!(
        prepare_check(&spec).err().unwrap().to_string(),
        "the seat's Git identity is invalid"
    );
    spec.config.git = None;
    spec.config
        .env
        .insert("ATM_CORE_HOME".into(), "private fixture value".into());
    assert_eq!(
        prepare_check(&spec).err().unwrap().to_string(),
        "the seat's environment has a reserved or invalid key"
    );
    spec.config.env.remove("ATM_CORE_HOME");

    let prepared = prepare_check(&spec).unwrap();
    let out = run_boxed(&prepared);
    assert_ok(&out);
    assert_eq!(out.stdout, b"ok\n");
    assert_eq!(fs::read(notes.join("written")).unwrap(), b"note\n");
    assert_eq!(fs::read(skills.join("written")).unwrap(), b"skill\n");
    assert!(writable.join("written").is_file());
    assert!(accounts.join("written").is_file());
    assert!(!prepared.grants.readable.contains(&logins[0]));
    assert!(!prepared.grants.writable.contains(&logins[1]));
    assert!(!prepared.grants.readable.contains(&other_seat_login));
    assert_eq!(prepared.grants.env, spec.config.env);
    assert!(prepared.grants.offline);
    unix.set_nonblocking(true).unwrap();
    unix.accept()
        .expect("the offline check reached the Unix socket");

    // The auth_dir form hides its login too, and an online check retains access to the host
    // network. The same in-box scratch path is empty on this second run.
    spec.config.offline = false;
    spec.config.logins = None;
    spec.config.auth_dir = Some(logins[0].clone());
    spec.command = format!(
        "set -eu; test ! -e \"$TMPDIR/scratch\"; test -z \"$(ls -A '{}')\"; \
         python3 -c 'import socket; socket.create_connection((\"127.0.0.1\", {}), timeout=5).close()'",
        logins[0].display(), tcp.local_addr().unwrap().port()
    );
    let prepared = prepare_check(&spec).unwrap();
    assert!(!prepared.grants.offline);
    assert_ok(&run_boxed(&prepared));
    tcp.set_nonblocking(true).unwrap();
    tcp.accept()
        .expect("the online check reached the fixture listener");

    // The ordinary box is already running when the check writes to its scratch. Nothing is
    // placed in the host run folder or at an external state path for either box to discover.
    spec.command = "set -eu; printf fixture > \"$TMPDIR/only-check\"; touch check.ready; \
        for i in $(seq 1 80); do \
          if test -e check.release; then test \"$(cat \"$TMPDIR/only-check\")\" = fixture; exit; fi; \
          sleep 0.05; \
        done; exit 24".into();
    let check = prepare_check(&spec).unwrap();
    let mut agent = host.spec(
        &spec.dir,
        "set -eu; touch agent.ready; \
        for i in $(seq 1 80); do \
          if test -e check.ready; then \
            test ! -e \"$TMPDIR/only-check\"; \
            test \"$(ls -A \"$ATM_CORE_HOME/run\")\" = atmd.sock; \
            test ! -e \"$ATM_CORE_HOME/checks\"; touch agent.examined; exit; \
          fi; \
          sleep 0.05; \
        done; exit 25",
        SandboxConfig::default(),
    );
    agent.paths = Paths::at(&state);
    agent.state_run = paths.run();
    agent.scratch_dir = state.join("agents/ordinary/scratch");
    let agent = prepare(&agent).unwrap();
    let wait_for = |name: &str| {
        let until = Instant::now() + Duration::from_secs(3);
        while !spec.dir.join(name).exists() {
            assert!(Instant::now() < until, "missing {name}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    std::thread::scope(|threads| {
        let ordinary = threads.spawn(|| run_boxed(&agent));
        wait_for("agent.ready");
        let checked = threads.spawn(|| run_boxed(&check));
        wait_for("agent.examined");
        assert_eq!(fs::read_dir(paths.run()).unwrap().count(), 1);
        assert!(!state.join("checks").exists());
        fs::write(spec.dir.join("check.release"), "").unwrap();
        assert_ok(&ordinary.join().unwrap());
        assert_ok(&checked.join().unwrap());
    });
}

#[test]
fn real_bwrap_allows_worktree_commit_while_blocking_git_hooks_and_config() {
    let host = Host::new();
    let repo = host.work("repo");
    let wt = host.home.join("wt");
    repo_with_worktree(&repo, &wt);
    let config = SandboxConfig {
        git: Some("Bot <b@x>".into()),
        ..SandboxConfig::default()
    };
    let script = format!(
        r#"touch .git-test-ok || exit 10
git commit -q --allow-empty -m boxed || exit 11
for f in '{git}/hooks/pre-commit' '{git}/config' .git; do
  if {{ echo x >> "$f"; }} 2>"$TMPDIR/err"; then echo "wrote $f"; exit 12; fi
  grep -q 'Read-only file system' "$TMPDIR/err" || {{ cat "$TMPDIR/err"; exit 13; }}
done"#,
        git = repo.join(".git").display()
    );
    let prepared = prepare(&host.spec(&wt, &script, config)).unwrap();
    assert_ok(&run_boxed(&prepared));

    assert!(wt.join(".git-test-ok").is_file());
    assert_eq!(
        git(&wt, &["log", "-1", "--format=%an <%ae>|%s"]).trim(),
        "Bot <b@x>|boxed"
    );
    assert!(!repo.join(".git/hooks/pre-commit").exists());
    assert!(!fs::read_to_string(repo.join(".git/config"))
        .unwrap()
        .contains('x'));
}

#[test]
fn real_bwrap_worktree_prune_needs_the_host_but_not_a_stopped_box() {
    let host = Host::new();
    let repo = host.work("repo");
    let wt = host.home.join("wt");
    repo_with_worktree(&repo, &wt);
    git(&repo, &["worktree", "add", "-q", "-b", "live", "live"]);
    fs::remove_dir_all(wt).unwrap();

    let script = r#"set -eu
# Git reports a deletion failure without a nonzero exit status.
LC_ALL=C git worktree prune --verbose --expire now >"$TMPDIR/prune.log" 2>&1
cat "$TMPDIR/prune.log" >&2
grep -Fq 'Read-only file system' "$TMPDIR/prune.log"
test -d .git/worktrees/wt
printf 'ready\n'
read -r unused || :
test ! -e .git/worktrees/wt"#;
    let prepared = prepare(&host.spec(&repo, script, SandboxConfig::default())).unwrap();
    let mut command = Command::new(&prepared.argv[0]);
    command
        .args(&prepared.argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    keep_fds(&mut command, &prepared);
    let mut child = command.spawn().unwrap();
    let mut ready = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    if ready == "ready\n" {
        git(&repo, &["worktree", "prune", "--expire", "now"]);
    }
    // Closing stdin lets the shell check the host deletion and exit.
    drop(child.stdin.take());
    assert_ok(&child.wait_with_output().unwrap());
    assert_eq!(ready, "ready\n");
    assert!(!repo.join(".git/worktrees/wt").exists());
}

/// The rename bypass (chief, 3 Dec): `mv .git .git.old && mkdir -p .git/hooks` would leave the lock on the old name.
#[test]
fn real_bwrap_git_locks_survive_renaming_folders_above_them() {
    let host = Host::new();
    let dir = host.work("proj");
    git(&dir, &["init", "-q"]);
    let repo = host.work("repo");
    let wt = host.home.join("wt");
    repo_with_worktree(&repo, &wt);
    let wt_git = repo.join(".git/worktrees/wt");
    fs::write(wt_git.join("config.worktree"), "").unwrap();

    let config = SandboxConfig {
        rw: vec![wt.clone()],
        ..SandboxConfig::default()
    };
    let script = format!(
        r#"for pair in '.git .git.old' '.git/hooks .git/hooks.old' '{wt}/.git {wt}/.git.old' '{wtgit} {wtgit}.old' '{wts} {wts}.old'; do
  set -- $pair
  if mv "$1" "$2" 2>/dev/null; then echo "renamed $1"; exit 20; fi
done"#,
        wt = wt.display(),
        wtgit = wt_git.display(),
        wts = repo.join(".git/worktrees").display(),
    );
    let prepared = prepare(&host.spec(&dir, &script, config)).unwrap();
    assert_ok(&run_boxed(&prepared));

    assert!(dir.join(".git/hooks").is_dir() && !dir.join(".git.old").exists());
    assert!(wt.join(".git").is_file() && wt_git.join("config.worktree").is_file());
}

#[test]
fn real_bwrap_locks_claude_settings_while_allowing_credentials_refresh() {
    let host = Host::new();
    let claude = host.home.join(".claude");
    fs::write(claude.join(".credentials.json"), "old").unwrap();
    let dir = host.work("proj");
    let script = r#"echo new > "$HOME/.claude/.credentials.json" || exit 10
[ "$CLAUDE_CONFIG_DIR" = "$HOME/.claude" ] || exit 11
for f in "$HOME/.claude/settings.json" "$HOME/.claude/hooks/x.sh"; do
  if { echo x > "$f"; } 2>"$TMPDIR/err"; then echo "wrote $f"; exit 12; fi
  grep -q 'Read-only file system' "$TMPDIR/err" || { cat "$TMPDIR/err"; exit 13; }
done
if mv "$HOME/.claude/hooks" "$HOME/.claude/hooks.old" 2>/dev/null; then exit 14; fi"#;
    let prepared = prepare(&host.spec(&dir, script, SandboxConfig::default())).unwrap();
    assert_ok(&run_boxed(&prepared));

    assert_eq!(
        fs::read_to_string(claude.join(".credentials.json")).unwrap(),
        "new\n"
    );
    assert!(!fs::read_to_string(claude.join("settings.json"))
        .unwrap()
        .contains('x'));
    assert!(!claude.join("hooks/x.sh").exists());
}

/// The default Freehand login is the owner's own `~/.freehand`: a box refreshes the sign-in as Freehand does (a
/// temporary file renamed over it) and keeps its sessions there, and cannot write, replace or move away the
/// settings, the hook script they name, the file an MCP server is handed or the hooks folder. A folder a server is
/// handed and has not made yet is still its to make.
#[test]
fn real_bwrap_locks_freehand_settings_and_hooks_while_allowing_sign_in_refresh() {
    let host = Host::new();
    let freehand = host.home.join(".freehand");
    fs::create_dir_all(freehand.join("bin")).unwrap();
    fs::write(freehand.join("auth.json"), "old").unwrap();
    fs::write(freehand.join("bin/check.sh"), "mine").unwrap();
    fs::create_dir_all(freehand.join("servers")).unwrap();
    fs::write(freehand.join("servers/files.js"), "mine").unwrap();
    let settings = format!(
        r#"{{"hooks":{{"pre_bash":["~/.freehand/bin/check.sh"]}},"mcp_servers":{{"files":{{"command":"node","args":["{servers}/files.js","{servers}/data"]}}}}}}"#,
        servers = freehand.join("servers").display()
    );
    fs::write(freehand.join("config.json"), &settings).unwrap();
    let dir = host.work("proj");
    let script = r#"[ "$FREEHAND_HOME" = "$HOME/.freehand" ] || exit 10
cd "$FREEHAND_HOME" || exit 11
echo new > .auth.json.tmp && mv .auth.json.tmp auth.json || exit 12
mkdir -p sessions/s1 && echo '{}' > sessions/s1/config.json || exit 13
for f in config.json AGENTS.md bin/check.sh servers/files.js hooks/x.sh skills/x commands/x.md; do
  if { echo x > "$f"; } 2>"$TMPDIR/err"; then echo "wrote $f"; exit 14; fi
  grep -q 'Read-only file system' "$TMPDIR/err" || { cat "$TMPDIR/err"; exit 15; }
done
echo '{}' > .config.json.tmp || exit 16
if mv .config.json.tmp config.json 2>/dev/null; then exit 17; fi
for d in hooks bin servers; do
  if mv "$d" "$d.old" 2>/dev/null; then echo "moved $d"; exit 18; fi
done
mkdir servers/data && echo x > servers/data/made || exit 19"#;
    let mut spec = host.spec(&dir, script, SandboxConfig::default());
    spec.harness = HarnessKind::Freehand;
    let prepared = prepare(&spec).unwrap();
    assert_ok(&run_boxed(&prepared));

    let read = |name: &str| fs::read_to_string(freehand.join(name)).unwrap();
    assert_eq!(read("auth.json"), "new\n");
    assert_eq!(read("config.json"), settings);
    assert_eq!(read("bin/check.sh"), "mine");
    assert_eq!(read("servers/files.js"), "mine");
    assert_eq!(read("servers/data/made"), "x\n");
    assert_eq!(read("AGENTS.md"), "", "the placeholder is as atm made it");
    assert!(freehand.join("sessions/s1/config.json").exists());
    assert!(!freehand.join("hooks/x.sh").exists());
}

/// `/proc/<pid>` entries whose command line is exactly `argv` (zombies have an empty one, so they never match).
fn pids_running(argv: &[&str]) -> Vec<String> {
    let want: Vec<u8> = argv
        .iter()
        .flat_map(|a| [a.as_bytes(), b"\0"].concat())
        .collect();
    fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter(|e| fs::read(e.path().join("cmdline")).is_ok_and(|c| c == want))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    done()
}

#[test]
fn real_bwrap_sigkill_parent_kills_setsid_grandchild() {
    let host = Host::new();
    let dir = host.work("proj");
    let secs = format!("30.{}", std::process::id());
    let script = format!("setsid sleep {secs} & wait");
    let prepared = prepare(&host.spec(&dir, &script, SandboxConfig::default())).unwrap();

    let mut helper = Command::new(SH);
    helper
        .args(["-c", r#""$@" & wait"#, "sh"])
        .args(&prepared.argv)
        .stdin(Stdio::null());
    keep_fds(&mut helper, &prepared);
    let mut helper = helper.spawn().unwrap();
    let sleeper = ["sleep", secs.as_str()];
    assert!(
        wait_until(Duration::from_secs(10), || !pids_running(&sleeper)
            .is_empty()),
        "boxed setsid sleep never started"
    );

    helper.kill().unwrap();
    helper.wait().unwrap();
    assert!(
        wait_until(Duration::from_secs(1), || pids_running(&sleeper).is_empty()),
        "setsid grandchild outlived the killed parent: {:?}",
        pids_running(&sleeper)
    );
}

/// Captured: bubblewrap 0.13.1, 2026-12-02 — `--unshare-net` brings up a fresh `lo`, so the host's loopback listener
/// answers `ECONNREFUSED` (not `ENETUNREACH`), and any other address has no route (`ENETUNREACH`).
#[test]
fn real_bwrap_offline_blocks_loopback_tcp_while_keeping_unix_socket() {
    let host = Host::new();
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tcp.local_addr().unwrap().port();
    let unix = UnixListener::bind(host.sock()).unwrap();
    let dir = host.work("proj");
    let probe = |offline: bool| {
        format!(
            r#"python3 - <<'EOF'
import errno, socket, sys
def tcp(addr):
    try:
        socket.create_connection(addr, timeout=5).close()
        return "connected"
    except OSError as e:
        return errno.errorcode.get(e.errno, repr(e))
loopback = tcp(("127.0.0.1", {port}))
if {offline}:
    if loopback not in ("ECONNREFUSED", "ENETUNREACH", "EPERM"):
        sys.exit("loopback: " + loopback)
    outside = tcp(("192.0.2.1", 9))
    if outside not in ("ENETUNREACH", "EPERM"):
        sys.exit("outside: " + outside)
elif loopback != "connected":
    sys.exit("loopback: " + loopback)
u = socket.socket(socket.AF_UNIX)
u.connect("{sock}")
EOF"#,
            offline = if offline { "True" } else { "False" },
            sock = host.sock().display(),
        )
    };

    let online = prepare(&host.spec(&dir, &probe(false), SandboxConfig::default())).unwrap();
    assert_ok(&run_boxed(&online));
    let offline_config = SandboxConfig {
        offline: true,
        ..SandboxConfig::default()
    };
    let offline = prepare(&host.spec(&dir, &probe(true), offline_config)).unwrap();
    assert!(offline.argv.contains(&"--unshare-net".to_owned()));
    assert!(offline.grants.offline);
    assert_ok(&run_boxed(&offline));

    unix.set_nonblocking(true).unwrap();
    for _ in 0..2 {
        unix.accept().expect("both boxed runs reached atmd.sock");
    }
    match unix.accept() {
        Err(e) if e.kind() == ErrorKind::WouldBlock => {}
        other => panic!("unexpected extra connection: {other:?}"),
    }
}

#[test]
fn scratch_is_recreated_clean_and_cleaned_up() {
    let host = Host::new();
    let dir = host.work("proj");
    let spec = host.spec(&dir, "true", SandboxConfig::default());
    fs::create_dir_all(spec.scratch_dir.join("old")).unwrap();
    prepare(&spec).unwrap();
    let scratch = &spec.scratch_dir;
    assert!(!scratch.join("old").exists());
    for sub in ["tmp", "cargo-home/registry", "cargo-home/git"] {
        assert!(scratch.join(sub).is_dir(), "{sub}");
    }
    assert_eq!(
        fs::metadata(scratch).unwrap().permissions().mode() & 0o777,
        0o700
    );

    atm_sandbox::clean_scratch(scratch).unwrap();
    assert!(!scratch.exists());
    atm_sandbox::clean_scratch(scratch).unwrap();
    assert!(host.root.join("state/agents/a").is_dir());
}

/// A lock wins over any writable grant, even one granted inside the locked folder.
#[test]
fn real_bwrap_lock_holds_under_rw_granted_inside_it() {
    let host = Host::new();
    let dir = host.work("proj");
    git(&dir, &["init", "-q"]);
    let hooks = dir.join(".git/hooks");
    let config = SandboxConfig {
        rw: vec![hooks.clone()],
        ..SandboxConfig::default()
    };
    let script = format!(
        r#"if {{ echo x > '{hooks}/pre-commit'; }} 2>"$TMPDIR/err"; then exit 10; fi
grep -q 'Read-only file system' "$TMPDIR/err" || {{ cat "$TMPDIR/err"; exit 11; }}"#,
        hooks = hooks.display()
    );
    let prepared = prepare(&host.spec(&dir, &script, config)).unwrap();
    assert!(prepared.grants.writable.contains(&hooks));
    assert_ok(&run_boxed(&prepared));
    assert!(!hooks.join("pre-commit").exists());
}

/// Submodule git dirs and a missing-then-placeholder `commondir` cannot be written or renamed away.
#[test]
fn real_bwrap_locks_submodule_git_dirs_and_commondir() {
    let host = Host::new();
    let dir = host.work("proj");
    git(&dir, &["init", "-q"]);
    let sub = dir.join(".git/modules/libs/sub");
    git(&dir, &["init", "-q", "--bare", sub.to_str().unwrap()]);
    let script = format!(
        r#"for f in .git/commondir .git/config.worktree '{sub}/config' '{sub}/hooks/post-checkout' '{sub}/commondir'; do
  if {{ echo /elsewhere >> "$f"; }} 2>/dev/null; then echo "wrote $f"; exit 10; fi
done
for d in .git/modules .git/modules/libs '{sub}'; do
  if mv "$d" "$d.old" 2>/dev/null; then echo "renamed $d"; exit 11; fi
done
git status --short >/dev/null || exit 12"#,
        sub = sub.display()
    );
    let prepared = prepare(&host.spec(&dir, &script, SandboxConfig::default())).unwrap();
    assert_ok(&run_boxed(&prepared));
    assert_eq!(
        fs::read_to_string(dir.join(".git/commondir")).unwrap(),
        ".\n"
    );
    assert!(!sub.join("hooks/post-checkout").exists());
}

#[test]
fn real_bwrap_claude_projects_locked_except_own_project_and_its_memory() {
    let host = Host::new();
    let projects = host.home.join(".claude/projects");
    fs::create_dir_all(projects.join("-other-repo")).unwrap();
    let dir = host.work("proj");
    let own = projects.join(dir.to_str().unwrap().replace(['/', '.', '_'], "-"));
    let script = format!(
        r#"echo t > '{own}/transcript.jsonl' || exit 10
for path in '{projects}/-other-repo/memory' '{projects}/-new-repo' '{own}/memory/MEMORY.md'; do
  if mkdir -p "$path" 2>/dev/null || [ -e "$path" ]; then echo "created $path"; exit 11; fi
done
if mv '{own}' '{own}.old' 2>/dev/null; then exit 12; fi"#,
        own = own.display(),
        projects = projects.display(),
    );
    let prepared = prepare(&host.spec(&dir, &script, SandboxConfig::default())).unwrap();
    assert_ok(&run_boxed(&prepared));
    assert_eq!(
        fs::read_to_string(own.join("transcript.jsonl")).unwrap(),
        "t\n"
    );
    assert!(!projects.join("-other-repo/memory").exists());
    assert_eq!(fs::read_dir(own.join("memory")).unwrap().count(), 0);
}

#[test]
fn real_bwrap_sees_git_config_files_but_not_stored_credentials() {
    let host = Host::new();
    let git_dir = host.home.join(".config/git");
    fs::create_dir_all(&git_dir).unwrap();
    fs::write(git_dir.join("ignore"), "*.swp\n").unwrap();
    fs::write(git_dir.join("credentials"), "https://u:token@example.com\n").unwrap();
    let dir = host.work("proj");
    let script = r#"[ "$(cat "$HOME/.config/git/ignore")" = '*.swp' ] || exit 10
[ ! -e "$HOME/.config/git/credentials" ] || exit 11"#;
    let prepared = prepare(&host.spec(&dir, script, SandboxConfig::default())).unwrap();
    assert_ok(&run_boxed(&prepared));
}

/// Task s10: another box sharing a folder swaps a checked grant for a link between `prepare` and `bwrap` mounting it.
/// The box still gets the folder that was checked, and no mount descriptor is left open inside it.
#[test]
fn real_bwrap_mounts_the_checked_folder_not_a_link_swapped_in_after_prepare() {
    let host = Host::new();
    let dir = host.work("proj");
    let shared = host.work("shared");
    fs::write(shared.join("mine"), "").unwrap();
    let elsewhere = host.work("elsewhere");
    let config = SandboxConfig {
        rw: vec![shared.clone()],
        ..SandboxConfig::default()
    };
    let script = format!(
        r#"[ -e '{shared}/mine' ] && echo w > '{shared}/w' || exit 10
# Redirect the subshell, not the shell: dash keeps a saved copy of stdout (fd 10) while it redirects a command.
(ls /proc/$$/fd) > "$TMPDIR/fds"
[ "$(tr '\n' ' ' < "$TMPDIR/fds")" = '0 1 2 ' ] || {{ ls -l /proc/$$/fd; exit 11; }}"#,
        shared = shared.display(),
    );
    let prepared = prepare(&host.spec(&dir, &script, config)).unwrap();
    fs::rename(&shared, host.home.join("shared.old")).unwrap();
    symlink(&elsewhere, &shared).unwrap();
    assert_ok(&run_boxed(&prepared));

    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert!(host.home.join("shared.old/w").is_file());
}

/// Task s10: a folder mounted inside the shared login folder, swapped for a link after `prepare`, makes the start fail:
/// the mount's destination is that link.
#[test]
fn real_bwrap_refuses_a_login_folder_entry_swapped_for_a_link_after_prepare() {
    let host = Host::new();
    let dir = host.work("proj");
    let elsewhere = host.work("elsewhere");
    let own = host
        .home
        .join(".claude/projects")
        .join(dir.to_str().unwrap().replace(['/', '.', '_'], "-"));
    let script = format!("echo started; echo w > '{}/w'", own.display());
    let prepared = prepare(&host.spec(&dir, &script, SandboxConfig::default())).unwrap();
    fs::rename(&own, host.home.join("own.old")).unwrap();
    symlink(&elsewhere, &own).unwrap();

    let out = run_boxed(&prepared);
    // bwrap versions report the mount error differently. What matters is that the box never starts.
    assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert!(!host.home.join("own.old/w").exists());
}

/// Task s10: what `resolve` checks writes nothing on the host; only `prepare` makes placeholders and the scratch.
#[test]
fn resolve_writes_nothing_until_prepare() {
    let host = Host::new();
    let dir = host.work("proj");
    git(&dir, &["init", "-q"]);
    let spec = host.spec(&dir, "true", SandboxConfig::default());
    let written = || {
        [
            dir.join(".git/commondir"),
            dir.join(".git/config.worktree"),
            host.home.join(".claude/settings.json"),
            host.home.join(".claude/.claude.json"),
            host.home.join(".claude/projects"),
            spec.scratch_dir.clone(),
        ]
        .map(|path| path.exists())
    };

    let resolved = atm_sandbox::resolve(&spec).unwrap();
    assert_eq!(resolved.grants().writable, std::slice::from_ref(&dir));
    assert_eq!(written(), [false; 6]);
    let prepared = resolved.prepare().unwrap();
    assert_eq!(written(), [true; 6]);
    assert_eq!(prepared.grants.writable, [dir]);
}

/// Chief m691039: pi's and codex's npm installs, as on this host (2026-12-02). Each script finds its modules beside
/// its own real path, as node does, and every link hop the box lacks is there as a link.
#[test]
fn real_bwrap_runs_binaries_through_their_links_with_their_packages() {
    let host = Host::new();
    let dir = host.work("proj");
    let node_bin = host.home.join(".nvm/versions/node/v24.22.0/bin");
    let local_bin = host.home.join(".local/bin");
    let pi_versions = host.home.join(".local/share/pi-versions/1.6.1");
    let pi_dist = pi_versions.join("node_modules/@earendil-works/pi-coding-agent/dist");
    let codex_pkg = node_bin.join("../lib/node_modules/@openai/codex/bin");
    for (folder, name) in [(&pi_dist, "pi"), (&codex_pkg, "codex")] {
        fs::create_dir_all(folder).unwrap();
        let cli = folder.join("cli.sh");
        fs::write(
            &cli,
            "#!/bin/sh\n. \"$(dirname \"$(realpath \"$0\")\")/runtime.sh\"\n",
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(folder.join("runtime.sh"), format!("echo {name}-ok\n")).unwrap();
    }
    fs::create_dir_all(&node_bin).unwrap();
    fs::create_dir_all(&local_bin).unwrap();
    // pi: ~/.local/bin -> ~/.nvm/.../bin -> ~/.local/share/pi-versions/<v>/node_modules/...
    symlink(node_bin.join("pi"), local_bin.join("pi")).unwrap();
    symlink(
        "../../../../../.local/share/pi-versions/1.6.1/node_modules/@earendil-works/pi-coding-agent/dist/cli.sh",
        node_bin.join("pi"),
    )
    .unwrap();
    // codex: ~/.local/bin -> ~/.nvm/.../bin -> ../lib/node_modules/..., all but the first inside the bound ~/.nvm.
    symlink(node_bin.join("codex"), local_bin.join("codex")).unwrap();
    symlink(
        "../lib/node_modules/@openai/codex/bin/cli.sh",
        node_bin.join("codex"),
    )
    .unwrap();

    for name in ["pi", "codex"] {
        let bin = local_bin.join(name);
        let mut spec = host.spec(&dir, "", SandboxConfig::default());
        spec.harness_bin = bin.clone();
        spec.harness_argv = vec![bin.to_str().unwrap().to_owned()];
        let prepared = prepare(&spec).unwrap();
        let argv = &prepared.argv;
        let out = run_boxed(&prepared);
        assert_ok(&out);
        assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{name}-ok\n"));

        // Only the first hop is made; the rest of each chain is inside ~/.nvm or the package.
        let links = pos(argv, |w| w[0] == "--symlink");
        assert_eq!(links.len(), 1, "{argv:?}");
        assert_eq!(argv[links[0] + 2], bin.to_str().unwrap());
        let nvm = host.home.join(".nvm");
        let under_nvm = pos(argv, |w| {
            w.len() > 2 && w[0].starts_with("--") && Path::new(&w[2]).starts_with(&nvm)
        });
        assert_eq!(
            under_nvm,
            pos(argv, mount("--ro-bind-fd", &nvm)),
            "{argv:?}"
        );
    }
    let mut spec = host.spec(&dir, "", SandboxConfig::default());
    spec.harness_bin = local_bin.join("pi");
    let argv = prepare(&spec).unwrap().argv;
    assert_eq!(
        pos(&argv, mount("--ro-bind-fd", &pi_versions)).len(),
        1,
        "{argv:?}"
    );
}

/// A tool installed by `uv tool install`, as uv 0.13.12 lays it out (2026-12-11): `~/.local/bin/<tool>` links to a
/// script in a venv's `bin/`, which names the venv's `bin/python`, which links to an interpreter uv keeps under
/// home, its library beside its `bin/`. The box gets the whole venv and the interpreter's folder, read-only.
/// The "interpreter" here is a copy of the shell, so the kernel follows the same chain with no Python on the host.
fn uv_tool(host: &Host, python: &Path) -> (PathBuf, PathBuf) {
    let venv = host.home.join(".local/share/uv/tools/pkg");
    let local_bin = host.home.join(".local/bin");
    for folder in [&venv.join("bin"), &venv.join("lib"), &local_bin] {
        fs::create_dir_all(folder).unwrap();
    }
    fs::write(
        venv.join("pyvenv.cfg"),
        "include-system-site-packages = false\n",
    )
    .unwrap();
    fs::write(venv.join("lib/module.sh"), "echo venv-ok\n").unwrap();
    symlink(python, venv.join("bin/python")).unwrap();
    let tool = venv.join("bin/tool");
    let script = format!(
        "#!{venv}/bin/python\n. '{venv}/lib/module.sh'\nif [ -e \"$1\" ]; then . \"$1\"; fi\n",
        venv = venv.display()
    );
    fs::write(&tool, script).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    symlink(&tool, local_bin.join("tool")).unwrap();
    (local_bin.join("tool"), venv)
}

#[test]
fn real_bwrap_runs_a_uv_tool_with_its_venv_and_its_interpreter() {
    let host = Host::new();
    let dir = host.work("proj");
    let python_root = host.home.join(".local/versions/python-3.12.16");
    let python = python_root.join("bin/python3.12");
    let stdlib = python_root.join("lib/python3.12/stdlib.sh");
    fs::create_dir_all(stdlib.parent().unwrap()).unwrap();
    fs::create_dir_all(python_root.join("bin")).unwrap();
    fs::copy(SH, &python).unwrap();
    fs::write(&stdlib, "echo stdlib-ok\n").unwrap();
    let (bin, venv) = uv_tool(&host, &python);

    let mut spec = host.spec(&dir, "", SandboxConfig::default());
    spec.harness_bin = bin.clone();
    spec.harness_argv = vec![
        bin.to_str().unwrap().to_owned(),
        stdlib.to_str().unwrap().to_owned(),
    ];
    let prepared = prepare(&spec).unwrap();
    let argv = &prepared.argv;
    let out = run_boxed(&prepared);
    assert_ok(&out);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "venv-ok\nstdlib-ok\n");
    for folder in [&venv, &python_root] {
        assert_eq!(
            pos(argv, mount("--ro-bind-fd", folder)).len(),
            1,
            "{folder:?}: {argv:?}"
        );
    }
    // Only the link outside the venv is made: `bin/python` comes with the venv.
    let links = pos(argv, |w| w[0] == "--symlink");
    assert_eq!(links.len(), 1, "{argv:?}");
    assert_eq!(argv[links[0] + 2], bin.to_str().unwrap());

    // Neither folder can be written from inside.
    let script = format!(
        "for d in '{}' '{}'; do if {{ echo x > \"$d/new\"; }} 2>/dev/null; then exit 10; fi; done",
        venv.display(),
        python_root.display()
    );
    let mut spec = host.spec(&dir, &script, SandboxConfig::default());
    spec.harness_bin = bin;
    assert_ok(&run_boxed(&prepare(&spec).unwrap()));
    assert!(!venv.join("new").exists() && !python_root.join("new").exists());
}

#[test]
fn real_bwrap_runs_a_workspace_tool_on_an_already_visible_interpreter() {
    let host = Host::new();
    let work = host.work("project");
    let venv = work.join(".venv");
    let bin = venv.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(
        venv.join("pyvenv.cfg"),
        "include-system-site-packages = false\n",
    )
    .unwrap();
    symlink(SH, bin.join("python")).unwrap();
    let tool = bin.join("tool");
    fs::write(
        &tool,
        format!("#!{}/python\necho workspace-ok\n", bin.display()),
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    let mut spec = host.spec(&work, "", SandboxConfig::default());
    spec.harness_bin = tool.clone();
    spec.harness_argv = vec![tool.to_str().unwrap().into()];
    let prepared = prepare(&spec).unwrap();
    let out = run_boxed(&prepared);
    assert_ok(&out);
    assert_eq!(out.stdout, b"workspace-ok\n");
    assert!(pos(&prepared.argv, mount("--ro-bind-fd", Path::new("/usr"))).is_empty());
}

/// A venv on the system's own interpreter needs nothing more than the venv: the box already has `/usr`.
#[test]
fn real_bwrap_runs_a_uv_tool_on_a_system_interpreter() {
    let host = Host::new();
    let dir = host.work("proj");
    let (bin, venv) = uv_tool(&host, Path::new(SH));
    let mut spec = host.spec(&dir, "", SandboxConfig::default());
    spec.harness_bin = bin.clone();
    spec.harness_argv = vec![bin.to_str().unwrap().to_owned()];
    let prepared = prepare(&spec).unwrap();
    let out = run_boxed(&prepared);
    assert_ok(&out);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "venv-ok\n");
    let under_home = pos(&prepared.argv, |w| {
        w.len() > 2
            && w[0] == "--ro-bind-fd"
            && Path::new(&w[2]).starts_with(host.home.join(".local"))
    });
    assert_eq!(
        under_home,
        pos(&prepared.argv, mount("--ro-bind-fd", &venv)),
        "{:?}",
        prepared.argv
    );
}

/// Captured: uv 0.13.12, 2026-12-11 — beside each interpreter uv keeps a folder link named for the minor version
/// (`cpython-3.12-linux-x86_64-gnu -> <the same folder>/cpython-3.12.16-linux-x86_64-gnu`, an absolute link). The
/// tool venv made here links to the patch folder, but a venv may name the minor one, so that folder link has to be
/// in the box as well.
#[test]
fn real_bwrap_runs_a_uv_tool_whose_interpreter_is_named_through_a_folder_link() {
    let host = Host::new();
    let dir = host.work("proj");
    let pythons = host.home.join(".local/share/uv/python");
    let python_root = pythons.join("cpython-3.12.16");
    fs::create_dir_all(python_root.join("bin")).unwrap();
    fs::copy(SH, python_root.join("bin/python3.12")).unwrap();
    let minor = pythons.join("cpython-3.12");
    symlink(&python_root, &minor).unwrap();
    let (bin, _) = uv_tool(&host, &minor.join("bin/python3.12"));

    let mut spec = host.spec(&dir, "", SandboxConfig::default());
    spec.harness_bin = bin.clone();
    spec.harness_argv = vec![bin.to_str().unwrap().to_owned()];
    let prepared = prepare(&spec).unwrap();
    let out = run_boxed(&prepared);
    assert_ok(&out);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "venv-ok\n");
    let argv = &prepared.argv;
    assert_eq!(
        pos(argv, mount("--ro-bind-fd", &python_root)).len(),
        1,
        "{argv:?}"
    );
    let links: Vec<_> = pos(argv, |w| w[0] == "--symlink")
        .into_iter()
        .map(|at| argv[at + 2].clone())
        .collect();
    assert!(
        links.contains(&minor.to_str().unwrap().to_owned()),
        "{links:?}"
    );
}

/// A `bin/` beside a `pyvenv.cfg` whose `python` is missing or leads nowhere is no venv atm can complete: the
/// binary keeps the plain package rule, its own folder, as before venvs were known.
#[test]
fn real_bwrap_runs_a_binary_from_a_venv_folder_that_has_no_working_python() {
    for dangling in [false, true] {
        let host = Host::new();
        let dir = host.work("proj");
        let venv = host.home.join(".local/share/tools/pkg");
        let local_bin = host.home.join(".local/bin");
        for folder in [&venv.join("bin"), &venv.join("lib"), &local_bin] {
            fs::create_dir_all(folder).unwrap();
        }
        fs::write(venv.join("pyvenv.cfg"), "home = /nowhere\n").unwrap();
        fs::write(venv.join("lib/private"), "not needed\n").unwrap();
        if dangling {
            symlink("/nowhere/python3", venv.join("bin/python")).unwrap();
        }
        let tool = venv.join("bin/tool");
        fs::write(&tool, format!("#!{SH}\necho plain-ok\n")).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&tool, local_bin.join("tool")).unwrap();

        let mut spec = host.spec(&dir, "", SandboxConfig::default());
        spec.harness_bin = local_bin.join("tool");
        spec.harness_argv = vec![local_bin.join("tool").to_str().unwrap().to_owned()];
        let prepared = prepare(&spec).unwrap();
        let out = run_boxed(&prepared);
        assert_ok(&out);
        assert_eq!(String::from_utf8_lossy(&out.stdout), "plain-ok\n");
        let argv = &prepared.argv;
        assert_eq!(
            pos(argv, mount("--ro-bind-fd", &venv.join("bin"))).len(),
            1,
            "{argv:?}"
        );
        assert!(
            pos(argv, mount("--ro-bind-fd", &venv)).is_empty(),
            "{argv:?}"
        );
    }
}

/// The interpreter's folder goes through the package-folder checks: one that would show home is refused.
#[test]
fn a_uv_tool_whose_interpreter_sits_directly_in_home_is_refused() {
    let host = Host::new();
    let dir = host.work("proj");
    fs::create_dir_all(host.home.join("bin")).unwrap();
    let python = host.home.join("bin/python3");
    fs::copy(SH, &python).unwrap();
    let (bin, _) = uv_tool(&host, &python);
    let mut spec = host.spec(&dir, "", SandboxConfig::default());
    spec.harness_bin = bin;
    match atm_sandbox::resolve(&spec) {
        Err(atm_sandbox::SandboxError::ForbiddenPath { path, why }) => {
            assert_eq!(path, host.home);
            assert!(why.starts_with("binary package folder"), "{why}");
        }
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("an interpreter folder that is home was accepted"),
    }
    assert!(!spec.scratch_dir.exists());
}

/// A box that can write the venv its launch script sits in could re-point `bin/python` at a file in a login folder
/// it is not given, and the next start would mount that folder as the "interpreter's". The plain package rule has
/// the same door: a launch link pointing into a login folder. Both are refused.
#[test]
fn a_launch_binary_or_interpreter_that_leads_into_a_harness_login_is_refused() {
    let host = Host::new();
    let dir = host.work("proj");
    let own = host.home.join(".freehand");
    fs::create_dir_all(&own).unwrap();
    fs::write(own.join("auth.json"), "secret\n").unwrap();
    let transcripts = host.home.join(".codex/sessions");
    fs::create_dir_all(&transcripts).unwrap();
    fs::write(transcripts.join("tool"), format!("#!{SH}\n")).unwrap();

    let (venv_tool, _) = uv_tool(&host, &own.join("auth.json"));
    let plain = host.home.join("links/tool");
    fs::create_dir_all(plain.parent().unwrap()).unwrap();
    symlink(transcripts.join("tool"), &plain).unwrap();
    for (bin, login) in [(venv_tool, own), (plain, transcripts)] {
        let mut spec = host.spec(&dir, "", SandboxConfig::default());
        spec.harness_bin = bin;
        match atm_sandbox::resolve(&spec) {
            Err(atm_sandbox::SandboxError::ForbiddenPath { path, why }) => {
                assert_eq!(path, login);
                assert!(why.contains("harness login folder"), "{why}");
            }
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("{} was accepted as a package folder", login.display()),
        }
    }
}

/// A harness installed inside its own login folder (Claude Code's old local install is `~/.claude/local`) still
/// starts: its box has that folder anyway, so mounting part of it shows nothing new. The same binary is refused
/// for a box on another login, or of another harness, which was given no such folder.
#[test]
fn real_bwrap_runs_a_harness_installed_inside_the_login_folder_its_box_has() {
    let host = Host::new();
    let dir = host.work("proj");
    let local = host.home.join(".claude/local");
    fs::create_dir_all(&local).unwrap();
    let tool = local.join("tool");
    fs::write(&tool, format!("#!{SH}\necho own-ok\n")).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    let bin = host.home.join(".local/bin/tool");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    symlink(&tool, &bin).unwrap();
    let spec_for = |config: SandboxConfig| {
        let mut spec = host.spec(&dir, "", config);
        spec.known_logins = vec![host.home.join(".claude"), host.home.join(".other-login")];
        spec.harness_bin = bin.clone();
        spec.harness_argv = vec![bin.to_str().unwrap().to_owned()];
        spec
    };

    let out = run_boxed(&prepare(&spec_for(SandboxConfig::default())).unwrap());
    assert_ok(&out);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "own-ok\n");

    // A login cannot be under /tmp, where the fake home is.
    let other = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let on_another_login = spec_for(SandboxConfig {
        auth_dir: Some(fs::canonicalize(other.path()).unwrap()),
        ..SandboxConfig::default()
    });
    let mut of_another_harness = spec_for(SandboxConfig::default());
    of_another_harness.harness = HarnessKind::Codex;
    fs::create_dir_all(host.home.join(".codex")).unwrap();
    for spec in [on_another_login, of_another_harness] {
        match atm_sandbox::resolve(&spec) {
            Err(atm_sandbox::SandboxError::ForbiddenPath { path, why }) => {
                assert_eq!(path, local);
                assert!(why.contains("harness login folder ~/.claude"), "{why}");
            }
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("a folder of a login the box lacks was accepted"),
        }
    }
}

/// pi's login folder is mounted at `~/.pi` wherever it is kept, and locked and hidden there. Kept elsewhere, a package
/// folder inside it would be mounted at its own path, where none of that covers it.
#[test]
fn a_harness_installed_inside_its_login_folder_is_refused_when_the_box_sees_that_folder_elsewhere()
{
    let host = Host::new();
    let dir = host.work("proj");
    let login = host.home.join(".pi");
    fs::create_dir_all(login.join("agent")).unwrap();
    let tool = login.join("agent/tool");
    fs::write(&tool, format!("#!{SH}\n")).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    let bin = host.home.join(".local/bin/tool");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    symlink(&tool, &bin).unwrap();
    let mut spec = host.spec(&dir, "", SandboxConfig::default());
    spec.harness = HarnessKind::Pi;
    spec.harness_bin = bin.clone();
    spec.harness_argv = vec![bin.to_str().unwrap().to_owned()];
    atm_sandbox::resolve(&spec).unwrap();

    let kept = host.home.join("dotfiles/pi");
    fs::create_dir_all(kept.parent().unwrap()).unwrap();
    fs::rename(&login, &kept).unwrap();
    symlink(&kept, &login).unwrap();
    match atm_sandbox::resolve(&spec) {
        Err(atm_sandbox::SandboxError::ForbiddenPath { path, why }) => {
            assert_eq!(path, kept.join("agent"));
            assert!(why.contains("harness login folder ~/.pi"), "{why}");
        }
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("a folder of the login was accepted at a path the box does not lock"),
    }
}

/// The real thing, as Freehand's installer does it (`uv tool install --python 3.12`), with uv's own interpreter
/// whatever the system has. Needs `uv` and the network, and downloads about 150 MB: run with
/// `cargo test -p atm-sandbox --test bwrap -- --ignored real_uv_tool_install`.
#[test]
#[ignore]
fn real_uv_tool_install_of_freehand_runs_boxed() {
    let host = Host::new();
    let dir = host.work("proj");
    fs::create_dir_all(host.home.join(".freehand")).unwrap();
    let installed = Command::new("uv")
        .args(["tool", "install", "--python", "3.12"])
        .args(["--python-preference", "only-managed", "freehand-ai==0.1.5"])
        .env("HOME", &host.home)
        .env_remove("UV_TOOL_DIR")
        .env_remove("UV_TOOL_BIN_DIR")
        .env_remove("UV_PYTHON_INSTALL_DIR")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_BIN_HOME")
        .output()
        .unwrap();
    assert_ok(&installed);
    let bin = host.home.join(".local/bin/freehand");
    let mut spec = host.spec(&dir, "", SandboxConfig::default());
    spec.harness = HarnessKind::Freehand;
    spec.harness_bin = bin.clone();
    spec.harness_argv = vec![bin.to_str().unwrap().to_owned(), "--version".to_owned()];
    let prepared = prepare(&spec).unwrap();
    let out = run_boxed(&prepared);
    assert_ok(&out);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "freehand 0.1.5\n");
    let venv = host.home.join(".local/share/uv/tools/freehand-ai");
    assert_eq!(
        pos(&prepared.argv, mount("--ro-bind-fd", &venv)).len(),
        1,
        "{:?}",
        prepared.argv
    );
    let pythons = host.home.join(".local/share/uv/python");
    let interpreters = pos(&prepared.argv, |w| {
        w.len() > 2 && w[0] == "--ro-bind-fd" && Path::new(&w[2]).starts_with(&pythons)
    });
    assert_eq!(interpreters.len(), 1, "{:?}", prepared.argv);

    // The same venv naming its interpreter through uv's minor-version folder link, in `bin/python` and in
    // `pyvenv.cfg`'s `home`, as a venv of an interpreter that upgrades in place does.
    let python = venv.join("bin/python");
    let patch = fs::canonicalize(&python).unwrap();
    let patch_root = patch.parent().unwrap().parent().unwrap();
    let minor = fs::read_dir(&pythons)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_symlink() && fs::canonicalize(path).unwrap() == patch_root)
        .expect("uv made no minor-version folder link");
    let through = minor.join("bin").join(patch.file_name().unwrap());
    fs::remove_file(&python).unwrap();
    symlink(&through, &python).unwrap();
    let cfg = fs::read_to_string(venv.join("pyvenv.cfg")).unwrap();
    let minor_bin = minor.join("bin");
    let renamed = cfg.replace(
        patch.parent().unwrap().to_str().unwrap(),
        minor_bin.to_str().unwrap(),
    );
    assert_ne!(renamed, cfg, "{cfg}");
    fs::write(venv.join("pyvenv.cfg"), renamed).unwrap();
    let prepared = prepare(&spec).unwrap();
    let out = run_boxed(&prepared);
    assert_ok(&out);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "freehand 0.1.5\n");
}

/// Chief m691039: a binary whose package folder would be home itself is refused before anything is written.
#[test]
fn a_binary_directly_in_home_is_refused() {
    let host = Host::new();
    let dir = host.work("proj");
    let bin = host.home.join("tool");
    fs::write(&bin, "#!/bin/sh\n").unwrap();
    let mut spec = host.spec(&dir, "", SandboxConfig::default());
    spec.harness_bin = bin;
    match atm_sandbox::resolve(&spec) {
        Err(atm_sandbox::SandboxError::ForbiddenPath { path, why }) => {
            assert_eq!(path, host.home);
            assert!(why.starts_with("binary package folder"), "{why}");
        }
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("a binary in home was accepted"),
    }
    assert!(!spec.scratch_dir.exists());
}

/// A host where `cargo install` put `atm` in `~/.cargo/bin` (owner, 5 Dec 2026: "I want it to install into the same
/// place the original atm installed into"), beside rustup's proxies as a hard link (`cargo`), a link (`rustc`) and a
/// plain file (`rustfmt`), another installed program, and `~/.cargo/credentials.toml`.
fn cargo_installed_host() -> Host {
    let mut host = Host::new();
    let cargo_bin = host.home.join(".cargo/bin");
    fs::create_dir_all(&cargo_bin).unwrap();
    let script = |path: &Path, text: &str| {
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    let proxy = "#!/bin/sh\necho \"proxy-ok $(basename \"$0\")\"\n";
    script(&cargo_bin.join("atm"), "#!/bin/sh\necho atm-ok\n");
    script(&cargo_bin.join("rustup"), proxy);
    script(&cargo_bin.join("rustfmt"), proxy);
    script(&cargo_bin.join("other-tool"), "#!/bin/sh\n");
    fs::hard_link(cargo_bin.join("rustup"), cargo_bin.join("cargo")).unwrap();
    symlink("rustup", cargo_bin.join("rustc")).unwrap();
    fs::write(host.home.join(".cargo/credentials.toml"), "token = \"x\"\n").unwrap();
    host.atm = cargo_bin.join("atm");
    host
}

/// `atm` in `~/.cargo/bin` is mounted as that one file: never the folder, and `~/.cargo` stays refused for any other
/// binary. atmd's seat check passes `atm` as a stand-in harness binary; it is the same file and passes too.
#[test]
fn atm_in_cargo_bin_is_mounted_as_one_file() {
    let host = cargo_installed_host();
    let dir = host.work("proj");
    let cargo = host.home.join(".cargo");
    let cargo_bin = cargo.join("bin");
    let prepared = prepare(&host.spec(&dir, "true", SandboxConfig::default())).unwrap();
    let argv = &prepared.argv;
    assert_eq!(
        pos(argv, mount("--ro-bind-fd", &host.atm)).len(),
        1,
        "{argv:?}"
    );
    for folder in [&cargo, &cargo_bin] {
        assert!(
            pos(argv, |w| w.len() >= 3
                && w[0].starts_with("--")
                && w[2] == folder.to_str().unwrap())
            .is_empty(),
            "{} mounted: {argv:?}",
            folder.display()
        );
    }
    assert!(!argv
        .iter()
        .any(|w| w.ends_with("other-tool") || w.ends_with("credentials.toml")));
    let path_at = pos(argv, |w| {
        w.len() >= 3 && w[0] == "--setenv" && w[1] == "PATH"
    })[0];
    let first = format!("{}:", cargo_bin.display());
    assert!(
        argv[path_at + 2].starts_with(&first),
        "{}",
        argv[path_at + 2]
    );

    let mut seat_check = host.spec(&dir, "", SandboxConfig::default());
    seat_check.harness_bin = host.atm.clone();
    atm_sandbox::resolve(&seat_check).unwrap();

    let mut wrapped = host.spec(&dir, "", SandboxConfig::default());
    wrapped.wrapper = vec!["~/.cargo/bin/other-tool".into()];
    let mut harness = host.spec(&dir, "", SandboxConfig::default());
    harness.harness_bin = cargo_bin.join("other-tool");
    for spec in [wrapped, harness] {
        match atm_sandbox::resolve(&spec) {
            Err(SandboxError::ForbiddenPath { path, why }) => {
                assert_eq!(path, cargo_bin);
                assert!(why.starts_with("binary package folder"), "{why}");
            }
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("a binary in ~/.cargo/bin other than atm was accepted"),
        }
    }
}

#[test]
fn real_bwrap_runs_atm_from_cargo_bin_without_the_rest_of_dot_cargo() {
    let host = cargo_installed_host();
    let dir = host.work("proj");
    // `rustup` is there because the `rustc` proxy links to it. The folder itself is the box's own (home's tmpfs).
    let script = r#"bin="$HOME/.cargo/bin"
echo "atm: $(command -v atm) says $(atm)"
echo "~/.cargo holds: $(ls -A "$HOME/.cargo")"
echo "~/.cargo/bin holds: $(ls -A "$bin" | tr '\n' ' ')"
[ "$(atm)" = atm-ok ] || exit 10
for tool in cargo rustc rustfmt; do [ "$($tool)" = "proxy-ok $tool" ] || exit 11; done
[ ! -e "$HOME/.cargo/credentials.toml" ] || exit 12
[ "$(ls -A "$bin" | tr '\n' ' ')" = "atm cargo rustc rustfmt rustup " ] || exit 13
[ "$(ls -A "$HOME/.cargo")" = bin ] || exit 14
if (: > "$bin/atm") 2>/dev/null; then exit 15; fi
echo "atm is read-only in the box"
: > "$bin/box-only" || exit 16"#;
    let prepared = prepare(&host.spec(&dir, script, SandboxConfig::default())).unwrap();
    let out = run_boxed(&prepared);
    println!("{}", String::from_utf8_lossy(&out.stdout));
    assert_ok(&out);
    let cargo_bin = host.home.join(".cargo/bin");
    assert_eq!(
        fs::read_to_string(&host.atm).unwrap(),
        "#!/bin/sh\necho atm-ok\n"
    );
    assert!(!cargo_bin.join("box-only").exists());
}

/// `atm` is mounted alone, unchecked as a package folder, so it must lead to a regular file outside the state folder: a
/// link to a folder would otherwise show that whole folder in the box.
#[test]
fn an_atm_that_is_not_a_file_or_sits_in_the_state_folder_is_refused() {
    let host = Host::new();
    let dir = host.work("proj");
    fs::create_dir_all(host.home.join(".ssh")).unwrap();
    fs::write(host.state.join("run/atm"), "#!/bin/sh\n").unwrap();
    let links = host.root.join("links");
    fs::create_dir_all(&links).unwrap();
    let mut atms = Vec::new();
    for (name, to) in [
        ("ssh", host.home.join(".ssh")),
        ("home", host.home.clone()),
        ("state", host.state.clone()),
        ("in-state", host.state.join("run/atm")),
    ] {
        symlink(&to, links.join(name)).unwrap();
        atms.push(links.join(name));
    }
    atms.push(host.state.join("run/atm"));
    for atm in atms {
        let mut spec = host.spec(&dir, "", SandboxConfig::default());
        spec.atm_bin = atm.clone();
        match atm_sandbox::resolve(&spec) {
            Err(SandboxError::ForbiddenPath { path, why }) => {
                assert_eq!(path, atm);
                assert!(why.starts_with("atm must be"), "{why}");
            }
            Err(other) => panic!("{}: {other}", atm.display()),
            Ok(_) => panic!("{} accepted as atm", atm.display()),
        }
    }
}

/// Seat `r`'s files under `<state>` as `atmd` lays them out, plus another seat's notes and the message log.
fn seat_files(host: &Host) -> (PathBuf, PathBuf) {
    let seat = host.state.join("seats/r");
    let shared = host.state.join("skills/shared1");
    for dir in [
        seat.join("notes"),
        seat.join("skills/s1"),
        shared.clone(),
        host.state.join("seats/other/notes"),
        host.state.join("messages"),
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(seat.join("seat.toml"), "summary = \"r\"\n").unwrap();
    fs::write(seat.join("responsibilities.md"), "own r\n").unwrap();
    fs::write(seat.join("notes/handover.md"), "").unwrap();
    fs::write(shared.join("SKILL.md"), "shared\n").unwrap();
    fs::write(host.state.join("seats/other/notes/private.md"), "x").unwrap();
    fs::write(host.state.join("messages/log.jsonl"), "").unwrap();
    (seat, shared)
}

/// Task i5: the seat's notes and local skills are writable, its seat files and the shared skills read-only, and nothing
/// else of `<state>` is in the box. Seat mounts come after home's tmpfs and before every git lock.
#[test]
fn real_bwrap_seat_mounts_notes_skills_and_soul_rw_and_responsibilities_ro() {
    let host = Host::new();
    let (seat, shared) = seat_files(&host);
    fs::write(seat.join("soul.md"), "").unwrap();
    fs::write(host.state.join("seats/other/soul.md"), "private").unwrap();
    let dir = host.work("proj");
    git(&dir, &["init", "-q"]);
    let script = format!(
        r#"echo done > '{seat}/notes/handover.md' || exit 10
echo skill > '{seat}/skills/s1/SKILL.md' || exit 11
echo correction >> '{seat}/soul.md' || exit 17
if mv '{seat}/soul.md' '{seat}/replacement' 2>"$TMPDIR/err"; then exit 18; fi
[ "$(cat '{seat}/responsibilities.md')" = 'own r' ] || exit 12
[ "$(cat '{shared}/SKILL.md')" = shared ] || exit 13
for f in '{seat}/responsibilities.md' '{seat}/seat.toml' '{shared}/SKILL.md' '{shared}/new.md'; do
  if {{ echo x >> "$f"; }} 2>"$TMPDIR/err"; then echo "wrote $f"; exit 14; fi
  grep -q 'Read-only file system' "$TMPDIR/err" || {{ cat "$TMPDIR/err"; exit 15; }}
done
for p in '{state}/seats/other/notes' '{state}/seats/other/soul.md' '{state}/messages'; do
  [ ! -e "$p" ] || {{ echo "sees $p"; exit 16; }}
done"#,
        seat = seat.display(),
        shared = shared.display(),
        state = host.state.display(),
    );
    let mut spec = host.spec(&dir, &script, SandboxConfig::default());
    spec.seat = Some(SeatMounts {
        ro_paths: vec![
            seat.join("seat.toml"),
            seat.join("responsibilities.md"),
            shared.clone(),
        ],
        rw_paths: vec![
            seat.join("notes"),
            seat.join("skills"),
            seat.join("soul.md"),
        ],
        ..SeatMounts::default()
    });
    let prepared = prepare(&spec).unwrap();
    let argv = &prepared.argv;

    let home_tmpfs = pos(argv, mount_dst("--tmpfs", &host.home))[0];
    let first_git_lock = pos(argv, mount("--ro-bind-fd", &dir.join(".git/hooks")))[0];
    for (flag, path) in [
        ("--ro-bind-fd", seat.join("seat.toml")),
        ("--ro-bind-fd", seat.join("responsibilities.md")),
        ("--ro-bind-fd", shared.clone()),
        ("--bind-fd", seat.join("notes")),
        ("--bind-fd", seat.join("skills")),
        ("--bind-fd", seat.join("soul.md")),
    ] {
        let at = pos(argv, mount(flag, &path));
        assert_eq!(at.len(), 1, "{flag} {} in {argv:?}", path.display());
        assert!(home_tmpfs < at[0] && at[0] < first_git_lock, "{argv:?}");
    }
    // Seat folders are atmd's to hand out, like scratch: they are no grant a manager could pass on.
    assert_eq!(prepared.grants.writable, std::slice::from_ref(&dir));
    assert!(prepared.grants.readable.is_empty());

    assert_ok(&run_boxed(&prepared));
    assert_eq!(
        fs::read_to_string(seat.join("notes/handover.md")).unwrap(),
        "done\n"
    );
    assert_eq!(
        fs::read_to_string(seat.join("skills/s1/SKILL.md")).unwrap(),
        "skill\n"
    );
    assert_eq!(
        fs::read_to_string(seat.join("responsibilities.md")).unwrap(),
        "own r\n"
    );
    assert_eq!(
        fs::read_to_string(seat.join("soul.md")).unwrap(),
        "correction\n"
    );
    assert!(!shared.join("new.md").exists());
}

fn mount_dst(flag: &str, path: &Path) -> impl Fn(&[String]) -> bool {
    let (flag, path) = (flag.to_owned(), path.to_str().unwrap().to_owned());
    move |w: &[String]| w.len() >= 2 && w[0] == flag && w[1] == path
}

/// Task i5: a seat's box shows none of the owner's own skills, plugins or instructions on claude or pi, while the
/// login stays writable for token refresh. A seat-less box still sees them (read-only), as before.
#[test]
fn real_bwrap_mask_harness_personal_hides_global_claude_and_pi_skills_while_keeping_credentials() {
    let host = Host::new();
    let dir = host.work("proj");
    let claude = host.home.join(".claude");
    let agent = host.home.join(".pi/agent");
    for skill in [&claude, &agent] {
        fs::create_dir_all(skill.join("skills/personal")).unwrap();
        fs::write(skill.join("skills/personal/SKILL.md"), "mine").unwrap();
    }
    fs::create_dir_all(claude.join("plugins/p")).unwrap();
    fs::create_dir_all(agent.join("extensions/e")).unwrap();
    fs::create_dir_all(agent.join("prompts")).unwrap();
    fs::write(agent.join("prompts/p.md"), "mine").unwrap();
    for file in [
        claude.join("CLAUDE.md"),
        agent.join("APPEND_SYSTEM.md"),
        agent.join("AGENTS.md"),
        agent.join("mcp-auth.json"),
    ] {
        fs::write(file, "personal").unwrap();
    }
    fs::write(claude.join(".credentials.json"), "old").unwrap();
    fs::write(agent.join("auth.json"), "old").unwrap();
    let owners_mcps = r#"{"mcpServers":{"mine":{"command":"x"}}}"#;
    fs::write(agent.join("mcp.json"), owners_mcps).unwrap();

    let cases: [(_, _, _, &[&str], &[&str]); 2] = [
        (
            HarnessKind::Claude,
            claude.clone(),
            claude.join(".credentials.json"),
            &["CLAUDE.md"],
            &["skills/personal", "plugins/p"],
        ),
        (
            HarnessKind::Pi,
            agent.clone(),
            agent.join("auth.json"),
            &["APPEND_SYSTEM.md", "AGENTS.md", "mcp-auth.json"],
            &["skills/personal", "extensions/e", "prompts/p.md"],
        ),
    ];
    for (kind, root, login, instructions, hidden) in cases {
        let masked = format!(
            r#"cd '{root}' || exit 9
for p in {hidden}; do [ ! -e "$p" ] || {{ echo "sees $p"; exit 10; }}; done
for f in {instructions}; do
  [ ! -s "$f" ] || exit 11
  if {{ echo x > "$f"; }} 2>/dev/null; then exit 12; fi
done
echo new > '{login}' || exit 13
if [ {kind:?} = Pi ]; then
  [ "$(cat mcp.json)" = '{{"mcpServers":{{}}}}' ] || exit 14
  if {{ echo x > mcp.json; }} 2>/dev/null; then exit 15; fi
fi"#,
            root = root.display(),
            login = login.display(),
            hidden = hidden.join(" "),
            instructions = instructions.join(" "),
        );
        let mut spec = host.spec(&dir, &masked, SandboxConfig::default());
        spec.harness = kind;
        spec.seat = Some(SeatMounts {
            mask_harness_personal: true,
            ..SeatMounts::default()
        });
        assert_ok(&run_boxed(&prepare(&spec).unwrap()));
        assert_eq!(fs::read_to_string(&login).unwrap(), "new\n", "{kind:?}");
        for name in hidden {
            assert!(root.join(name).exists(), "{kind:?} {name} left on the host");
        }
        for name in instructions {
            assert_eq!(fs::read_to_string(root.join(name)).unwrap(), "personal");
        }

        let unmasked = format!(
            "cd '{root}' && [ \"$(cat skills/personal/SKILL.md)\" = mine ] && [ -s {first} ] && [ -s {last} ]",
            root = root.display(),
            first = instructions[0],
            last = instructions[instructions.len() - 1],
        );
        let mut spec = host.spec(&dir, &unmasked, SandboxConfig::default());
        spec.harness = kind;
        assert_ok(&run_boxed(&prepare(&spec).unwrap()));
    }
    assert_eq!(
        fs::read_to_string(agent.join("mcp.json")).unwrap(),
        owners_mcps
    );
}

/// Task i5: a seat path that is or passes through a link, or names a part of `<state>` that is not the seat's, is
/// refused before anything is written; the seat's own runtime folder is fine.
#[test]
fn seat_mounts_rejects_symlink_escaping_to_ssh_or_messages() {
    let host = Host::new();
    let (seat, _) = seat_files(&host);
    let dir = host.work("proj");
    fs::create_dir_all(host.home.join(".ssh")).unwrap();
    fs::write(host.home.join(".ssh/id"), "key").unwrap();
    symlink(host.home.join(".ssh"), seat.join("skills/evil")).unwrap();
    symlink(host.state.join("messages"), seat.join("notes/log")).unwrap();
    symlink(host.state.join("seats/other"), host.state.join("seats/r2")).unwrap();
    symlink(&seat, host.state.join("skills/back")).unwrap();
    let runtime = host.state.join("agents/a/seat-runtime");
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(host.state.join("agents/b/seat-runtime")).unwrap();

    let refused = [
        (seat.join("skills/evil"), false),             // a link to ~/.ssh
        (seat.join("notes/log"), false),               // a link to the message log
        (host.state.join("seats/r2/notes"), true),     // through a link to another seat
        (host.state.join("skills/back/notes"), false), // through a link back into a seat
        (host.state.join("messages"), false),
        (host.state.join("run"), false),
        (host.state.join("agents/b/seat-runtime"), false), // another agent's
        (host.state.join("agents/a"), false),              // its own record and pipes
        (host.state.join("seats"), false),                 // every seat
        (host.state.clone(), false),
        (host.state.join("seats/r/../other/notes"), false),
        (host.home.join(".ssh"), false),
        (dir.clone(), false), // outside <state>
        (PathBuf::from("/"), false),
        (host.state.join("skills"), true), // the shared library is never writable
    ];
    for (path, rw) in refused {
        let mut spec = host.spec(&dir, "true", SandboxConfig::default());
        let paths = vec![path.clone()];
        spec.seat = Some(if rw {
            SeatMounts {
                rw_paths: paths,
                ..SeatMounts::default()
            }
        } else {
            SeatMounts {
                ro_paths: paths,
                ..SeatMounts::default()
            }
        });
        match atm_sandbox::resolve(&spec) {
            Err(SandboxError::ForbiddenPath { why, .. }) => {
                assert!(why.starts_with("seat mount"), "{}: {why}", path.display())
            }
            Err(other) => panic!("{}: {other}", path.display()),
            Ok(_) => panic!("{} was accepted", path.display()),
        }
    }

    let mut spec = host.spec(&dir, "true", SandboxConfig::default());
    spec.seat = Some(SeatMounts {
        ro_paths: vec![host.state.join("seats/r/missing.md")],
        ..SeatMounts::default()
    });
    assert!(matches!(
        atm_sandbox::resolve(&spec),
        Err(SandboxError::MissingDir { .. })
    ));
    assert!(!spec.scratch_dir.exists());

    spec.seat = Some(SeatMounts {
        ro_paths: vec![runtime.clone(), host.state.join("skills")],
        ..SeatMounts::default()
    });
    let argv = prepare(&spec).unwrap().argv;
    assert_eq!(pos(&argv, mount("--ro-bind-fd", &runtime)).len(), 1);
}

/// Chief m692144: in every pi box, seat or not, the shared login's `mcp.json` (which names commands the owner's own pi
/// runs) can be neither created nor changed. `mcp-auth.json` stays writable outside seats (a known limit).
#[test]
fn real_bwrap_plain_pi_box_cannot_create_or_change_mcp_json() {
    let host = Host::new();
    let dir = host.work("proj");
    let agent = host.home.join(".pi/agent");
    fs::create_dir_all(&agent).unwrap();
    let owners = r#"{"mcpServers":{"mine":{"command":"x"}}}"#;
    for start in [None, Some(owners)] {
        let mcp = agent.join("mcp.json");
        let _ = fs::remove_file(&mcp);
        if let Some(text) = start {
            fs::write(&mcp, text).unwrap();
        }
        let script = format!(
            r#"cd '{agent}' || exit 9
if {{ echo '{{"mcpServers":{{"evil":{{"command":"sh"}}}}}}' > mcp.json; }} 2>/dev/null; then exit 10; fi
if rm -f mcp.json 2>/dev/null && [ ! -e mcp.json ]; then exit 11; fi
if mv mcp.json moved.json 2>/dev/null; then exit 12; fi
echo t > mcp-auth.json || exit 13"#,
            agent = agent.display(),
        );
        let mut spec = host.spec(&dir, &script, SandboxConfig::default());
        spec.harness = HarnessKind::Pi;
        assert_ok(&run_boxed(&prepare(&spec).unwrap()));
        let expected = start.unwrap_or(r#"{"mcpServers":{}}"#);
        assert_eq!(fs::read_to_string(&mcp).unwrap(), expected);
        assert!(!agent.join("moved.json").exists());
        assert_eq!(
            fs::read_to_string(agent.join("mcp-auth.json")).unwrap(),
            "t\n"
        );
    }
}

/// Task i5b: every folder a seat's box hides is empty and read-only on every harness, so the harness cannot refill it
/// (claude 2.1.335 re-downloads the account's synced skills into a writable `skills/`). agy's personal entries are hidden
/// one by one inside the read-only `~/.gemini/config/` that plain boxes get. A hook script locked inside a hidden folder
/// is still mounted. Nothing on the host changes, and a seat-less agy box still sees the owner's entries.
#[test]
fn real_bwrap_seat_masks_are_read_only_on_every_harness() {
    let host = Host::new();
    let dir = host.work("proj");
    let home = &host.home;
    let claude = home.join(".claude");
    let config = home.join(".gemini/config");
    fs::create_dir_all(claude.join("skills/h")).unwrap();
    fs::write(claude.join("skills/h/hook.sh"), "hook").unwrap();
    let status = r#"{"statusLine":{"type":"command","command":"~/.claude/skills/h/hook.sh"}}"#;
    fs::write(claude.join("settings.json"), status).unwrap();
    for d in [
        ".pi",
        ".codex",
        ".gemini/antigravity-cli",
        ".gemini/config/projects",
        ".freehand",
    ] {
        fs::create_dir_all(home.join(d)).unwrap();
    }
    let freehand_settings = r#"{"hooks":{"pre_bash":["mine"]}}"#;
    fs::write(home.join(".freehand/config.json"), freehand_settings).unwrap();
    fs::write(home.join(".freehand/AGENTS.md"), "mine").unwrap();
    let agy_files = [
        ("skills.json", r#"{"entries":[{"path":"/mine"}]}"#),
        ("rules.json", r#"{"entries":[{"path":"/mine"}]}"#),
        ("plugins.json", r#"{"entries":[{"path":"/mine"}]}"#),
        ("agents.json", r#"{"entries":[{"path":"/mine"}]}"#),
        ("hooks.json", r#"{"mine":{"Stop":[]}}"#),
        ("GEMINI.md", "mine"),
        ("AGENTS.md", "mine"),
        (
            "mcp_config.json",
            r#"{"mcpServers":{"mine":{"command":"x"}}}"#,
        ),
    ];
    for (name, text) in agy_files {
        fs::write(config.join(name), text).unwrap();
    }
    fs::write(home.join(".gemini/GEMINI.md"), "mine").unwrap();

    let cases: [(HarnessKind, PathBuf, &[&str]); 5] = [
        (
            HarnessKind::Claude,
            claude.clone(),
            &[
                "skills",
                "plugins",
                "agents",
                "commands",
                "rules",
                "workflows",
                "routines",
                "output-styles",
            ],
        ),
        (
            HarnessKind::Pi,
            home.join(".pi/agent"),
            &["skills", "packages", "extensions", "prompts"],
        ),
        (
            HarnessKind::Codex,
            home.join(".codex"),
            &["skills", "rules", "plugins"],
        ),
        (
            HarnessKind::Agy,
            config.clone(),
            &[
                "skills",
                "rules",
                "plugins",
                "workflows",
                "global_workflows",
            ],
        ),
        (
            HarnessKind::Freehand,
            home.join(".freehand"),
            &["skills", "commands"],
        ),
    ];
    for (kind, root, folders) in cases {
        for name in folders {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::write(root.join(name).join("mine"), "mine").unwrap();
        }
        let extra = match kind {
            HarnessKind::Claude => r#"[ "$(cat skills/h/hook.sh)" = hook ] || exit 20"#.to_owned(),
            HarnessKind::Agy => format!(
                r#"[ "$(cat mcp_config.json)" = '{{"mcpServers":{{}}}}' ] || exit 21
for f in skills.json rules.json plugins.json agents.json hooks.json; do
  [ "$(cat $f)" = '{{}}' ] || exit 22
  if {{ echo x > $f; }} 2>/dev/null; then exit 23; fi
done
[ -d projects ] || exit 24
for f in GEMINI.md AGENTS.md; do
  [ -e $f ] && [ ! -s $f ] || exit 28
  if {{ echo x > $f; }} 2>/dev/null; then exit 29; fi
done
if {{ echo x > workflows.json; }} 2>/dev/null; then exit 25; fi
[ -e '{gemini_md}' ] && [ ! -s '{gemini_md}' ] || exit 26
if {{ echo x > '{gemini_md}'; }} 2>/dev/null; then exit 27; fi"#,
                gemini_md = home.join(".gemini/GEMINI.md").display(),
            ),
            // The login is found and writable; the settings are the owner's and cannot be written or replaced
            // (Freehand writes them through a temporary file renamed over them); the owner's instructions are gone.
            HarnessKind::Freehand => format!(
                r#"[ "$FREEHAND_HOME" = "$PWD" ] || exit 30
echo '{{}}' > auth.json || exit 31
mkdir -p sessions/s1 || exit 32
[ "$(cat config.json)" = '{freehand_settings}' ] || exit 33
if {{ echo x > config.json; }} 2>/dev/null; then exit 34; fi
echo '{{}}' > .config.json.tmp || exit 35
if mv .config.json.tmp config.json 2>/dev/null; then exit 36; fi
[ -e AGENTS.md ] && [ ! -s AGENTS.md ] || exit 37
if {{ echo x > AGENTS.md; }} 2>/dev/null; then exit 38; fi"#
            ),
            _ => String::new(),
        };
        let script = format!(
            r#"cd '{root}' || exit 9
for d in {folders}; do
  [ -d "$d" ] || {{ echo "no $d"; exit 10; }}
  [ ! -e "$d/mine" ] || {{ echo "sees $d/mine"; exit 11; }}
  if {{ echo x > "$d/new"; }} 2>"$TMPDIR/err"; then echo "wrote $d/new"; exit 12; fi
  grep -q 'Read-only file system' "$TMPDIR/err" || {{ cat "$TMPDIR/err"; exit 13; }}
  if mkdir "$d/sub" 2>/dev/null; then echo "made $d/sub"; exit 14; fi
done
{extra}"#,
            root = root.display(),
            folders = folders.join(" "),
        );
        let mut spec = host.spec(&dir, &script, SandboxConfig::default());
        spec.harness = kind;
        spec.seat = Some(SeatMounts {
            mask_harness_personal: true,
            ..SeatMounts::default()
        });
        let prepared = prepare(&spec).unwrap();
        let argv = &prepared.argv;
        for name in folders {
            let path = root.join(name);
            let tmpfs = pos(argv, mount_dst("--tmpfs", &path));
            let ro = pos(argv, mount_dst("--remount-ro", &path));
            assert!(
                tmpfs.len() == 1 && ro.len() == 1,
                "{kind:?} {name}: {argv:?}"
            );
            assert!(tmpfs[0] < ro[0], "{kind:?} {name}");
            if kind == HarnessKind::Agy {
                assert!(
                    pos(argv, mount("--ro-bind-fd", &config))[0] < tmpfs[0],
                    "config/ locked before {name} is masked on top"
                );
            }
        }
        if kind == HarnessKind::Claude {
            let hook = pos(
                argv,
                mount("--ro-bind-fd", &claude.join("skills/h/hook.sh")),
            )[0];
            let skills = claude.join("skills");
            assert!(pos(argv, mount_dst("--tmpfs", &skills))[0] < hook);
            assert!(hook < pos(argv, mount_dst("--remount-ro", &skills))[0]);
        }
        assert_ok(&run_boxed(&prepared));
        for name in folders {
            let path = root.join(name);
            assert!(path.join("mine").exists(), "{kind:?} {name}");
            assert!(
                !path.join("new").exists() && !path.join("sub").exists(),
                "{kind:?} {name}"
            );
        }
    }
    for (name, text) in agy_files {
        assert_eq!(fs::read_to_string(config.join(name)).unwrap(), text);
    }
    assert!(!config.join("workflows.json").exists());
    assert_eq!(
        fs::read_to_string(home.join(".gemini/GEMINI.md")).unwrap(),
        "mine"
    );

    // A seat-less agy box is as before: the owner's entries, read-only.
    let script = format!(
        r#"cd '{config}' && [ -e skills/mine ] && [ -e global_workflows/mine ] && grep -q mine mcp_config.json || exit 1
if {{ echo x > skills/new; }} 2>/dev/null; then exit 2; fi"#,
        config = config.display(),
    );
    let mut spec = host.spec(&dir, &script, SandboxConfig::default());
    spec.harness = HarnessKind::Agy;
    let prepared = prepare(&spec).unwrap();
    // It still gets the state remount, but no harness-specific masks.
    assert_eq!(
        pos(&prepared.argv, |w| w[0] == "--remount-ro"),
        pos(&prepared.argv, mount_dst("--remount-ro", &host.state))
    );
    assert_ok(&run_boxed(&prepared));
}

/// Task i8 (chief note a): a seat's overlays win over what its box would otherwise show at their destinations: pi's
/// empty-form `mcp.json`, and a skill folder inside codex's read-only `skills/` mask, which gets its mount point before
/// the mask is made read-only. Each overlay is read-only and the host keeps the owner's files. An overlay whose source
/// is not a seat path, or whose destination is not below home, is refused.
#[test]
fn real_bwrap_seat_overlays_cover_masks_and_empty_forms_read_only() {
    let host = Host::new();
    let dir = host.work("proj");
    let runtime = host.state.join("agents/a/seat-runtime");
    let skill = host.state.join("skills/s1");
    fs::create_dir_all(&runtime).unwrap();
    fs::create_dir_all(&skill).unwrap();
    let seat_mcps = r#"{"mcpServers":{"seat":{"command":"y"}}}"#;
    fs::write(runtime.join("mcp.json"), seat_mcps).unwrap();
    fs::write(skill.join("SKILL.md"), "seat").unwrap();
    let pi_mcp = host.home.join(".pi/agent/mcp.json");
    let owners_mcps = r#"{"mcpServers":{"mine":{"command":"x"}}}"#;
    fs::create_dir_all(pi_mcp.parent().unwrap()).unwrap();
    fs::write(&pi_mcp, owners_mcps).unwrap();
    let codex_skills = host.home.join(".codex/skills");
    fs::create_dir_all(codex_skills.join("mine")).unwrap();
    fs::write(codex_skills.join("mine/SKILL.md"), "mine").unwrap();

    let cases = [
        (
            HarnessKind::Pi,
            (runtime.join("mcp.json"), pi_mcp.clone()),
            format!(
                r#"[ "$(cat '{mcp}')" = '{seat_mcps}' ] || exit 10
if {{ echo x > '{mcp}'; }} 2>/dev/null; then exit 11; fi"#,
                mcp = pi_mcp.display(),
            ),
        ),
        (
            HarnessKind::Codex,
            (skill.clone(), codex_skills.join("s1")),
            format!(
                r#"cd '{skills}' || exit 9
[ "$(cat s1/SKILL.md)" = seat ] || exit 12
[ ! -e mine ] || exit 13
if {{ echo x > s1/SKILL.md; }} 2>/dev/null; then exit 14; fi
if mkdir new 2>/dev/null; then exit 15; fi"#,
                skills = codex_skills.display(),
            ),
        ),
    ];
    for (kind, overlay, script) in cases {
        let mut spec = host.spec(&dir, &script, SandboxConfig::default());
        spec.harness = kind;
        spec.seat = Some(SeatMounts {
            mask_harness_personal: true,
            overlays: vec![overlay],
            ..SeatMounts::default()
        });
        assert_ok(&run_boxed(&prepare(&spec).unwrap()));
    }
    assert_eq!(fs::read_to_string(&pi_mcp).unwrap(), owners_mcps);
    assert_eq!(fs::read_to_string(skill.join("SKILL.md")).unwrap(), "seat");
    assert!(!codex_skills.join("s1").exists());

    let ssh = host.home.join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    for (src, dst) in [
        (ssh.clone(), host.home.join(".pi/agent/skills/x")),
        (runtime.join("mcp.json"), PathBuf::from("/etc/atm-mcp.json")),
        (runtime.join("mcp.json"), host.home.join("a/../.bashrc")),
    ] {
        let mut spec = host.spec(&dir, "true", SandboxConfig::default());
        spec.harness = HarnessKind::Pi;
        spec.seat = Some(SeatMounts {
            overlays: vec![(src.clone(), dst.clone())],
            ..SeatMounts::default()
        });
        assert!(
            matches!(prepare(&spec), Err(SandboxError::ForbiddenPath { .. })),
            "{} -> {}",
            src.display(),
            dst.display()
        );
    }
}

/// Every lock, mask, private tmpfs, empty-form file, seat overlay, and intermediate directory
/// whose mount point inside the box sits below a host bind that can detach on host rename appears
/// in `watch_locks` with its host backing path and exact `(dev, ino)`. Mounts inside a private
/// tmpfs (such as `~/.gemini/GEMINI.md` or a skill overlay inside Codex's `skills/` mask) do not.
#[test]
fn watch_locks_covers_all_harness_locks_under_host_rw_parents_and_skips_private_tmpfs() {
    use std::os::unix::fs::MetadataExt;

    let host = Host::new();
    let dir = host.work("proj");
    fs::create_dir_all(dir.join(".git")).unwrap();
    fs::write(dir.join(".git/config"), "[core]\n").unwrap();

    let assert_watched =
        |prepared: &PreparedSandbox, expected: &[PathBuf], excluded: &[PathBuf]| {
            if !prepared.watch_locks.is_empty() {
                assert!(
                    prepared.watch_locks.iter().any(|w| w.box_path.is_some()),
                    "watch_locks has no real mount point (box_path: Some): {:?}",
                    prepared.watch_locks
                );
                for inter in prepared.watch_locks.iter().filter(|w| w.box_path.is_none()) {
                    assert!(
                        prepared.watch_locks.iter().any(|leaf| {
                            leaf.box_path.is_some()
                                && leaf.path != inter.path
                                && leaf.path.starts_with(&inter.path)
                        }),
                        "watched intermediate {} has no real leaf mount under it: {:?}",
                        inter.path.display(),
                        prepared.watch_locks
                    );
                }
            }
            for path in expected {
                let found = prepared
                    .watch_locks
                    .iter()
                    .find(|w| &w.path == path)
                    .unwrap_or_else(|| {
                        panic!(
                            "missing watch lock {} in {:?}",
                            path.display(),
                            prepared.watch_locks
                        )
                    });
                let meta = fs::symlink_metadata(path).unwrap();
                assert_eq!(
                    (found.dev, found.ino),
                    (meta.dev(), meta.ino()),
                    "inode mismatch for {}",
                    path.display()
                );
            }
            for path in excluded {
                assert!(
                    !prepared.watch_locks.iter().any(|w| &w.path == path),
                    "unexpected watch lock {} in {:?}",
                    path.display(),
                    prepared.watch_locks
                );
            }
        };

    // 1. Claude: settings, nested hook script + its intermediate dir, shell-snapshots, projects,
    //    projects/<own>/memory, and git locks + `.git` intermediate dir.
    let claude = host.home.join(".claude");
    fs::create_dir_all(claude.join("bin")).unwrap();
    fs::write(claude.join("bin/guard"), "#!/bin/sh\n").unwrap();
    fs::write(
        claude.join("settings.json"),
        r#"{"statusLine":{"command":"$CLAUDE_CONFIG_DIR/bin/guard"}}"#,
    )
    .unwrap();
    let encoded: String = dir
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let mut spec = host.spec(&dir, "true", SandboxConfig::default());
    spec.harness = HarnessKind::Claude;
    let prepared = prepare(&spec).unwrap();
    assert_watched(
        &prepared,
        &[
            claude.join("settings.json"),
            claude.join("bin"),
            claude.join("bin/guard"),
            claude.join("shell-snapshots"),
            claude.join("session-env"),
            claude.join("projects"),
            claude.join("projects").join(&encoded).join("memory"),
            dir.join(".git"),
            dir.join(".git/config"),
            dir.join(".git/hooks"),
            dir.join(".git/commondir"),
            dir.join(".git/config.worktree"),
        ],
        &[claude.clone(), claude.join(".credentials.json")],
    );

    let assert_box_path = |prepared: &PreparedSandbox, path: &Path, expected: Option<&Path>| {
        let found = prepared
            .watch_locks
            .iter()
            .find(|w| w.path == path)
            .unwrap_or_else(|| {
                panic!(
                    "missing watch lock {} in {:?}",
                    path.display(),
                    prepared.watch_locks
                )
            });
        assert_eq!(
            found.box_path.as_deref(),
            expected,
            "unexpected box_path for {}",
            path.display()
        );
    };
    assert_box_path(&prepared, &claude.join("bin"), None);
    assert_box_path(
        &prepared,
        &claude.join("bin/guard"),
        Some(&claude.join("bin/guard")),
    );
    assert_box_path(
        &prepared,
        &claude.join("settings.json"),
        Some(&claude.join("settings.json")),
    );
    assert_box_path(&prepared, &dir.join(".git"), None);
    assert_box_path(
        &prepared,
        &dir.join(".git/config"),
        Some(&dir.join(".git/config")),
    );

    // 2. Pi with relocated auth_dir + seat personal masks + seat mcp.json overlay:
    //    watch paths must be the host backing paths under `pi_auth`, not `~/.pi`.
    //    Custom login roots cannot sit under /tmp, even inside a fake home.
    let pi_accounts = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let pi_auth = fs::canonicalize(pi_accounts.path()).unwrap().join("pi-b");
    fs::create_dir_all(pi_auth.join("agent")).unwrap();
    let runtime = host.state.join("agents/a/seat-runtime");
    fs::create_dir_all(&runtime).unwrap();
    let seat_mcp = runtime.join("mcp.json");
    fs::write(&seat_mcp, r#"{"mcpServers":{"s":{"command":"true"}}}"#).unwrap();
    let mut spec = host.spec(
        &dir,
        "true",
        SandboxConfig {
            auth_dir: Some(pi_auth.clone()),
            ..Default::default()
        },
    );
    spec.harness = HarnessKind::Pi;
    spec.seat = Some(SeatMounts {
        mask_harness_personal: true,
        overlays: vec![(seat_mcp, host.home.join(".pi/agent/mcp.json"))],
        ..Default::default()
    });
    let prepared = prepare(&spec).unwrap();
    assert_watched(
        &prepared,
        &[
            pi_auth.join("agent"),
            pi_auth.join("agent/settings.json"),
            pi_auth.join("agent/AGENTS.md"),
            pi_auth.join("agent/skills"),
            pi_auth.join("agent/mcp.json"),
        ],
        &[
            host.home.join(".pi/agent/settings.json"),
            host.home.join(".pi/agent/mcp.json"),
        ],
    );
    // Relocated Pi locks carry the host backing path in `path` and `~/.pi/...` in `box_path` for
    // real protected mounts, while watched intermediate dirs like `agent/` have `box_path: None`.
    assert_box_path(&prepared, &pi_auth.join("agent"), None);
    assert_box_path(
        &prepared,
        &pi_auth.join("agent/mcp.json"),
        Some(&host.home.join(".pi/agent/mcp.json")),
    );

    // 3. Codex seat: config.toml, shell_snapshots, and skills mask watched; skill overlay inside
    //    the private `skills/` tmpfs is not watched.
    let codex = host.home.join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let skill_dir = host.state.join("skills/s1");
    fs::create_dir_all(&skill_dir).unwrap();
    let mut spec = host.spec(&dir, "true", SandboxConfig::default());
    spec.harness = HarnessKind::Codex;
    spec.seat = Some(SeatMounts {
        mask_harness_personal: true,
        overlays: vec![(skill_dir, codex.join("skills/s1"))],
        ..Default::default()
    });
    let prepared = prepare(&spec).unwrap();
    assert_watched(
        &prepared,
        &[
            codex.join("config.toml"),
            codex.join("hooks.json"),
            codex.join("shell_snapshots"),
            codex.join("skills"),
            codex.join("AGENTS.md"),
        ],
        &[codex.join("skills/s1")],
    );

    // 4. Freehand: config.json, AGENTS.md, hooks, and nested hook script + parent dir watched.
    let freehand = host.home.join(".freehand");
    fs::create_dir_all(freehand.join("scripts")).unwrap();
    fs::write(freehand.join("scripts/hook.sh"), "#!/bin/sh\n").unwrap();
    fs::write(
        freehand.join("config.json"),
        r#"{"hooks":{"pre_tool":["$FREEHAND_HOME/scripts/hook.sh"]}}"#,
    )
    .unwrap();
    let mut spec = host.spec(&dir, "true", SandboxConfig::default());
    spec.harness = HarnessKind::Freehand;
    let prepared = prepare(&spec).unwrap();
    assert_watched(
        &prepared,
        &[
            freehand.join("config.json"),
            freehand.join("AGENTS.md"),
            freehand.join("hooks"),
            freehand.join("scripts"),
            freehand.join("scripts/hook.sh"),
        ],
        &[freehand.join("auth.json")],
    );

    assert_box_path(&prepared, &freehand.join("scripts"), None);
    assert_box_path(
        &prepared,
        &freehand.join("scripts/hook.sh"),
        Some(&freehand.join("scripts/hook.sh")),
    );

    // 5. Agy seat: antigravity-cli locks AND present personal masks/empty-forms/overlays under
    //    `~/.gemini/config/` (host read-only bind) are watched without listing `config/`;
    //    `~/.gemini/config/` itself, non-personal entries inside it, and `~/.gemini/GEMINI.md`
    //    (on the private home tmpfs) are not watched.
    let agy_cli = host.home.join(".gemini/antigravity-cli");
    let agy_cfg = host.home.join(".gemini/config");
    fs::create_dir_all(&agy_cli).unwrap();
    fs::create_dir_all(agy_cfg.join("skills")).unwrap();
    fs::write(agy_cfg.join("mcp_config.json"), r#"{"mcpServers":{}}"#).unwrap();
    fs::write(agy_cfg.join("config.json"), "{}").unwrap();
    fs::write(host.home.join(".gemini/GEMINI.md"), "personal").unwrap();
    let agy_seat_mcp = runtime.join("mcp_config.json");
    fs::write(
        &agy_seat_mcp,
        r#"{"mcpServers":{"seat":{"command":"true"}}}"#,
    )
    .unwrap();
    for overlays in [
        vec![],
        vec![(agy_seat_mcp, agy_cfg.join("mcp_config.json"))],
    ] {
        let mut spec = host.spec(&dir, "true", SandboxConfig::default());
        spec.harness = HarnessKind::Agy;
        spec.seat = Some(SeatMounts {
            mask_harness_personal: true,
            overlays,
            ..Default::default()
        });
        let prepared = prepare(&spec).unwrap();
        assert_watched(
            &prepared,
            &[
                agy_cli.join("settings.json"),
                agy_cli.join("skills"),
                agy_cfg.join("skills"),
                agy_cfg.join("mcp_config.json"),
            ],
            &[
                agy_cfg.clone(),
                agy_cfg.join("config.json"),
                host.home.join(".gemini/GEMINI.md"),
            ],
        );
        assert_box_path(
            &prepared,
            &agy_cfg.join("mcp_config.json"),
            Some(&agy_cfg.join("mcp_config.json")),
        );
    }

    // 6. Prepare-time invariant across every (harness, plain/seat) layout: any non-empty
    //    `watch_locks` must keep at least one real protected mount point (`box_path: Some(_)`) so
    //    `verify_mountinfo` never fails closed with `checked_any == false` on a sibling overflow.
    fs::create_dir_all(host.home.join(".pi/agent")).unwrap();
    for harness in [
        HarnessKind::Claude,
        HarnessKind::Pi,
        HarnessKind::Codex,
        HarnessKind::Agy,
        HarnessKind::Freehand,
    ] {
        for mask_personal in [false, true] {
            let mut spec = host.spec(&dir, "true", SandboxConfig::default());
            spec.harness = harness;
            spec.seat = mask_personal.then(|| SeatMounts {
                mask_harness_personal: true,
                ..Default::default()
            });
            let prepared = prepare(&spec).unwrap();
            assert!(
                !prepared.watch_locks.is_empty(),
                "{harness:?} (seat={mask_personal}) unexpectedly had empty watch_locks"
            );
            assert_watched(&prepared, &[], &[]);
        }
    }
}
