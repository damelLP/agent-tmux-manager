//! The updater: one run, from the commit the owner named to new binaries that are proven live, or to the old
//! ones put back.
//!
//! What is built is fixed at the first step and cannot be changed after it. The checkout is one agents can write,
//! so nothing is ever run inside it: main is fetched from it into a bare repository of the updater's own (the
//! receiving side works out every object's id from its content, so a commit id names what the owner approved or
//! nothing), the commit must be main or behind it there, and it is written out from there into a folder no box
//! can write. Every later step reads only that folder.
//!
//! The steps that run the commit's code (its checks, its build, its `atm --version`) see a cleared environment:
//! a path, a temporary folder, where cargo and rustup keep their files, and a home folder of the updater's own
//! that holds nothing. So no variable of a live atm, no tmux or git variable and no session bus reaches the
//! tests, and a test that forgot to name its state folder finds an empty one, never the owner's. tmux's socket
//! folder and the runtime folder are the updater's own too: a tmux started with no socket named is a new server
//! there, not the owner's.
//!
//! No step can hold the lock for good: the steps before the swap have one time limit in all, and each call of
//! systemd after it has its own. A command still running at its limit is killed with all it started, and the
//! update ends as any failed one does.
//!
//! The updater holds no key or token, and none can reach a step: no agent socket or token variable survives
//! the cleared environment, and the empty home has no ssh keys, no git credentials and no netrc. One step uses
//! the network: `cargo fetch --locked` downloads the crates the lock file names from the public registry, as a
//! build by hand does, so a commit that adds a dependency still installs. Every step after it, the commit's
//! tests among them, runs with cargo told to stay offline.

use super::{ended_by, Job, Layout, Outcome, State, SERVICE};
use atm_protocol::{Body, Request, Response, VersionResult};
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// The binaries of one install, replaced together.
pub(super) const BINARIES: [&str; 3] = ["atm", "atmd", "atm-launcher"];

/// How many folders of kept binaries stay: the newest ones.
const KEPT: usize = 5;

/// How long one request to the daemon may take.
pub(super) const ASK_WAIT: Duration = Duration::from_secs(10);

/// A step's failure, in words for the outcome.
type Step<T = ()> = Result<T, String>;

/// The programs the updater runs, found once on its path before anything is changed.
pub(super) struct Tools {
    pub git: PathBuf,
    pub cargo: PathBuf,
    pub systemctl: PathBuf,
}

impl Tools {
    pub fn find(path: &OsStr) -> Step<Self> {
        Ok(Self {
            git: Self::find_one(path, "git")?,
            cargo: Self::find_one(path, "cargo")?,
            systemctl: Self::find_one(path, "systemctl")?,
        })
    }

