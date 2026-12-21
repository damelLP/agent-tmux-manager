//! Owner-run chat bridges, supervised independently of the agent registry.
//!
//! A bridge's own requests come back to this daemon. [`Channels::keepers`] tells [`super::who`] which processes
//! are the keepers of this daemon's channels, so that a caller below one is known as that channel. A channel
//! with a `people` line or a `scope` is not the owner; it has a separate request table.

mod keeper;
mod process;
pub use keeper::child as channel_child;
pub use process::CHILD_ARG;
pub(crate) use process::{update_channels, UpdateChannel};

use super::{internal, not_found, read, refused, route, seat, with_params, Caller, Daemon, Reply};
use atm_core::{address::Address, id::ValidId, message::Message, paths::Paths};
use atm_protocol::{
    code, ChannelEntry, ChannelParams, ChannelScope, ChannelState, ChannelView, MeResult, WireError,
};
use process::{Files, Process, Spec};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(100);
const FIRST_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(5 * 60);
const RESET_AFTER: Duration = Duration::from_secs(60);

pub(super) struct Channels {
    files: Files,
    inner: Mutex<State>,
    wake: Condvar,
}

#[derive(Default)]
struct State {
    entries: BTreeMap<ValidId, Entry>,
    closing: bool,
    watcher: Option<JoinHandle<io::Result<()>>>,
}

struct Entry {
    spec: Spec,
    phase: Phase,
    delay: Duration,
}

enum Phase {
    Running { process: Process, since: Instant },
    Waiting(Instant),
    Stopping(Process),
    Stopped,
}

/// What a live keeper of this daemon stands for.
pub(super) enum Keeper {
    /// A channel with neither a `people` line nor a `scope` acts as the owner. `update` allows it to update
    /// atm, which no other channel may do.
    Owner {
        name: ValidId,
        update: bool,
    },
    Scoped(Scoped),
    Voice(Scoped),
}

/// The channel name and its configured guests, from the settings it was started with, never from a request.
#[derive(Clone, Debug)]
pub struct Scoped {
    pub name: ValidId,
    /// The listed people it may speak as.
    pub people: Vec<ValidId>,
    pub(super) attachments: Option<crate::attachments::AttachmentRoot>,
}

impl Scoped {
    /// Whether `address` is one of its people and is, at this moment, a listed person. The owner is never one,
    /// whatever the line says, and neither is a name the owner has not listed or has removed.
    pub(super) fn speaks_for(&self, d: &Daemon, address: &Address) -> bool {
        matches!(address, Address::Person(name) if self.has_guest(d, name))
    }

    fn has_guest(&self, d: &Daemon, name: &str) -> bool {
        self.people.iter().any(|person| person.as_str() == name) && d.people().is_listed(name)
    }

    fn me(&self, d: &Daemon, owner: Option<ValidId>) -> MeResult {
        MeResult::Channel {
            name: self.name.clone(),
            people: self
                .people
                .iter()
                .filter(|person| self.has_guest(d, person.as_str()))
                .cloned()
                .collect(),
            owner,
        }
    }

    /// Whether it may read `message`: one of its people sent or received it. A firing is neither, whoever set
    /// the schedule and whoever it is for: it is the message that starts the seat's turn. What the schedule's
    /// person then receives is a message to them and is read, though it can carry the schedule's text or
    /// what its check found: the answer, the text of a `--say` schedule, a notice that a run failed or the
    /// seat was busy.
    pub(super) fn can_read(&self, d: &Daemon, message: &Message, owner: Option<&Address>) -> bool {
        message.firing.is_none()
            && [&message.from, &message.to]
                .into_iter()
                .any(|side| Some(side) == owner || self.speaks_for(d, side))
    }
}

impl Channels {
    pub(super) fn new(paths: Paths, home: PathBuf, bwrap: PathBuf, atm_exe: PathBuf) -> Self {
        Self {
            files: Files::new(paths, home, bwrap, atm_exe),
            inner: Mutex::default(),
            wake: Condvar::new(),
        }
    }

    pub(super) fn run(self: &Arc<Self>) -> io::Result<()> {
        if let Err(error) = self.files.recover() {
            eprintln!("atmd: cannot recover channels: {error}");
        }
        let config = self.files.paths.config();
        let preferred = self.files.paths.preferred_config();
        if config != preferred {
            eprintln!("atmd: move {} to {}", config.display(), preferred.display());
        }
        match self.files.read_config(&config) {
            Ok(specs) if !specs.is_empty() => {
                let mut state = self.lock()?;
                state.entries = specs
                    .into_iter()
                    .map(|(name, spec)| (name, Entry::new(spec)))
                    .collect();
                self.ensure_watcher(&mut state)
            }
            Ok(_) => Ok(()),
            Err(error) => {
                eprintln!("atmd: cannot read channels: {error}");
                Ok(())
            }
        }
    }

