//! Shared process and state fixtures for daemon integration tests.

#![allow(dead_code)] // Each integration test binary uses a different subset.

use atm_cli::client::{self, CallError};
use atm_core::paths::Paths;
use atm_core::procid::ProcId;
use atm_core::registry::Record;
use atmd::launcher::{Report, Spec};
use atmd::procid::{Held, ProcIdExt};
use atmd::registry::Registry;
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Stands in for `bwrap`, so every start runs the whole of `atm_sandbox::prepare` without a user namespace.
pub const FAKE_BWRAP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin/fake-bwrap");

pub const DISABLED_HARNESSES: &[&str] = &[
    #[cfg(not(feature = "pi"))]
    "pi",
    #[cfg(not(feature = "codex"))]
    "codex",
    #[cfg(not(feature = "agy"))]
    "agy",
    #[cfg(not(feature = "freehand"))]
    "freehand",
];

/// Installs executables in a single-threaded child process so no concurrent test `fork()` in this
/// test runner can inherit a writable fd to a fresh executable inode and trigger `ETXTBSY` on `exec`.
pub fn copy_executables(pairs: &[(&Path, &Path)]) {
    if pairs.is_empty() {
        return;
    }
    let mut command = Command::new("/bin/sh");
    command
        .stdin(Stdio::null())
        .arg("-c")
        .arg(
            r#"set -eu
while [ "$#" -ge 2 ]; do
    rm -f "$2"
    cp "$1" "$2"
    shift 2
done"#,
        )
        .arg("copy-executables");
    for (src, dst) in pairs {
        command.arg(src).arg(dst);
    }
    let status = command.status().unwrap();
    assert!(status.success(), "copy_executables failed: {status}");
}

pub fn copy_executable(src: &Path, dst: &Path) {
    copy_executables(&[(src, dst)]);
}