    fn find_one(path: &OsStr, name: &str) -> Step<PathBuf> {
        std::env::split_paths(path)
            .map(|dir| dir.join(name))
            .find(|file| {
                file.is_absolute()
                    && fs::metadata(file)
                        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
            .ok_or_else(|| format!("{name} is not on the updater's PATH"))
    }
}

/// How the daemon is asked whether it is up.
pub(super) struct Health {
    pub every: Duration,
    pub within: Duration,
    /// How long one request to the daemon may take.
    pub answer: Duration,
}

pub(super) struct Updater {
    pub job: Job,
    pub layout: Layout,
    /// The folder of the live binaries.
    pub install: PathBuf,
    pub tools: Tools,
    /// Where cargo keeps its cache and rustup its toolchains: all the commit's code is given of the owner's home.
    pub cargo_home: PathBuf,
    pub rustup_home: PathBuf,
    pub path: OsString,
    pub health: Health,
    /// How long the steps before the swap may take in all.
    pub prepare_within: Duration,
    /// How long one call of systemd may take.
    pub systemctl_within: Duration,
    pub log: Log,
}

impl Updater {
    /// Runs the update to its end and returns what came of it. The outcome file says where the run is at every
    /// step, so a run that dies leaves that behind.
    pub fn run(&mut self, mut outcome: Outcome) -> Outcome {
        self.log.say(&format!(
            "update to {} from {}",
            self.job.commit,
            self.job.repo.display()
        ));
        self.log.until = Instant::now() + self.prepare_within;
        let (state, reason) = match self.prepare(&mut outcome) {
            Err(reason) => (State::NotInstalled, Some(reason)),
            Ok(kept) => match self.switch(&mut outcome) {
                Ok(()) => (State::Live, None),
                Err(reason) => {
                    self.log.say(&format!("failed: {reason}"));
                    let back = self.put_back(&mut outcome, &kept);
                    (State::RolledBack, Some(format!("{reason}; {back}")))
                }
            },
        };
        outcome.state = state;
        outcome.reason = reason;
        outcome
    }

    /// Everything before a live binary is touched: the commit written out, checked and built, and the live
    /// binaries kept. Returns the folder they are kept in.
    fn prepare(&mut self, outcome: &mut Outcome) -> Step<PathBuf> {
        self.step(outcome, "snapshot");
        // Nothing an earlier run's code left behind is there for this one.
        for own in [
            self.layout.home(),
            self.layout.tmux(),
            self.layout.runtime(),
        ] {
            remove_dir(&own)?;
            private_dir(&own)?;
        }
        self.snapshot()?;
        let src = self.layout.src();
        outcome.version = Some(manifest_version(&src)?);

        self.step(outcome, "fetch");
        self.fetch()?;

        self.step(outcome, "checks");
        self.cargo_step("cargo fmt", &["fmt", "--all", "--check"], None)?;
        self.cargo_step(
            "cargo clippy",
            &[
                "clippy",
                "--workspace",
                "--all-targets",
                "--locked",
                "--offline",
                "--",
                "-D",
                "warnings",
            ],
            None,
        )?;
        self.cargo_step(
            "cargo test",
            &[
                "test",
                "--workspace",
                "--locked",
                "--offline",
                "--no-fail-fast",
            ],
            None,
        )?;

        self.step(outcome, "build");
        let stage = self.layout.stage();
        remove_dir(&stage)?;
        let root = stage.display().to_string();
        let commit = self.job.commit.to_string();
        self.cargo_step(
            "cargo install",
            &[
                "install",
                "--locked",
                "--offline",
                "--path",
                ".",
                "--root",
                &root,
            ],
            Some(&commit),
        )?;
        let staged = stage.join("bin");
        for name in BINARIES {
            if !staged.join(name).is_file() {
                return Err(format!("the build did not make {name}"));
            }
        }
        // The staged binary says itself which commit it is: the stamp is in what will be installed.
        let mut says = self.sealed(&staged.join("atm"), &src);
        says.arg("--version");
        let said = self.log.output(says)?;
        if !said.contains(self.job.commit.as_str()) {
            return Err(format!(
                "the built atm does not say it is {}",
                self.job.commit
            ));
        }

        self.step(outcome, "keep");
        let kept = self.layout.kept(&self.job.commit);
        private_dir(&kept)?;
        for name in BINARIES {
            let live = self.install.join(name);
            fs::copy(&live, kept.join(name))
                .map_err(|e| format!("cannot keep {}: {e}", live.display()))?;
        }
        self.log
            .say(&format!("kept the live binaries in {}", kept.display()));
        self.prune_kept(&kept);
        Ok(kept)
    }

    /// The new binaries in, the daemon restarted, and the daemon saying it is the commit.
    fn switch(&mut self, outcome: &mut Outcome) -> Step {
        self.step(outcome, "swap");
        outcome.swapped = true;
        self.save(outcome);
        self.place(&self.layout.stage().join("bin"))?;
        self.step(outcome, "restart");
        self.restart()?;
        self.step(outcome, "health");
        let commit = self.job.commit.to_string();
        self.healthy(|running| running.commit.as_deref() == Some(commit.as_str()))
            .map_err(|seen| format!("after the restart atmd did not say it is {commit} ({seen})"))
    }

    /// The kept binaries back in and, if the daemon was restarted onto the new ones, restarted again. Returns
    /// what to say of it.
    fn put_back(&mut self, outcome: &mut Outcome, kept: &Path) -> String {
        // A swap that failed half-way never reached the restart: the daemon still runs what it ran.
        let restarted = outcome.step != "swap";
        self.step(outcome, "rollback");
        let back = self.place(kept).and_then(|()| {
            if restarted {
                self.restart()?;
            }
            self.healthy(|_| true)
        });
        match back {
            Ok(()) => {
                outcome.swapped = false;
                "the kept binaries are back and atmd answers".to_owned()
            }
            Err(why) => format!(
                "THE ROLLBACK FAILED ({why}): copy the binaries in {} to {} and restart atmd",
                kept.display(),
                self.install.display()
            ),
        }
    }

    /// Removes the oldest folders of kept binaries, so that [`KEPT`] stay. Never `current`, the one this run
    /// made and may yet put back: it is counted and not compared, because the clock that dates the others may
    /// have been set back since. Only folders: nothing else there is the updater's.
    fn prune_kept(&mut self, current: &Path) {
        let Ok(found) = fs::read_dir(self.layout.all_kept()) else {
            return;
        };
        let mut others: Vec<(SystemTime, PathBuf)> = found
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter(|entry| entry.path() != current)
            .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
            .collect();
        others.sort();
        for (_, old) in others.iter().rev().skip(KEPT.saturating_sub(1)) {
            match fs::remove_dir_all(old) {
                Ok(()) => self.log.say(&format!("removed {}", old.display())),
                // Not worth failing an update over: it is tried again at the next one.
                Err(error) => self
                    .log
                    .say(&format!("cannot remove {}: {error}", old.display())),
            }
        }
    }

    /// Main fetched into the updater's own repository, the commit checked to be on it, and written out.
    fn snapshot(&mut self) -> Step {
        let repo = self.layout.repo();
        if !repo.join("HEAD").is_file() {
            let mut init = self.git();
            init.args(["init", "--quiet", "--bare"]).arg(&repo);
            self.log.run("git init", init)?;
        }
        let git_dir = || {
            let mut arg = OsString::from("--git-dir=");
            arg.push(&repo);
            arg
        };
        let mut fetch = self.git();
        fetch
            .arg(git_dir())
            .args(["fetch", "--quiet", "--no-tags", "--force"])
            .arg(file_url(&self.job.repo))
            .arg("+refs/heads/main:refs/update/main");
        self.log.run("git fetch of main", fetch)?;

        let commit = self.job.commit.to_string();
        let not_on_main = || format!("{commit} is not a commit on main");
        // A commit itself, not a tag that names one: agents can write the checkout, and a main that names a
        // tag is fetched like any other.
        let mut kind = self.git();
        kind.arg(git_dir()).args(["cat-file", "-t", &commit]);
        if self.log.output(kind).map_err(|_| not_on_main())?.trim() != "commit" {
            return Err(not_on_main());
        }
        // Only main's history was fetched, so the id of a commit on another branch or of anything else in the
        // checkout names nothing here; a commit main no longer holds is known and is no ancestor.
        let mut on_main = self.git();
        on_main
            .arg(git_dir())
            .args(["merge-base", "--is-ancestor", &commit, "refs/update/main"]);
        self.log
            .run("git merge-base", on_main)
            .map_err(|_| not_on_main())?;

        let src = self.layout.src();
        remove_dir(&src)?;
        private_dir(&src)?;
        // No index of an earlier run: every file of the commit is written, and nothing else.
        match fs::remove_file(repo.join("index")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => (),
        }
        let mut work_tree = OsString::from("--work-tree=");
        work_tree.push(&src);
        let mut export = self.git();
        export
            .arg(git_dir())
            .arg(work_tree)
            .args(["checkout", "--quiet", "--force", &commit, "--", "."]);
        self.log.run("git checkout of the commit", export)
    }

    /// The one step that may use the network: every crate the lock file names, into cargo's cache.
    fn fetch(&mut self) -> Step {
        let mut cargo = self.sealed(&self.tools.cargo, &self.layout.src());
        cargo.env_remove("CARGO_NET_OFFLINE");
        cargo.args(["fetch", "--locked"]);
        self.log.run("cargo fetch", cargo)
    }

    /// One cargo step in the written-out commit, offline. `stamp`: the commit the build is to carry.
    fn cargo_step(&mut self, name: &str, args: &[&str], stamp: Option<&str>) -> Step {
        let mut cargo = self.sealed(&self.tools.cargo, &self.layout.src());
        cargo.args(args);
        if let Some(commit) = stamp {
            cargo.env("ATM_BUILD_COMMIT", commit);
        }
        self.log.run(name, cargo)
    }

    /// A command that runs the commit's own code or its tools: nothing of this process's environment but what
    /// is named here.
    fn sealed(&self, program: &Path, dir: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(dir)
            .env_clear()
            .env("HOME", self.layout.home())
            .env("CARGO_HOME", &self.cargo_home)
            .env("RUSTUP_HOME", &self.rustup_home)
            .env("PATH", &self.path)
            .env("TMPDIR", "/tmp")
            .env("TMUX_TMPDIR", self.layout.tmux())
            .env("XDG_RUNTIME_DIR", self.layout.runtime())
            .env("CARGO_TARGET_DIR", self.layout.target())
            .env("CARGO_NET_OFFLINE", "true");
        command
    }

    /// Git on the updater's own repository, never inside the checkout, never asking for a password, and with
    /// none of the owner's git settings: the empty home has none.
    fn git(&self) -> Command {
        let mut git = Command::new(&self.tools.git);
        git.current_dir(self.layout.dir())
            .env_clear()
            .env("HOME", self.layout.home())
            .env("PATH", &self.path)
            .env("GIT_TERMINAL_PROMPT", "0");
        git
    }

    /// Replaces each live binary by the one of that name in `from`, by rename: a running one keeps its file.
    fn place(&mut self, from: &Path) -> Step {
        for name in BINARIES {
            let live = self.install.join(name);
            let next = self.install.join(format!(".{name}.update"));
            fs::copy(from.join(name), &next)
                .and_then(|_| fs::rename(&next, &live))
                .map_err(|e| format!("cannot replace {}: {e}", live.display()))?;
        }
        self.log.say(&format!(
            "binaries from {} are in {}",
            from.display(),
            self.install.display()
        ));
        Ok(())
    }

    fn restart(&mut self) -> Step {
        // systemd is reached through this process's own session, which the sealed steps never see.
        let mut restart = Command::new(&self.tools.systemctl);
        restart.args(["--user", "restart", SERVICE]);
        self.log.until = Instant::now() + self.systemctl_within;
        self.log.run("systemctl restart", restart)
    }

    /// Waits until the service is active and the daemon's answer to `version` is `good`. `Err`: what was seen
    /// last.
    fn healthy(&mut self, good: impl Fn(&VersionResult) -> bool) -> Step {
        let deadline = Instant::now() + self.health.within;
        loop {
            let seen = match self.running() {
                Ok(running) if good(&running) => {
                    self.log.say(&format!(
                        "atmd answers: {}",
                        atm_core::build::describe(&running.version, running.commit.as_deref())
                    ));
                    return Ok(());
                }
                // The restart has returned, so whatever answers is what it started: no wait changes it.
                Ok(running) => {
                    return Err(format!(
                        "it says {}",
                        atm_core::build::describe(&running.version, running.commit.as_deref())
                    ))
                }
                Err(why) => why,
            };
            if Instant::now() >= deadline {
                return Err(seen);
            }
            thread::sleep(self.health.every);
        }
    }

    /// What the running daemon says it is, once systemd says the service is active.
    fn running(&self) -> Step<VersionResult> {
        let active = Command::new(&self.tools.systemctl)
            .args(["--user", "is-active", "--quiet", SERVICE])
            .stdin(Stdio::null())
            .process_group(0)
            .spawn()
            .and_then(|mut asked| ended_by(&mut asked, Instant::now() + self.systemctl_within));
        if !matches!(active, Ok(Some(status)) if status.success()) {
            return Err(format!("{SERVICE} is not active"));
        }
        match ask(&self.layout.socket(), "version", self.health.answer) {
            Ok(Body::Result(value)) => serde_json::from_value(value).map_err(|e| e.to_string()),
            Ok(Body::Error(error)) => Err(error.message),
            Err(error) => Err(format!("atmd does not answer: {error}")),
        }
    }

    fn step(&mut self, outcome: &mut Outcome, step: &str) {
        self.log.say(&format!("step: {step}"));
        outcome.step = step.to_owned();
        self.save(outcome);
    }

    fn save(&mut self, outcome: &Outcome) {
        if let Err(error) = outcome.save(&self.layout) {
            self.log.say(&format!("cannot write the outcome: {error}"));
        }
    }
}

/// Writes the run's end and has the daemon tell the owner. If the daemon is not there to ask, it tells at its
/// next start.
pub(super) fn finish(layout: &Layout, log: &mut Log, outcome: &Outcome) {
    log.say(&match &outcome.reason {
        Some(reason) => format!("{}: {reason}", outcome.state.words()),
        None => outcome.state.words().to_owned(),
    });
    log.say("channel bridges such as atm-wa are not updated");
    if let Err(error) = outcome.save(layout) {
        log.say(&format!("cannot write the outcome: {error}"));
    }
    match ask(&layout.socket(), "update.report", ASK_WAIT) {
        Ok(Body::Result(_)) => (),
        Ok(Body::Error(error)) => log.say(&format!("not reported: {}", error.message)),
        Err(error) => log.say(&format!("not reported: {error}")),
    }
}

/// `path` as a `file://` address, which git treats as a remote like any other: the objects come through its
/// transfer and are named by what they hold on arrival, whatever the checkout's own store borrows or points
/// to. git reads `%41` in such an address as `A`, so every byte that is not plainly part of a path is written
/// that way.
fn file_url(path: &Path) -> OsString {
    use std::os::unix::ffi::OsStrExt;
    let mut url = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url.into()
}

/// The version of the commit: its workspace's, as its manifest says.
fn manifest_version(src: &Path) -> Step<String> {
    let manifest = src.join("Cargo.toml");
    let unread = |why: String| format!("cannot read the version in the commit's Cargo.toml: {why}");
    let text = fs::read_to_string(&manifest).map_err(|e| unread(e.to_string()))?;
    let table: toml::Table = toml::from_str(&text).map_err(|e| unread(e.message().to_owned()))?;
    let of = |table: Option<&toml::Value>| {
        table
            .and_then(|t| t.get("package"))
            .and_then(|p| p.get("version"))
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
    };
    of(table.get("workspace"))
        .or_else(|| of(Some(&toml::Value::Table(table.clone()))))
        .ok_or_else(|| unread("it names none".to_owned()))
}

fn private_dir(dir: &Path) -> Step {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("cannot make {}: {e}", dir.display()))
}

fn remove_dir(dir: &Path) -> Step {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(format!("cannot clear {}: {e}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// One request to the daemon at `socket`, and its one reply line, within `within` in all. A daemon that is
/// bound but takes no callers holds a connect for as long as it likes, so the request is made on a thread of
/// its own. One that does not come back is left behind: it ends with the updater.
fn ask(socket: &Path, method: &str, within: Duration) -> io::Result<Body> {
    let (answer, answered) = mpsc::channel();
    let (socket, method) = (socket.to_path_buf(), method.to_owned());
    thread::Builder::new().spawn(move || {
        let _ = answer.send(ask_at(&socket, &method, within));
    })?;
    answered.recv_timeout(within).unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("no answer within {within:?}"),
        ))
    })
}