    fn ensure_watcher(self: &Arc<Self>, state: &mut State) -> io::Result<()> {
        if state.watcher.is_none() {
            let channels = Arc::clone(self);
            state.watcher = Some(
                thread::Builder::new()
                    .name("channels".into())
                    .spawn(move || channels.watch())?,
            );
        }
        Ok(())
    }

    fn lock(&self) -> io::Result<MutexGuard<'_, State>> {
        self.inner.lock().map_err(poisoned)
    }

    /// The keepers of the channels that are running or stopping, each by pid and start time. A channel is
    /// started under this lock, so a bridge that calls as soon as it starts finds its keeper here.
    pub(super) fn keepers(&self) -> io::Result<HashMap<(u32, u64), Keeper>> {
        let state = self.lock()?;
        Ok(state
            .entries
            .iter()
            .filter_map(|(name, entry)| {
                let (Phase::Running { process, .. } | Phase::Stopping(process)) = &entry.phase
                else {
                    return None;
                };
                let scoped = |people| Scoped {
                    name: name.clone(),
                    people,
                    attachments: process.attachments.clone(),
                };
                let keeper = match (entry.spec.scope, &entry.spec.people) {
                    (Some(ChannelScope::SpeaksForOwner), people) => {
                        Keeper::Voice(scoped(people.clone().unwrap_or_default()))
                    }
                    (None, Some(people)) => Keeper::Scoped(scoped(people.clone())),
                    (None, None) => Keeper::Owner {
                        name: name.clone(),
                        update: entry.spec.update,
                    },
                };
                let id = process.id()?;
                Some(((id.pid, id.start), keeper))
            })
            .collect())
    }

    fn watch(&self) -> io::Result<()> {
        let mut state = self.lock()?;
        loop {
            let mut wait: Option<Duration> = None;
            let mut stopped = false;
            let closing = state.closing;
            for (name, entry) in &mut state.entries {
                stopped |= entry.tick(&self.files, name, closing);
                let next = match entry.phase {
                    Phase::Stopped => continue,
                    Phase::Waiting(at) => at.saturating_duration_since(Instant::now()),
                    _ => POLL,
                };
                wait = Some(wait.map_or(next, |other| other.min(next)));
            }
            if stopped {
                self.wake.notify_all();
            }
            state = match wait {
                Some(wait) => self.wake.wait_timeout(state, wait).map_err(poisoned)?.0,
                None if state.closing => return Ok(()),
                None => self.wake.wait(state).map_err(poisoned)?,
            };
        }
    }

    pub(super) fn shutdown(&self) -> io::Result<()> {
        let watcher = {
            let mut state = self.lock()?;
            state.closing = true;
            for (name, entry) in &mut state.entries {
                entry.begin_stop(&self.files, name);
            }
            self.wake.notify_all();
            state.watcher.take()
        };
        if let Some(watcher) = watcher {
            watcher
                .join()
                .map_err(|_| io::Error::other("channel watcher panicked"))??;
        }
        Ok(())
    }

    fn await_stop<'a>(
        &self,
        name: &ValidId,
        mut state: MutexGuard<'a, State>,
    ) -> io::Result<MutexGuard<'a, State>> {
        self.wake.notify_all();
        while state
            .entries
            .get(name)
            .is_some_and(|entry| matches!(entry.phase, Phase::Stopping(_)))
        {
            state = self.wake.wait(state).map_err(poisoned)?;
        }
        Ok(state)
    }

    fn start(self: &Arc<Self>, name: ValidId) -> Result<ChannelEntry, WireError> {
        let config = self.files.paths.config();
        let spec = self
            .files
            .read_config(&config)
            .map_err(internal)?
            .remove(&name)
            .ok_or_else(|| {
                not_found(format!(
                    "no channel '{name}' in {} or {}",
                    config.display(),
                    self.files.legacy_config_path().display()
                ))
            })?;
        let mut state = self.lock().map_err(internal)?;
        check_open(&state)?;
        if let Some(entry) = state.entries.get_mut(&name) {
            if entry.spec == spec && matches!(entry.phase, Phase::Running { .. }) {
                return Ok(entry.summary(&self.files, name));
            }
            entry.begin_stop(&self.files, &name);
            state = self.await_stop(&name, state).map_err(internal)?;
            check_open(&state)?;
        }
        self.ensure_watcher(&mut state).map_err(internal)?;
        let mut entry = Entry::new(spec);
        entry.launch(&self.files, &name);
        let result = entry.summary(&self.files, name.clone());
        state.entries.insert(name, entry);
        self.wake.notify_all();
        Ok(result)
    }

    fn stop(&self, name: ValidId) -> Result<ChannelEntry, WireError> {
        let mut state = self.lock().map_err(internal)?;
        state
            .entries
            .get_mut(&name)
            .ok_or_else(|| missing(&name))?
            .begin_stop(&self.files, &name);
        let state = self.await_stop(&name, state).map_err(internal)?;
        let entry = state.entries.get(&name).ok_or_else(|| missing(&name))?;
        Ok(entry.summary(&self.files, name))
    }
}