/// Writes an executable file in a single-threaded child process so no concurrent test `fork()` can
/// inherit a writable fd to the executable inode (`ETXTBSY` on `exec`).
pub fn write_executable(dst: &Path, content: &[u8], mode: u32) {
    let parent = dst.parent().unwrap();
    let mut stage = tempfile::NamedTempFile::new_in(parent).unwrap();
    stage.write_all(content).unwrap();
    let stage = stage.into_temp_path();
    let status = Command::new("/bin/sh")
        .stdin(Stdio::null())
        .arg("-c")
        .arg(r#"set -eu; rm -f "$2"; cp "$1" "$2"; chmod "$3" "$2""#)
        .arg("write-executable")
        .arg(&stage)
        .arg(dst)
        .arg(format!("{mode:o}"))
        .status()
        .unwrap();
    assert!(
        status.success(),
        "write_executable failed for {}: {status}",
        dst.display()
    );
}

pub fn agent_id(text: &str) -> atm_core::id::AgentId {
    text.parse().unwrap()
}

/// The local time expected in a delivered header for a stored millisecond timestamp.
pub fn sent_time(at: u64) -> String {
    jiff::Timestamp::from_millisecond(i64::try_from(at).unwrap())
        .unwrap()
        .to_zoned(jiff::tz::TimeZone::system())
        .strftime("%a %-d %b %H:%M")
        .to_string()
}

pub struct Sandbox {
    /// The folder agents work in. It also holds `bin/` (the fake harnesses) and the log.
    pub dir: tempfile::TempDir,
    pub paths: Paths,
    pub log: PathBuf,
    scripted: bool,
    /// The state folder and the daemon's `HOME`. Outside `dir`: no box is given a folder that holds either.
    private: tempfile::TempDir,
}

impl Sandbox {
    pub fn new() -> Self {
        Self::with_fake(false)
    }

    pub fn scripted() -> Self {
        Self::with_fake(true)
    }

    fn with_fake(scripted: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let private = tempfile::tempdir().unwrap();
        let paths = Paths::at(private.path().join("home"));
        // Every harness's default login folder, so no start reads or writes the real ones.
        for login in [
            ".claude",
            ".pi/agent",
            ".codex",
            ".gemini/antigravity-cli",
            ".freehand",
        ] {
            fs::create_dir_all(private.path().join("user-home").join(login)).unwrap();
        }
        let log = dir.path().join("log");
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let fakes: &[(&str, &[&str])] = if scripted {
            &[
                ("fake-agent", &["claude", "pi"]),
                ("fake-freehand", &["freehand"]),
            ]
        } else {
            &[(
                "fake-harness",
                &["claude", "pi", "codex", "agy", "freehand"],
            )]
        };
        let mut copies = Vec::new();
        for (fake, harnesses) in fakes {
            let fake = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/bin")
                .join(fake);
            for harness in *harnesses {
                copies.push((fake.clone(), bin.join(harness)));
            }
        }
        let pairs: Vec<(&Path, &Path)> = copies
            .iter()
            .map(|(src, dst)| (src.as_path(), dst.as_path()))
            .collect();
        copy_executables(&pairs);
        Self {
            dir,
            paths,
            log,
            scripted,
            private,
        }
    }

    /// The `HOME` every `atmd` of this sandbox runs with.
    pub fn user_home(&self) -> PathBuf {
        self.private.path().join("user-home")
    }

    fn fake_env(&self, command: &mut Command) {
        command.env("FAKE_LOG", &self.log);
        if self.scripted {
            command
                .env("FAKE_ATM", atm_exe())
                .env("ATM_CORE_HOME", &self.paths.root);
        }
    }

    pub fn atmd(&self, env: &[(&str, &str)]) -> Atmd {
        self.atmd_from(Path::new(env!("CARGO_BIN_EXE_atmd")), env)
    }

    pub fn atmd_from(&self, exe: &Path, env: &[(&str, &str)]) -> Atmd {
        self.spawn_atmd(exe, env, |_| {})
    }

    pub fn atmd_with(&self, env: &[(&str, &str)], configure: impl FnOnce(&mut Command)) -> Atmd {
        self.spawn_atmd(Path::new(env!("CARGO_BIN_EXE_atmd")), env, configure)
    }

    fn spawn_atmd(
        &self,
        exe: &Path,
        env: &[(&str, &str)],
        configure: impl FnOnce(&mut Command),
    ) -> Atmd {
        let mut path = self.dir.path().join("bin").into_os_string();
        if let Some(old_path) = std::env::var_os("PATH") {
            path.push(":");
            path.push(old_path);
        }
        let mut command = Command::new(exe);
        command
            .env("ATM_CORE_HOME", &self.paths.root)
            .env("PATH", path)
            .env("HOME", self.user_home())
            .env("ATM_CORE_BWRAP", FAKE_BWRAP)
            .stderr(Stdio::piped());
        self.fake_env(&mut command);
        // Last, so a test can replace any of the above.
        command.envs(env.iter().copied());
        configure(&mut command);
        let mut daemon = Atmd {
            child: command.spawn().unwrap(),
        };
        let socket = self.paths.socket();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = daemon.child.try_wait().unwrap() {
                panic!("atmd exited ({status}): {}", daemon.stderr());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "atmd did not listen on {socket:?}");
            // A reply proves reload finished; connect alone only proves bind happened.
            match client::call(&socket, "", Value::Null, remaining) {
                Err(CallError::Daemon(_)) => return daemon,
                Err(CallError::NotRunning(_)) => thread::sleep(Duration::from_millis(10)),
                other => panic!("atmd did not answer at {socket:?}: {other:?}"),
            }
        }
    }

    pub fn atm(&self, args: &[&str]) -> std::process::Output {
        Command::new(atm_exe())
            .args(args)
            .env("ATM_CORE_HOME", &self.paths.root)
            .current_dir(self.dir.path())
            .output()
            .unwrap()
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value, CallError> {
        client::call(
            &self.paths.socket(),
            method,
            params,
            Duration::from_secs(40),
        )
    }

    pub fn logged(&self, key: &str) -> Vec<String> {
        let prefix = format!("{key}: ");
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.strip_prefix(&prefix).map(str::to_owned))
            .collect()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let records = Registry::new(self.paths.clone()).all();
        let pids = self
            .logged("pid")
            .into_iter()
            .chain(self.logged("child"))
            .filter_map(|value| value.parse::<u32>().ok())
            .chain(
                records
                    .into_iter()
                    .flatten()
                    .map(|record| record.launcher.pid),
            );
        let mut marker = b"FAKE_LOG=".to_vec();
        marker.extend(self.log.as_os_str().as_bytes());
        for pid in pids {
            let Some(id) = ProcId::of(pid) else { continue };
            if fs::read(format!("/proc/{pid}/environ"))
                .is_ok_and(|env| env.split(|&byte| byte == 0).any(|entry| entry == marker))
            {
                // Recheck identity when opening the pidfd after reading the marker.
                if let Ok(Some(held)) = Held::open(id) {
                    let _ = held.signal(libc::SIGKILL);
                }
            }
        }
    }
}