fn ask_at(socket: &Path, method: &str, within: Duration) -> io::Result<Body> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(within))?;
    stream.set_write_timeout(Some(within))?;
    let request = Request {
        id: "update".to_owned(),
        method: method.to_owned(),
        params: serde_json::json!({}),
    };
    let mut line = serde_json::to_vec(&request)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply)?;
    let response: Response = serde_json::from_str(&reply)?;
    Ok(response.body)
}

/// The run's log: what the updater did and everything its commands printed.
pub(super) struct Log {
    file: File,
    /// When the commands it runs must have ended.
    pub until: Instant,
}

impl Log {
    /// Opens the log to add to it: a second try of one commit follows the first.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .mode(0o600)
            .open(path)?;
        Ok(Self {
            file,
            until: Instant::now(),
        })
    }

    pub fn say(&mut self, text: &str) {
        let now = jiff::Timestamp::now().strftime("%Y-%m-%d %H:%M:%SZ");
        // A log that cannot be written must not stop the update: the outcome file still says what happened.
        let _ = writeln!(self.file, "[{now}] {text}");
    }

    /// Runs `command` with all it prints going to the log. `Err`: that it failed, in words.
    fn run(&mut self, name: &str, mut command: Command) -> Step {
        self.say(&format!("run: {command:?}"));
        let out = |file: &File| file.try_clone().map(Stdio::from);
        let until = self.until;
        let status = out(&self.file)
            .and_then(|stdout| Ok((stdout, out(&self.file)?)))
            .and_then(|(stdout, stderr)| {
                command
                    .stdin(Stdio::null())
                    .stdout(stdout)
                    .stderr(stderr)
                    .process_group(0)
                    .spawn()
            })
            .and_then(|mut child| ended_by(&mut child, until))
            .map_err(|e| format!("{name} could not run: {e}"))?;
        match status {
            Some(status) if status.success() => Ok(()),
            Some(status) => Err(format!("{name} failed ({status})")),
            None => Err(self.timed_out(name)),
        }
    }

    fn timed_out(&mut self, name: &str) -> String {
        self.say(&format!(
            "{name} was still running at its time limit and was killed"
        ));
        format!("{name} timed out")
    }

    /// Runs `command` and returns what it printed, which is logged too.
    fn output(&mut self, mut command: Command) -> Step<String> {
        self.say(&format!("run: {command:?}"));
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|e| format!("{command:?} could not run: {e}"))?;
        // What these commands print is a line or two: more than a pipe holds would end as a time-out.
        let ended = ended_by(&mut child, self.until);
        let done = match ended.and_then(|ended| Ok((ended, child.wait_with_output()?))) {
            Ok((Some(_), done)) => done,
            Ok((None, _)) => return Err(self.timed_out(&format!("{command:?}"))),
            Err(e) => return Err(format!("{command:?} could not run: {e}")),
        };
        let said = String::from_utf8_lossy(&done.stdout).into_owned();
        self.say(&format!(
            "{}: {}{}",
            done.status,
            said.trim_end(),
            String::from_utf8_lossy(&done.stderr).trim_end()
        ));
        if done.status.success() {
            Ok(said)
        } else {
            Err(format!("{command:?} failed ({})", done.status))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::Commit;
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};

    /// Cargo's stand-in. Says what it was asked and what it could see, fails a step the test marked, and
    /// "installs" three scripts that carry the stamp and the `marker` file of the source they were built in.
    const CARGO: &str = r#"#!/bin/sh