impl Entry {
    fn new(spec: Spec) -> Self {
        Self {
            spec,
            phase: Phase::Waiting(Instant::now()),
            delay: FIRST_DELAY,
        }
    }

    fn summary(&self, files: &Files, name: ValidId) -> ChannelEntry {
        let state = match self.phase {
            Phase::Running { .. } => ChannelState::Running,
            Phase::Waiting(at) => ChannelState::Restarting {
                seconds: {
                    let left = at.saturating_duration_since(Instant::now());
                    left.as_secs() + u64::from(left.subsec_nanos() != 0)
                },
            },
            Phase::Stopping(_) => ChannelState::Stopping,
            Phase::Stopped => ChannelState::Stopped,
        };
        let last_line = if matches!(state, ChannelState::Running) {
            None
        } else {
            match files.tail(&name, 1) {
                Ok(mut tail) => tail.pop().map(|mut line| {
                    // Keep a very long line from swamping the list. The end usually holds the error.
                    let start = line.ceil_char_boundary(line.len().saturating_sub(1024));
                    line.drain(..start);
                    line
                }),
                Err(e) => Some(format!("cannot read log: {e}")),
            }
        };
        ChannelEntry {
            name,
            state,
            last_line,
        }
    }

    fn launch(&mut self, files: &Files, name: &ValidId) {
        self.phase = match files.spawn(&self.spec) {
            Ok(process) => Phase::Running {
                process,
                since: Instant::now(),
            },
            Err(e) => {
                files.report(name, e);
                self.retry(Duration::ZERO)
            }
        };
    }

    fn retry(&mut self, ran_for: Duration) -> Phase {
        if ran_for >= RESET_AFTER {
            self.delay = FIRST_DELAY;
        }
        let at = Instant::now() + self.delay;
        self.delay = (self.delay * 2).min(MAX_DELAY);
        Phase::Waiting(at)
    }

    fn begin_stop(&mut self, files: &Files, name: &ValidId) {
        let prior = std::mem::replace(&mut self.phase, Phase::Stopped);
        self.phase = match prior {
            Phase::Waiting(_) | Phase::Stopped => Phase::Stopped,
            Phase::Running { mut process, .. } => {
                if let Err(e) = process.stop() {
                    files.report(name, e);
                }
                Phase::Stopping(process)
            }
            stopping @ Phase::Stopping(_) => stopping,
        };
    }

    /// Poll one entry; `true` when a waiting stop/start request can finish.
    fn tick(&mut self, files: &Files, name: &ValidId, closing: bool) -> bool {
        let report = |error| files.report(name, error);
        let polled = match &mut self.phase {
            Phase::Waiting(at) if Instant::now() >= *at => {
                self.launch(files, name);
                return false;
            }
            Phase::Running { process, since } => {
                (process.try_wait(closing, report), Some(since.elapsed()))
            }
            Phase::Stopping(process) => (process.try_wait(closing, report), None),
            _ => return false,
        };
        match polled.0 {
            Ok(None) => return false,
            Ok(Some(_)) => {
                if let Err(e) = files.forget(name) {
                    files.report(name, e);
                }
            }
            Err(e) => {
                // Keep the record if we could not reap: a later start still checks it.
                files.report(name, e);
            }
        }
        self.phase = match polled.1 {
            Some(up) => self.retry(up),
            None => Phase::Stopped,
        };
        polled.1.is_none()
    }
}

fn poisoned<T>(_: PoisonError<T>) -> io::Error {
    io::Error::other("channel state lock poisoned")
}

fn missing(name: &ValidId) -> WireError {
    not_found(format!("no channel '{name}'"))
}

fn check_open(state: &State) -> Result<(), WireError> {
    if state.closing {
        Err(refused("the daemon is shutting down"))
    } else {
        Ok(())
    }
}

fn person(caller: &Caller) -> Result<(), WireError> {
    match caller {
        Caller::Person(_) => Ok(()),
        Caller::Agent(..) => Err(refused("only a person can use channels")),
    }
}

pub(super) fn list(d: &Daemon, caller: &Caller) -> Result<Vec<ChannelEntry>, WireError> {
    person(caller)?;
    let channels = d.channels();
    let state = channels.lock().map_err(internal)?;
    Ok(state
        .entries
        .iter()
        .map(|(name, entry)| entry.summary(&channels.files, name.clone()))
        .collect())
}

