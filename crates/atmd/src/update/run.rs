//! The updater: one run, from the commit the owner named to new binaries that are proven live, or to the old
//! ones put back.
//!
//! What is built is fixed at the first step and cannot be changed after it. The checkout is one agents can write,
//! so nothing is ever run inside it: main is fetched from it into a bare repository of the updater's own (the
//! receiving side works out every object's id from its content, so a commit id names what the owner approved or
//! nothing), the commit must be main or behind it there, and it is written out from there into a folder no box
//! can write. Every later step reads only that folder.
//!
//! The build steps, the tests and `atm --version` see a cleared environment:
//! a path, a temporary folder, where cargo and rustup keep their files, and a home folder of the updater's own
//! that holds nothing. So no variable of a live atm, no tmux or git variable and no session bus reaches the
//! tests, and a test that forgot to name its state folder finds an empty one, never the owner's. tmux's socket
//! folder and the runtime folder are the updater's own too: a tmux started with no socket named is a new server
//! there, not the owner's. The staged daemon's one-shot seat check additionally receives only the service's
//! home and settings lookup context, so it checks the live seat definitions without starting a daemon.
//!
//! No step can hold the lock for good: the steps before the swap have one time limit in all, and each call of
//! systemd after it has its own. A command still running at its limit is killed with all it started, and the
//! update ends as any failed one does.
//!
//! No agent socket or token variable survives the cleared environment, and the empty build home has no ssh
//! keys, git credentials or netrc. `cargo fetch --locked` downloads dependencies named by the main and bridge
//! lockfiles; other Cargo steps are offline. This is not a sandbox: only build commits the owner trusts.

use super::mirror::{self, Mirror};
use super::{
    bridges, ended_by, ChannelOutcome, Job, Layout, Outcome, SeatPreflight, State, CHECK_ENV,
    CHECK_SEATS_ARG, CHECK_SEATS_REPORT, SERVICE,
};
use atm_core::paths::Paths;
use atm_protocol::{Body, Request, Response, VersionResult};
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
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
pub(super) type Step<T = ()> = Result<T, String>;

struct Binary {
    staged: PathBuf,
    live: PathBuf,
    /// No previous executable: rollback removes the new one.
    before: Option<PathBuf>,
}