ctl=$(dirname "$0")
echo "$*" >> "$ctl/cargo.log"
env | sort > "$ctl/env.$1"
if [ -e "$ctl/fail.$1" ]; then cat "$ctl/fail.$1"; exit 1; fi
if [ -e "$ctl/hang.$1" ]; then sleep 86400 & echo $! > "$ctl/hung.pid"; wait; fi
if [ "$1" = install ]; then
    for root; do :; done
    mkdir -p "$root/bin"
    for name in atm atmd atm-launcher; do
        printf '#!/bin/sh\necho "%s 9.9.9 (%s) built from %s"\n' \
            "$name" "$ATM_BUILD_COMMIT" "$(cat marker)" > "$root/bin/$name"
        chmod +x "$root/bin/$name"
    done
    if [ -e "$ctl/unreadable" ]; then chmod 000 "$root/bin/atmd"; fi
fi
"#;

    /// systemd's stand-in. A restart makes the "running daemon" the installed `atmd`, unless the test marked
    /// the restart as failing, or the new daemon as an impostor that comes up as something else.
    const SYSTEMCTL: &str = r#"#!/bin/sh
ctl=$(dirname "$0")
echo "$*" >> "$ctl/systemctl.log"
case "$*" in
*restart*)
    [ -e "$ctl/fail.restart" ] && exit 1
    if [ -e "$ctl/impostor" ] && grep -q 9.9.9 "$ctl/../install/atmd"; then
        echo "some other atmd" > "$ctl/running"
    else
        cp "$ctl/../install/atmd" "$ctl/running"
    fi ;;