pub(super) fn show(
    d: &Daemon,
    caller: &Caller,
    params: ChannelParams,
) -> Result<ChannelView, WireError> {
    person(caller)?;
    let channels = d.channels();
    let state = channels.lock().map_err(internal)?;
    let name = params.name;
    let entry = state.entries.get(&name).ok_or_else(|| missing(&name))?;
    let log = channels.files.log(&name);
    let tail = channels.files.tail(&name, 20).map_err(internal)?;
    Ok(ChannelView {
        command: entry.spec.command.clone(),
        args: entry.spec.args.clone(),
        people: entry.spec.people.clone(),
        scope: entry.spec.scope,
        entry: entry.summary(&channels.files, name),
        log,
        tail,
    })
}

pub(super) fn start(
    d: &Daemon,
    caller: &Caller,
    params: ChannelParams,
) -> Result<ChannelEntry, WireError> {
    person(caller)?;
    let _claim = claim(d, &params.name)?;
    d.channels().start(params.name)
}

pub(super) fn stop(
    d: &Daemon,
    caller: &Caller,
    params: ChannelParams,
) -> Result<ChannelEntry, WireError> {
    person(caller)?;
    let _claim = claim(d, &params.name)?;
    d.channels().stop(params.name)
}

/// The requests of a scoped channel: a table of its own, apart from the owner's and the agents' in
/// `daemon/mod.rs`. A request that is not named here is refused, so one added there later stays closed to
/// channels until it is added here on purpose.
pub(super) fn dispatch(
    d: &Arc<Daemon>,
    channel: &Scoped,
    method: &str,
    params: serde_json::Value,
    out: &mut Reply<'_>,
) -> io::Result<()> {
    match method {
        "me" => out.result(&channel.me(d, None)),
        "send.as" => with_params(params, out, |p, out| route::send_as(d, channel, p, out)),
        "history" => with_params(params, out, |p, out| {
            read::channel_history(d, channel, None, p, out)
        }),
        "peer.off" | "peer.on" => out.error(super::peer::switch_refused()),
        "send" | "send.fyi" => out.error(refused(format!(
            "channel '{}' may not use '{method}': it sends only with --as one of its people",
            channel.name
        ))),
        _ => out.error(refused(format!(
            "channel '{}' may not use '{method}'",
            channel.name
        ))),
    }
}

/// Speaking for the owner is not being the owner. No request here takes a `Caller::Person`.
pub(super) fn dispatch_voice(
    d: &Arc<Daemon>,
    channel: &Scoped,
    owner: ValidId,
    method: &str,
    params: serde_json::Value,
    out: &mut Reply<'_>,
) -> io::Result<()> {
    match method {
        "me" => out.result(&channel.me(d, Some(owner))),
        "send" | "send.as" | "send.attach" => {
            with_params(params, out, |p: atm_protocol::SendParams, out| {
                if let Err(error) = super::check_files(method, &p) {
                    return out.error(error);
                }
                let as_guest = method == "send.as" || (method == "send.attach" && p.as_.is_some());
                route::send_voice(d, channel, &owner, as_guest, p, out)
            })
        }
        "history" => with_params(params, out, |p, out| {
            read::channel_history(d, channel, Some(&owner), p, out)
        }),
        "history.file" => with_params(params, out, |p, out| {
            let owner = Address::Person(owner.to_string());
            super::file::visible_file(d, p, |m| channel.can_read(d, m, Some(&owner)), out)
        }),
        "seat.show" => with_params(params, out, |p, out| match seat::show_channel(d, p) {
            Ok(view) => out.result(&view),
            Err(error) => out.error(error),
        }),
        _ => out.error(voice_refused()),
    }
}

pub(super) fn voice_refused() -> WireError {
    refused("a channel speaking for the owner may only send plain messages to local agents, read its conversations, show seats, and use atm me")
}

fn claim<'a>(d: &'a Daemon, name: &ValidId) -> Result<super::Claim<'a>, WireError> {
    d.claim(&format!("channel:{name}"))
        .ok_or_else(|| WireError::new(code::CONFLICT, format!("channel '{name}' is busy")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_doubles_up_to_five_minutes_and_resets_after_one_minute_up() {
        let spec = toml::from_str("name = 'relay'\ncommand = '/bin/true'").unwrap();
        let mut entry = Entry::new(spec);
        for seconds in [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300] {
            assert_eq!(entry.delay, Duration::from_secs(seconds));
            entry.retry(Duration::from_secs(59));
        }
        let before = Instant::now();
        let Phase::Waiting(at) = entry.retry(Duration::from_secs(60)) else {
            panic!("exit did not schedule a retry");
        };
        assert!(at >= before + FIRST_DELAY && at <= Instant::now() + FIRST_DELAY);
        assert_eq!(entry.delay, FIRST_DELAY * 2);
    }
}