struct Prepared {
    kept: PathBuf,
    binaries: Vec<Binary>,
}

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
        mirror::on_path(path, name).ok_or_else(|| format!("{name} is not on the updater's PATH"))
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
    pub paths: Paths,
    pub host_home: PathBuf,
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
            Ok(prepared) => {
                let mut placed = Vec::new();
                match self.switch(&mut outcome, &prepared.binaries, &mut placed) {
                    Ok(()) => (State::Live, None),
                    Err(reason) => {
                        self.log.say(&format!("failed: {reason}"));
                        let back = self.put_back(&mut outcome, &prepared.kept, &placed);
                        (State::RolledBack, Some(format!("{reason}; {back}")))
                    }
                }
            }
        };
        outcome.state = state;
        outcome.reason = reason;
        outcome
    }

    /// Everything before a live binary is touched: the commit written out, checked and built, and the live
    /// binaries kept.
    fn prepare(&mut self, outcome: &mut Outcome) -> Step<Prepared> {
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

        self.step(outcome, "channel settings");
        let config =
            crate::daemon::update_channels(&self.paths, &self.host_home).map_err(|error| {
                self.log.say(&format!("channel settings: {error}"));
                "cannot read channel settings (see the update log)".to_owned()
            })?;
        outcome.channels = Some(ChannelOutcome {
            rebuilt: Vec::new(),
            not_rebuilt: config.iter().map(|channel| channel.name.clone()).collect(),
        });
        let bridges = bridges::plan(&self.paths, &src, &self.install, config)?;

        self.step(outcome, "fetch");
        self.fetch("cargo fetch", &src)?;
        for bridge in &bridges {
            self.fetch(
                &format!("cargo fetch for channel '{}'", bridge.name),
                &bridge.source,
            )?;
        }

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

        let mut bridge_bins = Vec::new();
        for bridge in &bridges {
            self.step(outcome, "build channels");
            let root = stage.join("channels").join(bridge.name.as_str());
            let mut cargo = self.sealed(&self.tools.cargo, &bridge.source);
            cargo
                .args(["install", "--locked", "--offline", "--path", ".", "--root"])
                .arg(&root)
                .env("ATM_BUILD_COMMIT", &commit);
            self.log.run(
                &format!("cargo install for channel '{}'", bridge.name),
                cargo,
            )?;
            bridge_bins.push(bridges::artifact(&root, &bridge.name)?);
            if let Some(channels) = &mut outcome.channels {
                channels.not_rebuilt.retain(|name| name != &bridge.name);
                channels.rebuilt.push(bridge.name.clone());
            }
        }

        self.step(outcome, "seat preflight");
        self.check_seats(&staged, outcome)?;

        self.step(outcome, "keep");
        bridges::check_saved_grants(&self.paths, &self.host_home, &bridges)?;
        let kept = self.layout.kept(&self.job.commit)?;
        let mut binaries = Vec::new();
        for name in BINARIES {
            let live = self.install.join(name);
            let before = kept.join(name);
            keep_binary(&live, &before, false)?;
            binaries.push(Binary {
                staged: staged.join(name),
                live,
                before: Some(before),
            });
        }
        if !bridges.is_empty() {
            let kept_bridges = kept.join("channels");
            private_dir(&kept_bridges)?;
            let mut map = std::collections::BTreeMap::new();
            for (bridge, staged) in bridges.into_iter().zip(bridge_bins) {
                let folder = kept_bridges.join(bridge.name.as_str());
                private_dir(&folder)?;
                let before = keep_binary(&bridge.live, &folder.join("binary"), true)?;
                map.insert(bridge.live.clone(), before.clone());
                binaries.push(Binary {
                    staged,
                    live: bridge.live,
                    before,
                });
            }
            // `null` means the command did not exist and would be removed by rollback.
            let map = serde_json::to_vec_pretty(&map).map_err(|e| e.to_string())?;
            crate::fs_atomic::write_private(&kept_bridges.join("destinations.json"), &map)
                .map_err(|e| format!("cannot record kept bridge binaries: {e}"))?;
        }
        self.log
            .say(&format!("kept the live binaries in {}", kept.display()));
        self.prune_kept(&kept);
        Ok(Prepared { kept, binaries })
    }

    fn check_seats(&mut self, staged: &Path, outcome: &mut Outcome) -> Step {
        let tmp = super::check_tmp(&self.job.state).map_err(|e| e.to_string())?;
        let mut check = self.sealed(&staged.join("atmd"), &tmp);
        check.env(CHECK_SEATS_REPORT, "2").envs(
            CHECK_ENV
                .into_iter()
                .filter_map(|key| std::env::var_os(key).map(|v| (key, v))),
        );
        // Validate the installed path the daemon will mount, not the staged copy inside state.
        check
            .arg(CHECK_SEATS_ARG)
            .arg(&self.job.state)
            .arg(self.install.join("atm"));
        let scratch = || tempfile::tempfile_in(&tmp).map_err(|e| e.to_string());
        let mut report = scratch()?;
        let mut diagnostics = scratch()?;
        let streams = report
            .try_clone()
            .and_then(|stdout| Ok((stdout, diagnostics.try_clone()?)));
        let checked = self.log.run_redirected("seat preflight", check, streams);
        // The updater logs diagnostics, not the staged daemon: it holds no writable state fd.
        let _ = diagnostics
            .rewind()
            .and_then(|()| io::copy(&mut diagnostics, &mut self.log.file));
        checked?;
        report.rewind().map_err(|e| e.to_string())?;
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Reply {
            WithWarnings(SeatPreflight),
            Legacy(Vec<String>),
        }
        let report = match serde_json::from_reader(report)
            .map_err(|_| "the new atmd did not return a seat preflight report".to_owned())?
        {
            Reply::WithWarnings(report) => report,
            // A selected older commit can know check-only mode but not the opt-in yet.
            Reply::Legacy(blocking) => SeatPreflight {
                blocking,
                warnings: Vec::new(),
            },
        };
        outcome.seat_warnings = report.warnings;
        for warning in &outcome.seat_warnings {
            self.log.say(&format!("stopped seat warning: {warning}"));
        }
        if report.blocking.is_empty() {
            Ok(())
        } else {
            let reason = format!("seat preflight refused:\n{}", report.blocking.join("\n"));
            self.log.say(&reason);
            Err(reason)
        }
    }

    /// The new binaries in, the daemon restarted, and the daemon saying it is the commit.
    fn switch<'a>(
        &mut self,
        outcome: &mut Outcome,
        binaries: &'a [Binary],
        placed: &mut Vec<&'a Binary>,
    ) -> Step {
        self.step(outcome, "swap");
        outcome.swapped = true;
        self.save(outcome);
        for binary in binaries {
            replace_binary(&binary.staged, &binary.live)?;
            placed.push(binary);
        }
        self.step(outcome, "restart");
        self.restart()?;
        self.step(outcome, "health");
        let commit = self.job.commit.to_string();
        self.healthy(|running| running.commit.as_deref() == Some(commit.as_str()))
            .map_err(|seen| format!("after the restart atmd did not say it is {commit} ({seen})"))
    }

    /// The kept binaries back in and, if the daemon was restarted onto the new ones, restarted again. Returns
    /// what to say of it.
    fn put_back(&mut self, outcome: &mut Outcome, kept: &Path, placed: &[&Binary]) -> String {
        // A swap that failed half-way never reached the restart: the daemon still runs what it ran.
        let restarted = outcome.step != "swap";
        self.step(outcome, "rollback");
        let errors: Vec<_> = placed
            .iter()
            .rev()
            .filter_map(|binary| {
                let result = if let Some(before) = &binary.before {
                    replace_binary(before, &binary.live)
                } else {
                    fs::remove_file(&binary.live)
                        .map_err(|e| format!("cannot remove {}: {e}", binary.live.display()))
                };
                result.err()
            })
            .collect();
        let restored = if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        };
        let back = restored.and_then(|()| {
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
            Err(why) => {
                let channels = if kept.join("channels").is_dir() {
                    "; restore bridge commands per channels/destinations.json"
                } else {
                    ""
                };
                format!(
                    "THE ROLLBACK FAILED ({why}): copy the binaries in {} to {}{channels} and restart atmd",
                    kept.display(), self.install.display()
                )
            }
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
        let mirror = Mirror::new(
            self.tools.git.clone(),
            self.path.clone(),
            self.layout.clone(),
        );
        if let Some(init) = mirror.init() {
            self.log.run("git init", init)?;
        }
        // What a fetch that was killed left half-written goes: before this one, and after it if it fails.
        mirror.sweep();
        let fetched = self
            .log
            .run("git fetch of main", mirror.fetch(&self.job.repo));
        if fetched.is_err() {
            mirror.sweep();
        }
        fetched?;

        let commit = self.job.commit.to_string();
        let not_on_main = || format!("{commit} is not a commit on main");
        // A commit itself, not a tag that names one: agents can write the checkout, and a main that names a
        // tag is fetched like any other.
        let mut kind = mirror.git();
        kind.args(["cat-file", "-t", &commit]);
        if self.log.output(kind).map_err(|_| not_on_main())?.trim() != "commit" {
            return Err(not_on_main());
        }
        // Only main's history was fetched, so the id of a commit on another branch or of anything else in the
        // checkout names nothing here; a commit main no longer holds is known and is no ancestor.
        let mut on_main = mirror.git();
        on_main.args(["merge-base", "--is-ancestor", &commit, mirror::MAIN]);
        self.log
            .run("git merge-base", on_main)
            .map_err(|_| not_on_main())?;

        let src = self.layout.src();
        remove_dir(&src)?;
        private_dir(&src)?;
        // No index of an earlier run: every file of the commit is written, and nothing else.
        match fs::remove_file(self.layout.repo().join("index")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => (),
        }
        let mut work_tree = OsString::from("--work-tree=");
        work_tree.push(&src);
        let mut export = mirror.git();
        export
            .arg(work_tree)
            .args(["checkout", "--quiet", "--force", &commit, "--", "."]);
        self.log.run("git checkout of the commit", export)
    }

    /// The one step that may use the network: every crate the lock file names, into cargo's cache.
    fn fetch(&mut self, step: &str, source: &Path) -> Step {
        let mut cargo = self.sealed(&self.tools.cargo, source);
        cargo.env_remove("CARGO_NET_OFFLINE");
        cargo.args(["fetch", "--locked"]);
        self.log.run(step, cargo)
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
    if let Some(summary) = outcome.channels.as_ref().and_then(ChannelOutcome::summary) {
        log.say(&summary);
    }
    if let Err(error) = outcome.save(layout) {
        log.say(&format!("cannot write the outcome: {error}"));
    }
    match ask(&layout.socket(), "update.report", ASK_WAIT) {
        Ok(Body::Result(_)) => (),
        Ok(Body::Error(error)) => log.say(&format!("not reported: {}", error.message)),
        Err(error) => log.say(&format!("not reported: {error}")),
    }
}

/// Keep the current image before any rename. Only bridge commands may start out absent.
fn keep_binary(live: &Path, before: &Path, optional: bool) -> Step<Option<PathBuf>> {
    let bad = |e| format!("cannot keep {}: {e}", live.display());
    let mut options = OpenOptions::new();
    options.read(true).custom_flags(libc::O_NONBLOCK);
    if optional {
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut input = match options.open(live) {
        Ok(file) => file,
        Err(error) if optional && error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(bad(error)),
    };
    copy_binary(&mut input, before).map_err(bad)?;
    Ok(Some(before.to_path_buf()))
}

/// A running executable keeps its old inode. Use a unique sibling so no existing `.update`
/// stub, hard link or symlink can redirect a write, and a cross-filesystem install still works.
fn replace_binary(from: &Path, live: &Path) -> Step {
    let result = File::open(from).and_then(|mut input| copy_binary(&mut input, live));
    result.map_err(|e| format!("cannot replace {}: {e}", live.display()))
}

fn copy_binary(input: &mut File, dest: &Path) -> io::Result<()> {
    let parent = dest
        .parent()
        .ok_or_else(|| io::Error::other("no destination folder"))?;
    let meta = input.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    let mut next = tempfile::NamedTempFile::new_in(parent)?;
    io::copy(input, &mut next)?;
    next.as_file().set_permissions(meta.permissions())?;
    next.persist(dest)?;
    Ok(())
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
    fn run(&mut self, name: &str, command: Command) -> Step {
        let streams = self
            .file
            .try_clone()
            .and_then(|stdout| Ok((stdout, self.file.try_clone()?)));
        self.run_redirected(name, command, streams)
    }

    fn run_redirected(
        &mut self,
        name: &str,
        mut command: Command,
        streams: io::Result<(File, File)>,
    ) -> Step {
        self.say(&format!("run: {command:?}"));
        let until = self.until;
        let status = streams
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
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};

    /// Cargo's stand-in. Says what it was asked and what it could see, fails a step the test marked, and
    /// "installs" three scripts that carry the stamp and the `marker` file of the source they were built in.
    const CARGO: &str = r#"#!/bin/sh
ctl=$(dirname "$0")
if [ -f bridge-source ]; then
    echo "$PWD: $*" >> "$ctl/bridge-cargo.log"
    env | sort > "$ctl/bridge-env.$1"
    [ -f Cargo.lock ] || exit 1
    if [ "$1" = install ]; then
        for root; do :; done
        mkdir -p "$root/bin"
        printf '#!/bin/sh\necho "bridge %s from %s"\n' "$ATM_BUILD_COMMIT" "$(cat bridge-source)" > "$root/bin/artifact"
        chmod +x "$root/bin/artifact"
    fi
    exit 0
fi
echo "$*" >> "$ctl/cargo.log"
env | sort > "$ctl/env.$1"
if [ -e "$ctl/fail.$1" ]; then cat "$ctl/fail.$1"; exit 1; fi
if [ -e "$ctl/hang.$1" ]; then sleep 86400 & echo $! > "$ctl/hung.pid"; wait; fi
if [ "$1" = install ]; then
    for root; do :; done
    mkdir -p "$root/bin"
    for name in atm atmd atm-launcher; do
        {
            echo '#!/bin/sh'
            if [ "$name" = atmd ]; then
                printf '%s\n' 'if [ "$1" = --check-seats ]; then' \
                    '    [ "$ATM_SEAT_PREFLIGHT_REPORT" = 2 ] || exit 2' \
                    "    if [ -f '$ctl/seat-report' ]; then cat '$ctl/seat-report'; else echo '{\"blocking\":[],\"warnings\":[]}'; fi" \
                    '    exit 0' 'fi'
            fi
            printf 'echo "%s 9.9.9 (%s) built from %s"\n' \
                "$name" "$ATM_BUILD_COMMIT" "$(cat marker)"
        } > "$root/bin/$name"
        chmod +x "$root/bin/$name"
    done
    if [ -e "$ctl/unreadable" ]; then chmod 000 "$root/bin/atm-launcher"; fi
fi
"#;

    /// systemd's stand-in. A restart makes the "running daemon" the installed `atmd`, unless the test marked
    /// the restart as failing, or the new daemon as an impostor that comes up as something else.
    const SYSTEMCTL: &str = r#"#!/bin/sh
ctl=$(dirname "$0")
echo "$*" >> "$ctl/systemctl.log"
case "$*" in
*restart*)
    if [ -e "$ctl/../bridges/manual" ]; then
        if [ -e "$ctl/../bridges/managed" ]; then
            tail -n 1 "$ctl/../bridges/managed" >> "$ctl/bridge-at-restart"
        else
            echo '(absent)' >> "$ctl/bridge-at-restart"
        fi
        tail -n 1 "$ctl/../bridges/manual" >> "$ctl/bridge-at-restart"
    fi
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
            let bridge = checkout.join("crates/channels/relay");
            fs::create_dir_all(&bridge).unwrap();
            fs::write(
                bridge.join("Cargo.toml"),
                "[package]\nname = 'relay'\nversion = '0.1.0'\n",
            )
            .unwrap();
            fs::write(bridge.join("Cargo.lock"), "version = 4\n").unwrap();
            // One committed link out of the checkout: it must not be used as a build source.
            std::os::unix::fs::symlink(at("tools"), bridge.with_file_name("escape")).unwrap();
            let commit = |marker: &str| {
                fs::write(checkout.join("marker"), marker).unwrap();
                fs::write(bridge.join("bridge-source"), marker).unwrap();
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

        fn setup_bridges(&self, build: &str, existing: bool) {
            fs::create_dir(self.at("bridges")).unwrap();
            fs::write(self.at("bridges/manual"), "keep the manual bridge\n").unwrap();
            if existing {
                fs::write(self.at("bridges/managed"), "old managed bridge\n").unwrap();
            }
            let config = format!(
                "[[channel]]\nname = 'managed'\ncommand = '{}'\nbuild = '{build}'\n\
                 [[channel]]\nname = 'manual'\ncommand = '{}'\n",
                self.at("bridges/managed").display(),
                self.at("bridges/manual").display()
            );
            fs::write(self.at("state/config.toml"), config).unwrap();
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
                paths: Paths::at(&job.state),
                host_home: self.at("owner-home"),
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
        assert!(outcome
            .channels
            .as_ref()
            .is_some_and(|channels| channels.summary().is_none()));
        // Private to the owner: what is built cannot be changed by another login either.
        let mode = |path: &str| fs::metadata(rig.at(path)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode("state/update"), 0o700);
        assert_eq!(mode("state/update/src"), 0o700);
        assert_eq!(mode("state/update/tmux"), 0o700);
        assert_eq!(mode("state/update/runtime"), 0o700);
    }

    #[test]
    fn a_bridge_is_built_from_the_same_snapshot_and_installed_before_restart() {
        let rig = Rig::new();
        rig.setup_bridges("crates/channels/relay", true);
        let [commit, _, _] = &rig.commits;
        let outcome = rig.update(commit);
        assert_eq!(outcome.state, State::Live, "{}", rig.log(commit));
        assert_eq!(
            outcome.channels.unwrap().summary().as_deref(),
            Some("Channels rebuilt: managed; not rebuilt: manual")
        );
        let expected = format!("echo \"bridge {commit} from one\"");
        assert_eq!(
            rig.lines("bridge-at-restart"),
            [expected.as_str(), "keep the manual bridge"]
        );
        assert!(fs::read_to_string(rig.at("bridges/managed"))
            .unwrap()
            .contains(&expected));
        let kept = rig.kept().join("channels/managed/binary");
        assert_eq!(fs::read_to_string(&kept).unwrap(), "old managed bridge\n");
        let map: std::collections::BTreeMap<PathBuf, PathBuf> = serde_json::from_slice(
            &fs::read(rig.kept().join("channels/destinations.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(map.get(&rig.at("bridges/managed")), Some(&kept));
        assert_eq!(
            fs::read_to_string(rig.at("bridges/manual")).unwrap(),
            "keep the manual bridge\n"
        );
        let source = rig.at("state/update/src/crates/channels/relay");
        let staged = rig.at("state/update/stage/channels/managed");
        assert_eq!(
            rig.lines("bridge-cargo.log"),
            [
                format!("{}: fetch --locked", source.display()),
                format!(
                    "{}: install --locked --offline --path . --root {}",
                    source.display(),
                    staged.display()
                ),
            ]
        );
        assert!(!seen(rig.lines("bridge-env.fetch")).contains(&"CARGO_NET_OFFLINE".to_owned()));
        assert!(rig
            .lines("bridge-env.install")
            .contains(&"CARGO_NET_OFFLINE=true".to_owned()));
    }

    #[test]
    fn bridge_rollback_restores_the_previous_command_or_removes_a_new_one() {
        for existing in [true, false] {
            let rig = Rig::new();
            rig.setup_bridges("crates/channels/relay", existing);
            rig.mark("impostor", "");
            let [_, commit, _] = &rig.commits;
            let outcome = rig.update(commit);
            assert_eq!(outcome.state, State::RolledBack, "{}", rig.log(commit));
            assert!(!outcome.swapped);
            let restored = if existing {
                "old managed bridge"
            } else {
                "(absent)"
            };
            assert_eq!(
                rig.lines("bridge-at-restart"),
                [
                    format!("echo \"bridge {commit} from two\""),
                    "keep the manual bridge".to_owned(),
                    restored.to_owned(),
                    "keep the manual bridge".to_owned(),
                ]
            );
            if existing {
                assert_eq!(
                    fs::read_to_string(rig.at("bridges/managed")).unwrap(),
                    "old managed bridge\n"
                );
            } else {
                assert!(!rig.at("bridges/managed").exists());
            }
            assert_eq!(
                fs::read_to_string(rig.at("bridges/manual")).unwrap(),
                "keep the manual bridge\n"
            );
            rig.untouched();
        }
    }

    #[test]
    fn a_channel_cannot_build_via_a_link_out_of_the_fetched_snapshot() {
        let rig = Rig::new();
        rig.setup_bridges("crates/channels/escape", true);
        let [commit, _, _] = &rig.commits;
        let outcome = rig.update(commit);
        assert_eq!(outcome.state, State::NotInstalled);
        assert_eq!(outcome.reason.as_deref(), Some("channel 'managed': build crate must resolve below crates/channels/ in the fetched commit"));
        assert!(rig.lines("cargo.log").is_empty());
        assert!(rig.lines("systemctl.log").is_empty());
        rig.untouched();
    }

    #[test]
    fn a_managed_bridge_needs_a_real_file_or_vacant_path_in_a_protected_directory() {
        for (kind, expected) in [
            (
                "parent-link",
                "build command must not pass through a symlink",
            ),
            (
                "writable",
                "build command's parent must be a directory not writable by group or others",
            ),
            (
                "directory",
                "build command must be a regular file or not exist yet",
            ),
            (
                "file-link",
                "build command must be a regular file or not exist yet",
            ),
        ] {
            let rig = Rig::new();
            rig.setup_bridges("crates/channels/relay", true);
            let parent = rig.at("bridges");
            let live = rig.at("bridges/managed");
            match kind {
                "parent-link" => {
                    let other = rig.at("other");
                    fs::rename(&parent, &other).unwrap();
                    std::os::unix::fs::symlink(other, parent).unwrap();
                }
                "writable" => {
                    fs::set_permissions(parent, fs::Permissions::from_mode(0o770)).unwrap()
                }
                "directory" => {
                    fs::remove_file(&live).unwrap();
                    fs::create_dir(live).unwrap();
                }
                "file-link" => {
                    fs::remove_file(&live).unwrap();
                    std::os::unix::fs::symlink(rig.at("bridges/manual"), live).unwrap();
                }
                _ => panic!("unknown test case"),
            }
            let [commit, _, _] = &rig.commits;
            let outcome = rig.update(commit);
            assert_eq!(
                outcome.state,
                State::NotInstalled,
                "{kind}: {}",
                rig.log(commit)
            );
            assert_eq!(
                outcome.reason.unwrap(),
                format!("channel 'managed': {expected}")
            );
            assert!(rig.lines("cargo.log").is_empty());
            assert!(rig.lines("systemctl.log").is_empty());
            rig.untouched();
        }
    }

    #[test]
    fn a_managed_bridge_cannot_replace_an_unmanaged_command_or_be_writable_to_a_seat() {
        let rig = Rig::new();
        let [commit, _, _] = &rig.commits;
        rig.setup_bridges("crates/channels/relay", true);
        let config = rig.at("state/config.toml");
        let text = fs::read_to_string(&config).unwrap();
        fs::write(&config, text.replace("bridges/manual", "bridges/managed")).unwrap();
        let shared = rig.update(commit);
        assert_eq!(shared.state, State::NotInstalled);
        assert!(shared
            .reason
            .unwrap()
            .contains("shared with another installed binary"));
        fs::write(&config, text).unwrap();
        let seat = rig.at("state/seats/worker");
        fs::create_dir_all(&seat).unwrap();
        fs::create_dir(rig.at("owner-home")).unwrap();
        std::os::unix::fs::symlink(rig.at("bridges"), rig.at("owner-home/alias")).unwrap();
        for settings in [
            "dir = '~/alias'\n".to_owned(),
            format!(
                "dir = '{}'\n[sandbox]\nrw = ['~/alias']\n",
                rig.at(CHECKOUT).display()
            ),
        ] {
            fs::write(seat.join("seat.toml"), settings).unwrap();
            let writable = rig.update(commit);
            assert_eq!(writable.state, State::NotInstalled);
            assert_eq!(
                writable.reason.as_deref(),
                Some("channel 'managed': build command is in a seat's writable paths")
            );
        }
        assert!(rig.lines("systemctl.log").is_empty());
        assert_eq!(
            fs::read_to_string(rig.at("bridges/managed")).unwrap(),
            "old managed bridge\n"
        );
        rig.untouched();
    }

    #[test]
    fn a_refusal_from_the_staged_daemon_prevents_any_swap_or_restart() {
        let rig = Rig::new();
        let [commit, _, _] = &rig.commits;
        rig.mark("seat-report", r#"{"blocking":["alpha: the seat's working folder is not available","beta: seat config is unreadable"],"warnings":["done: the seat's working folder is not available"]}"#);
        let outcome = rig.update(commit);
        assert_eq!(outcome.state, State::NotInstalled);
        assert_eq!(outcome.step, "seat preflight");
        assert_eq!(outcome.reason.as_deref(), Some("seat preflight refused:\nalpha: the seat's working folder is not available\nbeta: seat config is unreadable"));
        assert_eq!(
            outcome.seat_warnings,
            ["done: the seat's working folder is not available"]
        );
        assert!(!outcome.swapped);
        rig.untouched();
        assert!(rig.lines("systemctl.log").is_empty());
        assert!(!rig.at("state/update/kept").exists());
    }

    #[test]
    fn the_updater_accepts_a_legacy_staged_seat_report() {
        for (report, expected) in [
            ("[]", State::Live),
            (r#"["worker: legacy refusal"]"#, State::NotInstalled),
        ] {
            let rig = Rig::new();
            let [commit, _, _] = &rig.commits;
            rig.mark("seat-report", report);
            let outcome = rig.update(commit);
            assert_eq!(outcome.state, expected, "{}", rig.log(commit));
            assert!(outcome.seat_warnings.is_empty());
            if expected == State::NotInstalled {
                assert_eq!(
                    outcome.reason.as_deref(),
                    Some("seat preflight refused:\nworker: legacy refusal")
                );
                assert!(rig.lines("systemctl.log").is_empty());
            }
        }
    }

    #[test]
    fn stopped_seat_warnings_do_not_prevent_restart() {
        let rig = Rig::new();
        let [commit, _, _] = &rig.commits;
        let warning = "done: the seat's working folder is not available";
        rig.mark(
            "seat-report",
            &serde_json::json!({"blocking": [], "warnings": [warning]}).to_string(),
        );
        let outcome = rig.update(commit);
        assert_eq!(outcome.state, State::Live, "{}", rig.log(commit));
        assert_eq!(outcome.seat_warnings, [warning]);
        assert!(outcome.reason.is_none());
        assert!(rig
            .lines("systemctl.log")
            .iter()
            .any(|line| line == "--user restart atmd.service"));
        assert!(rig
            .log(commit)
            .contains(&format!("stopped seat warning: {warning}")));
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
        // The launcher cannot be read during swap, after the preflight and the first two renames.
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
            paths: Paths::at(rig.at(state)),
            host_home: rig.at("owner-home"),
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