*is-active*) [ -e "$ctl/running" ] ;;
esac
"#;

    /// The checkout's folder. git reads `%41` in an address as `A`: the updater must name this folder, not
    /// `check outA`.
    const CHECKOUT: &str = "check out%41";

    struct Rig {
        dir: tempfile::TempDir,
        /// Two commits on main, oldest first, then one on a branch that main does not hold.
        commits: [String; 3],
        /// Ids of the checkout that are not commits: a tree of main, and an annotated tag of main's head.
        others: [String; 2],
        reports: Arc<Mutex<u32>>,
    }

    impl Rig {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let at = |name: &str| dir.path().join(name);
            for folder in ["state/run", "install", "tools", CHECKOUT] {
                fs::create_dir_all(at(folder)).unwrap();
            }
            for (name, script) in [("cargo", CARGO), ("systemctl", SYSTEMCTL)] {
                let path = at("tools").join(name);
                fs::write(&path, script).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            for name in BINARIES {
                fs::write(at("install").join(name), format!("old {name}\n")).unwrap();
            }

            let checkout = at(CHECKOUT);
            let git = |args: &[&str]| {
                let done = Command::new("git")
                    .current_dir(&checkout)
                    .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
                    .args(args)
                    .output()
                    .unwrap();
                assert!(done.status.success(), "git {args:?}: {done:?}");
                String::from_utf8(done.stdout).unwrap().trim().to_owned()
            };
            git(&["init", "--quiet", "--initial-branch=main"]);
            fs::write(
                checkout.join("Cargo.toml"),
                "[workspace.package]\nversion = \"9.9.9\"\n",
            )
            .unwrap();
            let commit = |marker: &str| {
                fs::write(checkout.join("marker"), marker).unwrap();
                git(&["add", "."]);
                git(&["commit", "--quiet", "-m", marker]);
                git(&["rev-parse", "HEAD"])
            };
            let first = commit("one");
            let second = commit("two");
            git(&["checkout", "--quiet", "-b", "side", &first]);
            let side = commit("side");
            git(&["checkout", "--quiet", "main"]);
            let tree = git(&["rev-parse", &format!("{first}^{{tree}}")]);
            git(&["tag", "-a", "release", "-m", "release", &second]);
            let tag = git(&["rev-parse", "release"]);
            assert_ne!(tag, second);

            let rig = Self {
                dir,
                commits: [first, second, side],
                others: [tree, tag],
                reports: Arc::default(),
            };
            rig.serve();
            rig
        }

        fn at(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        /// The daemon's stand-in: says it is what systemd's stand-in last started, and counts the reports.
        fn serve(&self) {
            let listener = UnixListener::bind(self.at("state/run/atmd.sock")).unwrap();
            let running = self.at("tools/running");
            let reports = Arc::clone(&self.reports);
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut line = String::new();
                    let read = stream.try_clone().unwrap();
                    BufReader::new(read).read_line(&mut line).unwrap();
                    let request: Request = serde_json::from_str(&line).unwrap();
                    let result = if request.method == "version" {
                        let text = fs::read_to_string(&running).unwrap_or_default();
                        let commit = text
                            .split(['(', ')'])
                            .find(|part| part.parse::<Commit>().is_ok());
                        serde_json::json!({"version": "9.9.9", "commit": commit})
                    } else {
                        assert_eq!(request.method, "update.report");
                        *reports.lock().unwrap() += 1;
                        serde_json::json!({})
                    };
                    let reply = Response {
                        id: request.id,
                        body: Body::Result(result),
                    };
                    let mut line = serde_json::to_vec(&reply).unwrap();
                    line.push(b'\n');
                    stream.write_all(&line).unwrap();
                }
            });
        }

        fn mark(&self, name: &str, text: &str) {
            fs::write(self.at("tools").join(name), text).unwrap();
        }

        /// Runs the updater on `commit` to its end, as the updater process does.
        fn update(&self, commit: &str) -> Outcome {
            // The limit is for a step that hangs. Only the test of that has one.
            self.update_within(commit, Duration::from_secs(3600))
        }

        fn update_within(&self, commit: &str, prepare_within: Duration) -> Outcome {
            let job = Job {
                commit: commit.parse().unwrap(),
                state: self.at("state"),
                repo: self.at(CHECKOUT),
                notify: vec!["lead".parse().unwrap()],
            };
            let layout = Layout::new(&job.state);
            layout.create().unwrap();
            let log = Log::open(&layout.log(&job.commit)).unwrap();
            let outcome = Outcome::started(&job, layout.log(&job.commit));
            let path = std::env::var_os("PATH").unwrap();
            let git = Tools::find_one(&path, "git").unwrap();
            let mut updater = Updater {
                job,
                layout: layout.clone(),
                install: self.at("install"),
                tools: Tools {
                    git,
                    cargo: self.at("tools/cargo"),
                    systemctl: self.at("tools/systemctl"),
                },
                cargo_home: self.at("cargo-home"),
                rustup_home: self.at("rustup-home"),
                path,
                // The waits are for a daemon that is slow to come up. None of these tests has one: each
                // answer is there at the first look, or never.
                health: Health {
                    every: Duration::from_millis(10),
                    within: Duration::from_secs(60),
                    answer: Duration::from_secs(60),
                },
                prepare_within,
                systemctl_within: Duration::from_secs(3600),
                log,
            };
            let outcome = updater.run(outcome);
            finish(&layout, &mut updater.log, &outcome);
            assert_eq!(Outcome::load(&layout).unwrap().as_ref(), Some(&outcome));
            outcome
        }

        fn live(&self, name: &str) -> String {
            fs::read_to_string(self.at("install").join(name)).unwrap()
        }

        fn untouched(&self) {
            for name in BINARIES {
                assert_eq!(self.live(name), format!("old {name}\n"));
            }
        }

        fn lines(&self, name: &str) -> Vec<String> {
            fs::read_to_string(self.at("tools").join(name))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn log(&self, commit: &str) -> String {
            fs::read_to_string(self.at("state/update/logs").join(format!("{commit}.log"))).unwrap()
        }

        /// The one folder of kept binaries.
        fn kept(&self) -> PathBuf {
            let mut kept = fs::read_dir(self.at("state/update/kept")).unwrap();
            let only = kept.next().unwrap().unwrap().path();
            assert!(kept.next().is_none());
            only
        }
    }

    /// The variables a step saw, without those the shell that ran the stand-in sets for itself.
    fn seen(lines: Vec<String>) -> Vec<String> {
        lines
            .into_iter()
            .filter_map(|line| line.split('=').next().map(str::to_owned))
            .filter(|name| !["PWD", "OLDPWD", "SHLVL", "_"].contains(&name.as_str()))
            .collect()
    }

    #[test]
    fn the_commit_named_is_what_is_built_installed_and_proven_live() {
        let rig = Rig::new();
        // The older of main's two commits: it is installed as itself, not as main's head.
        let [commit, _, _] = &rig.commits;
        // What the code of an earlier update left in the home it was given.
        let home = rig.at("state/update/home");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("left-behind"), "").unwrap();
        let outcome = rig.update(commit);
        assert_eq!(outcome.state, State::Live, "{}", rig.log(commit));
        assert_eq!(outcome.version.as_deref(), Some("9.9.9"));
        assert_eq!(outcome.reason, None);
        for name in BINARIES {
            let live = rig.live(name);
            assert!(
                live.contains(&format!("{name} 9.9.9 ({commit}) built from one")),
                "{live}"
            );
            let kept = fs::read_to_string(rig.kept().join(name)).unwrap();
            assert_eq!(kept, format!("old {name}\n"));
        }

        let stage = rig.at("state/update/stage");
        assert_eq!(
            rig.lines("cargo.log"),
            [
                "fetch --locked".to_owned(),
                "fmt --all --check".to_owned(),
                "clippy --workspace --all-targets --locked --offline -- -D warnings".to_owned(),
                "test --workspace --locked --offline --no-fail-fast".to_owned(),
                format!(
                    "install --locked --offline --path . --root {}",
                    stage.display()
                ),
            ]
        );
        // The commit's code sees a path, a temporary folder, cargo's and rustup's folders and a home, and nothing
        // else of the updater's environment: no live atm, tmux, git or session bus variable can reach it.
        let sealed = [
            "CARGO_HOME",
            "CARGO_NET_OFFLINE",
            "CARGO_TARGET_DIR",
            "HOME",
            "PATH",
            "RUSTUP_HOME",
            "TMPDIR",
            "TMUX_TMPDIR",
            "XDG_RUNTIME_DIR",
        ];
        assert_eq!(seen(rig.lines("env.test")), sealed);
        // Only the fetch may use the network: it alone is not told to stay offline.
        let online: Vec<_> = (sealed.iter().copied())
            .filter(|name| *name != "CARGO_NET_OFFLINE")
            .collect();
        assert_eq!(seen(rig.lines("env.fetch")), online);
        let saw = |line: String| assert!(rig.lines("env.test").contains(&line), "{line}");
        saw("TMPDIR=/tmp".to_owned());
        saw(format!("CARGO_HOME={}", rig.at("cargo-home").display()));
        // The home is the updater's own and holds nothing, not even what an earlier run left: a test that names
        // no state folder of its own finds an empty one there, never the owner's.
        saw(format!("HOME={}", home.display()));
        assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
        // A tmux started with no socket named, or anything that looks in the runtime folder, finds the
        // updater's own folders: the owner's tmux server and session bus are not there.
        let tmux = rig.at("state/update/tmux");
        let runtime = rig.at("state/update/runtime");
        saw(format!("TMUX_TMPDIR={}", tmux.display()));
        saw(format!("XDG_RUNTIME_DIR={}", runtime.display()));
        let mut stamped = vec!["ATM_BUILD_COMMIT"];
        stamped.extend(sealed);
        assert_eq!(seen(rig.lines("env.install")), stamped);
        assert_eq!(
            rig.lines("systemctl.log"),
            [
                "--user restart atmd.service",
                "--user is-active --quiet atmd.service"
            ]
        );
        assert_eq!(*rig.reports.lock().unwrap(), 1);
        assert!(rig.log(commit).contains("atm-wa are not updated"));
        // Private to the owner: what is built cannot be changed by another login either.
        let mode = |path: &str| fs::metadata(rig.at(path)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode("state/update"), 0o700);
        assert_eq!(mode("state/update/src"), 0o700);
        assert_eq!(mode("state/update/tmux"), 0o700);
        assert_eq!(mode("state/update/runtime"), 0o700);
    }

    #[test]
    fn a_step_that_hangs_is_killed_at_the_time_limit_with_all_it_started() {
        let rig = Rig::new();
        rig.mark("hang.fetch", "");
        let [commit, _, _] = &rig.commits;
        // Whichever step the limit falls in, the update ends there: the fetch would never end by itself.
        let outcome = rig.update_within(commit, Duration::from_secs(1));
        assert_eq!(outcome.state, State::NotInstalled, "{}", rig.log(commit));
        let reason = outcome.reason.unwrap();
        assert!(reason.ends_with(" timed out"), "{reason}");
        rig.untouched();
        assert_eq!(rig.lines("systemctl.log"), [""; 0]);
        // What the hung step had started is killed with it. Once it is, its pid names nothing, or what is left
        // of it until its new parent has seen it go.
        if let Some(hung) = rig.lines("hung.pid").first() {
            let stat = format!("/proc/{hung}/stat");
            let gone = || {
                fs::read_to_string(&stat).map_or(true, |stat| {
                    stat.rsplit(')')
                        .next()
                        .unwrap()
                        .trim_start()
                        .starts_with('Z')
                })
            };
            let end = Instant::now() + Duration::from_secs(60);
            while !gone() {
                assert!(Instant::now() < end, "{hung} is still running");
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn only_the_newest_kept_binaries_stay_and_always_this_runs_own() {
        let rig = Rig::new();
        let kept = rig.at("state/update/kept");
        // Seven older folders that look newer than anything made now, by name and by date: the clock was set
        // back since. The later the day, the newer.
        let ahead = |day: u64| SystemTime::now() + Duration::from_secs(day * 86400);
        let old: Vec<_> = (1..=7)
            .map(|day| kept.join(format!("2999010{day}T000000Z-before-0123456789ab")))
            .collect();
        for (folder, day) in old.iter().zip(1..) {
            fs::create_dir_all(folder).unwrap();
            fs::write(folder.join("atmd"), "older").unwrap();
            File::open(folder)
                .unwrap()
                .set_modified(ahead(day))
                .unwrap();
        }
        // Not a folder of kept binaries: not the updater's to remove.
        fs::write(kept.join("note"), "mine").unwrap();
        let [commit, _, _] = &rig.commits;
        assert_eq!(rig.update(commit).state, State::Live, "{}", rig.log(commit));
        let mut left: Vec<_> = fs::read_dir(&kept)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect();
        left.sort();
        // The one this update made, which sorts first, and the four newest of the others.
        assert_eq!(left.len(), KEPT);
        let own = left.first().unwrap();
        assert_eq!(fs::read_to_string(own.join("atmd")).unwrap(), "old atmd\n");
        assert_eq!(
            left.iter().skip(1).collect::<Vec<_>>(),
            old.iter().skip(3).collect::<Vec<_>>()
        );
        assert_eq!(fs::read_to_string(kept.join("note")).unwrap(), "mine");
    }

    /// A socket that is bound and takes no callers: the one connection its queue holds is taken, so the next
    /// connect waits for as long as nothing is accepted.
    fn stuck_daemon(socket: &Path) -> (UnixListener, UnixStream) {
        use std::os::fd::AsRawFd;
        let listener = UnixListener::bind(socket).unwrap();
        // SAFETY: listen takes a descriptor this test owns and a number.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let waiting = UnixStream::connect(socket).unwrap();
        (listener, waiting)
    }

    #[test]
    fn a_daemon_that_is_bound_but_takes_no_callers_does_not_hold_the_updater() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("atmd.sock");
        let _stuck = stuck_daemon(&socket);
        let error = ask(&socket, "version", Duration::from_millis(200)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(error.to_string(), "no answer within 200ms");
    }

    #[test]
    fn a_failed_check_stops_the_update_with_nothing_changed() {
        for (step, said) in [
            ("fetch", "cargo fetch"),
            ("fmt", "cargo fmt"),
            ("clippy", "cargo clippy"),
            ("test", "cargo test"),
        ] {
            let rig = Rig::new();
            // The reason is the step and how it ended; what the check printed is in the log.
            rig.mark(&format!("fail.{step}"), "the check's own words\n");
            let [_, commit, _] = &rig.commits;
            let outcome = rig.update(commit);
            assert_eq!(outcome.state, State::NotInstalled);
            let reason = outcome.reason.unwrap();
            assert_eq!(reason, format!("{said} failed (exit status: 1)"));
            assert!(!outcome.swapped);
            rig.untouched();
            assert_eq!(rig.lines("systemctl.log"), [""; 0]);
            assert!(!rig
                .lines("cargo.log")
                .iter()
                .any(|line| line.starts_with("install")));
            assert!(rig.log(commit).contains("the check's own words"));
            assert_eq!(*rig.reports.lock().unwrap(), 1);
        }
    }

    #[test]
    fn a_checkout_is_named_as_an_address_git_reads_back_as_the_same_path() {
        assert_eq!(
            file_url(Path::new("/home/ada/check out%41/a-b_c.d~")),
            "file:///home/ada/check%20out%2541/a-b_c.d~"
        );
    }

    #[test]
    fn only_a_commit_on_main_is_built() {
        let rig = Rig::new();
        let [first, second, side] = &rig.commits;
        let [tree, tag] = &rig.others;
        let unknown = "0123456789abcdef0123456789abcdef01234567";
        let refused = |id: &str| {
            let outcome = rig.update(id);
            assert_eq!(outcome.state, State::NotInstalled);
            assert_eq!(
                outcome.reason.unwrap(),
                format!("{id} is not a commit on main")
            );
            assert_eq!(outcome.version, None);
        };
        // A commit of another branch, a tree, a tag of main's own head, and an id of nothing.
        for id in [side.as_str(), tree, tag, unknown] {
            refused(id);
        }
        // Main is moved back: its old head has been fetched and is known, but main no longer holds it.
        let rewound = Command::new("git")
            .current_dir(rig.at(CHECKOUT))
            .args(["reset", "--quiet", "--hard", first])
            .status()
            .unwrap();
        assert!(rewound.success());
        refused(second);
        // Main is made to name a tag of a commit: the tag is fetched and holds its commit, but is not one.
        fs::write(
            rig.at(CHECKOUT).join(".git/refs/heads/main"),
            format!("{tag}\n"),
        )
        .unwrap();
        refused(tag);
        // Nothing of any of them was written out, checked or built.
        assert_eq!(rig.lines("cargo.log"), [""; 0]);
        assert!(!rig.at("state/update/src").exists());
        rig.untouched();
    }

    #[test]
    fn a_daemon_that_comes_up_as_something_else_is_rolled_back() {
        let rig = Rig::new();
        rig.mark("impostor", "");
        let [_, commit, _] = &rig.commits;
        let outcome = rig.update(commit);
        assert_eq!(outcome.state, State::RolledBack, "{}", rig.log(commit));
        let reason = outcome.reason.unwrap();
        assert!(
            reason.starts_with(&format!(
                "after the restart atmd did not say it is {commit} (it says 9.9.9)"
            )),
            "{reason}"
        );
        assert!(
            reason.ends_with("; the kept binaries are back and atmd answers"),
            "{reason}"
        );
        assert!(!outcome.swapped);
        // Byte for byte what was live before, and restarted a second time to run it.
        rig.untouched();
        assert_eq!(
            rig.lines("systemctl.log")
                .iter()
                .filter(|line| line.contains("restart"))
                .count(),
            2
        );
        assert_eq!(
            fs::read_to_string(rig.at("tools/running")).unwrap(),
            "old atmd\n"
        );
        assert_eq!(*rig.reports.lock().unwrap(), 1);
    }

    #[test]
    fn a_swap_that_fails_half_way_puts_the_binaries_back_without_a_restart() {
        // SAFETY: geteuid takes nothing and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            // Root reads a file whatever its mode, so the swap below would not fail.
            return;
        }
        let rig = Rig::new();
        // The second of the three binaries cannot be read when it is to be put in, after the first went in.
        rig.mark("unreadable", "");
        rig.mark("running", "old atmd\n");
        let [_, commit, _] = &rig.commits;
        let outcome = rig.update(commit);
        assert_eq!(outcome.state, State::RolledBack, "{}", rig.log(commit));
        let reason = outcome.reason.unwrap();
        assert!(reason.starts_with("cannot replace "), "{reason}");
        assert!(
            reason.ends_with("; the kept binaries are back and atmd answers"),
            "{reason}"
        );
        assert!(!outcome.swapped);
        rig.untouched();
        // The daemon was never restarted onto the new binaries, so it is not restarted to leave them.
        assert!(!rig
            .lines("systemctl.log")
            .iter()
            .any(|line| line.contains("restart")));
    }

    #[test]
    fn a_rollback_that_cannot_restart_the_daemon_says_what_to_do_by_hand() {
        let rig = Rig::new();
        rig.mark("fail.restart", "");
        let [_, commit, _] = &rig.commits;
        let outcome = rig.update(commit);
        assert_eq!(outcome.state, State::RolledBack);
        let reason = outcome.reason.unwrap();
        assert!(reason.starts_with("systemctl restart failed"), "{reason}");
        assert!(reason.contains("THE ROLLBACK FAILED"), "{reason}");
        assert!(
            reason.contains(&rig.kept().display().to_string()),
            "{reason}"
        );
        // The kept binaries are back on disk all the same.
        rig.untouched();
        assert!(outcome.swapped);
    }

    /// An updater for the health checks alone, on the daemon whose state folder is `state`.
    fn at_health(rig: &Rig, state: &str) -> Updater {
        let layout = Layout::new(&rig.at(state));
        layout.create().unwrap();
        let [commit, _, _] = &rig.commits;
        let commit: Commit = commit.parse().unwrap();
        Updater {
            job: Job {
                commit: commit.clone(),
                state: rig.at(state),
                repo: rig.at(CHECKOUT),
                notify: Vec::new(),
            },
            log: Log::open(&layout.log(&commit)).unwrap(),
            layout,
            install: rig.at("install"),
            tools: Tools {
                git: PathBuf::new(),
                cargo: rig.at("tools/cargo"),
                systemctl: rig.at("tools/systemctl"),
            },
            cargo_home: PathBuf::new(),
            rustup_home: PathBuf::new(),
            path: OsString::new(),
            health: Health {
                every: Duration::from_millis(1),
                within: Duration::from_millis(20),
                answer: Duration::from_millis(20),
            },
            prepare_within: Duration::from_secs(3600),
            systemctl_within: Duration::from_secs(3600),
        }
    }

    #[test]
    fn a_daemon_that_never_comes_up_is_given_up_on_at_the_deadline() {
        let rig = Rig::new();
        // systemd's stand-in has started nothing, so the service is never active.
        assert_eq!(
            at_health(&rig, "state").healthy(|_| true),
            Err("atmd.service is not active".to_owned())
        );
    }

    #[test]
    fn a_daemon_that_is_up_but_takes_no_callers_is_given_up_on_at_the_deadline() {
        let rig = Rig::new();
        // systemd says the service is active, and its socket is bound: but nothing is accepted on it.
        rig.mark("running", "");
        fs::create_dir_all(rig.at("stuck/run")).unwrap();
        let _stuck = stuck_daemon(&rig.at("stuck/run/atmd.sock"));
        assert_eq!(
            at_health(&rig, "stuck").healthy(|_| true),
            Err("atmd does not answer: no answer within 20ms".to_owned())
        );
    }
}