/// The `atm` binary. It is the `atm` package's, so Cargo names no path for it here; it is built beside `atmd`.
fn atm_exe() -> PathBuf {
    let exe = Path::new(env!("CARGO_BIN_EXE_atmd")).with_file_name("atm");
    assert!(
        exe.is_file(),
        "{} is missing: run cargo build -p atm",
        exe.display()
    );
    exe
}

pub struct Atmd {
    pub child: Child,
}

impl Atmd {
    /// Reads the daemon's stderr once it has exited.
    pub fn stderr(&mut self) -> String {
        let mut output = String::new();
        if let Some(mut stderr) = self.child.stderr.take() {
            stderr.read_to_string(&mut output).unwrap();
        }
        output
    }
}

impl Drop for Atmd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn alive(pid: u32) -> bool {
    ProcId::of(pid).is_some()
}

pub fn gone_within(pid: u32, wait: Duration) -> bool {
    let start = Instant::now();
    while alive(pid) {
        let remaining = wait.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return false;
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
    true
}

/// Runs `atm-launcher` directly with a fake-harness spec and puts its record, so a test needs neither `start`
/// nor a watcher.
pub fn launch(sb: &Sandbox, id: &str, env: &[(&str, &str)]) -> Record {
    launch_with(sb, id, "claude", env)
}

/// Runs a scripted fake through the launcher, without starting atmd.
pub fn launch_scripted(sb: &Sandbox, id: &str, harness: &str) -> Record {
    assert!(sb.scripted);
    launch_with(sb, id, harness, &[])
}

fn launch_with(sb: &Sandbox, id: &str, harness: &str, env: &[(&str, &str)]) -> Record {
    fs::create_dir_all(sb.paths.agent(&agent_id(id))).unwrap();
    let spec = Spec {
        dir: sb.dir.path().to_path_buf(),
        argv: vec![sb
            .dir
            .path()
            .join("bin")
            .join(harness)
            .display()
            .to_string()],
        atm_core_home: None,
        input: sb.paths.input(&agent_id(id)),
        output: sb.paths.output(&agent_id(id)),
        grace_ms: 300,
        replacement: None,
        fds: Vec::new(),
        watch_locks: Vec::new(),
        bwrap_mount_sync: false,
        lock_kill_report: None,
        lock_watch_markers: None,
    };
    let mut command = Command::new(env!("CARGO_BIN_EXE_atm-launcher"));
    command
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    sb.fake_env(&mut command);
    let mut child = command.spawn().unwrap();
    let json = serde_json::to_vec(&spec).unwrap();
    child.stdin.take().unwrap().write_all(&json).unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    child.wait().unwrap();
    let Ok(Report::Started { launcher, agent }) = serde_json::from_str(&line) else {
        panic!("launch of {id} failed: {line}");
    };
    let record = Record {
        id: id.parse().unwrap(),
        harness: harness.to_owned(),
        model: None,
        effort: None,
        dir: spec.dir,
        wrapper: Vec::new(),
        args: Vec::new(),
        launcher,
        agent,
        input: spec.input,
        output: spec.output,
        manage: false,
        sandbox: Default::default(),
        unboxed: false,
        grants: Default::default(),
        seat: None,
        started_by: None,
        skills: Vec::new(),
        mcps: Vec::new(),
    };
    Registry::new(sb.paths.clone()).put(&record).unwrap();
    record
}
