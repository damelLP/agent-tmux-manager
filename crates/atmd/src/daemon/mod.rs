//! Daemon: lock, socket, dispatch.

mod auth;
pub use auth::Caller;
pub mod agent;
mod channel;
mod file;
mod health;
mod isolation;
#[doc(hidden)]
pub mod peer;
mod people;
#[doc(hidden)]
pub use channel::{channel_child, CHILD_ARG};
pub(crate) use channel::{update_channels, UpdateChannel};
pub mod read;
mod restart;
mod rollover;
pub mod route;
pub mod schedule;
mod schedule_check;
pub mod seat;
mod shutdown;
mod start;
mod stop;
mod update;
mod usage;
mod view;
mod watch;
pub mod who;

pub use crate::pulse::Pulse;
use atm_core::harness::Harness;
use atm_core::limits::MAX_LINE;
use atm_core::paths::Paths;
use atm_protocol::{code, Body, Request, Response, SendParams, VersionResult, WireError};
use atm_sandbox::{HarnessKind, SandboxError};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use std::fs::{self, DirBuilder, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

mod state;
use state::DaemonConfig;
pub use state::{Claim, Daemon};

/// How long a following client may leave a reply unread before it is dropped (goal 8): it reconnects and reads
/// again, and nothing waits on it meanwhile.
pub const FOLLOW_WRITE: Duration = Duration::from_secs(5);

/// The bytes a following connection may have unread: what a client that stops reading fills before its write
/// times out.
const FOLLOW_BUFFER: libc::c_int = 64 * 1024;

/// The daemon's time limits.
pub struct Limits {
    /// How long a blocker waits before it is slipped in even when the agent asked for quiet.
    pub timeout: Duration,
    /// How long an agent's waiting send waits.
    pub wait_limit: Duration,
    pub follow_write: Duration,
    /// The shortest repeat a schedule may have.
    pub repeat_floor: Duration,
    /// The time between a firing's tries.
    pub retry_gap: Duration,
    /// How long one exchange with a paired daemon may take.
    pub peer_exchange: Duration,
    /// How long the peer door waits before it tries again to bind its address.
    pub peer_bind_again: Duration,
    /// How long a paired daemon that did not answer is not asked again.
    pub peer_ask_again: Duration,
    /// The pause before trying the same outbound peer message again.
    pub peer_ship_again: Duration,
}

/// Writes a request's reply lines.
pub struct Reply<'a> {
    stream: &'a UnixStream,
    id: String,
}

impl Reply<'_> {
    pub fn result(&mut self, value: &impl Serialize) -> io::Result<()> {
        self.write(Body::Result(serde_json::to_value(value)?))
    }

    pub fn error(&mut self, error: WireError) -> io::Result<()> {
        self.write(Body::Error(error))
    }

    /// This connection follows: its unread replies are bounded, and a client that leaves them unread for `limit`
    /// is dropped.
    pub fn follow(&mut self, limit: Duration) -> io::Result<()> {
        self.stream.set_write_timeout(Some(limit))?;
        let size = FOLLOW_BUFFER;
        // SAFETY: SO_SNDBUF reads one c_int from `size`, which outlives the call, on a socket we hold open.
        let set = unsafe {
            libc::setsockopt(
                self.stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                std::ptr::from_ref(&size).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if set != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn hung_up(&mut self) -> bool {
        if self.stream.set_nonblocking(true).is_err() {
            return true;
        }
        let result = self.stream.read(&mut [0]);
        self.stream.set_nonblocking(false).is_err()
            || match result {
                Ok(n) => n == 0,
                Err(error) => error.kind() != io::ErrorKind::WouldBlock,
            }
    }

    fn result_frame(&self, value: &impl Serialize) -> io::Result<Vec<u8>> {
        self.frame(Body::Result(serde_json::to_value(value)?))
    }

    /// Start a complete serialized response while authorization is locked, without waiting for the reader.
    fn start_frame(&self, line: &[u8]) -> io::Result<usize> {
        // SAFETY: line is live for the call; send only reads it and does not retain its address.
        let n = unsafe {
            libc::send(
                self.stream.as_raw_fd(),
                line.as_ptr().cast(),
                line.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        usize::try_from(n).map_err(|_| io::Error::last_os_error())
    }

    /// Wait outside the live-run lock, without extending an already-started follow-write budget.
    fn wait_writable(&self, deadline: Instant) -> io::Result<()> {
        let mut watch = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let ms = i32::try_from(left.as_millis()).unwrap_or(i32::MAX).max(1);
            // SAFETY: watch is one writable pollfd and the stream remains open during the call.
            match unsafe { libc::poll(&mut watch, 1, ms) } {
                n if n > 0 => return Ok(()),
                0 => continue,
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
    }

    fn finish_frame(&mut self, line: &[u8], sent: usize) -> io::Result<()> {
        let rest = line
            .get(sent..)
            .ok_or_else(|| io::Error::other("invalid frame write length"))?;
        self.stream.write_all(rest)
    }

    fn write(&mut self, body: Body) -> io::Result<()> {
        self.stream.write_all(&self.frame(body)?)
    }

    fn frame(&self, body: Body) -> io::Result<Vec<u8>> {
        let response = Response {
            id: self.id.clone(),
            body,
        };
        let mut line = serde_json::to_vec(&response)?;
        line.push(b'\n');
        Ok(line)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("atmd is already running ({0})")]
    AlreadyRunning(PathBuf),
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub fn run(
    mut paths: Paths,
    bwrap_exe: PathBuf,
    host_home: PathBuf,
    limits: Limits,
) -> Result<(), DaemonError> {
    // Keep one live descriptor per pinned mount until bubblewrap has inherited them. A repo
    // with hundreds of worktrees alone can exceed systemd's default soft limit of 1024.
    if let Err(error) = raise_nofile_limit() {
        eprintln!("atmd: cannot raise the soft file descriptor limit: {error}");
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(paths.agents())?;
    fs::set_permissions(paths.agents(), fs::Permissions::from_mode(0o700))?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(paths.run())?;
    fs::set_permissions(paths.run(), fs::Permissions::from_mode(0o700))?;
    let lock_path = paths.lock();
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    match lock.try_lock() {
        Ok(()) => (),
        Err(TryLockError::WouldBlock) => return Err(DaemonError::AlreadyRunning(lock_path)),
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }

    if let Err(error) = crate::turn_ledger::rotate(&paths.root) {
        eprintln!("atmd: cannot rotate the turn ledger: {error}");
    }

    let socket = paths.socket();
    let isolation = isolation::Isolation::at_startup(&mut paths, &bwrap_exe)?;
    let exe = std::env::current_exe()?;
    let daemon = Arc::new(Daemon::open(DaemonConfig {
        paths,
        launcher_exe: exe.with_file_name("atm-launcher"),
        atm_exe: exe.with_file_name("atm"),
        bwrap_exe,
        isolation,
        host_home,
        limits,
    })?);
    match fs::remove_file(&socket) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let shutdown = shutdown::Shutdown::listen()?;
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let recovery = watch::reload(&daemon);
    // After the live runs are back, so a firing is handed to the run that holds it.
    schedule::run(&daemon);
    daemon.channels().run()?;
    daemon.peers().start(&daemon, recovery);
    // An update that ended, or died, while no daemon was there to say so.
    if let Err(error) = update::tell(&daemon) {
        eprintln!("atmd: cannot say how the last update ended: {error}");
    }

    // `lock` stays in this scope through shutdown.
    let result = serve(&listener, &shutdown, &daemon);
    drop(listener);
    let removed = fs::remove_file(&socket);
    let stopped = daemon.channels().shutdown();
    result?;
    stopped?;
    removed?;
    Ok(())
}

/// The staged daemon's check-only entry point. It reads live settings, but does not open the daemon,
/// take its lock or touch its socket. Generated launch settings go in private scratch outside state.
#[doc(hidden)]
pub fn check_seats(
    mut paths: Paths,
    state: PathBuf,
    bwrap_exe: PathBuf,
    host_home: PathBuf,
    atm_exe: PathBuf,
    limits: Limits,
) -> io::Result<crate::update::SeatPreflight> {
    if !state.is_absolute() || !atm_exe.is_absolute() {
        return Err(io::Error::other(
            "state and installed atm must be absolute paths",
        ));
    }
    paths.root = fs::canonicalize(state)?;
    let isolation = isolation::read(&paths)?;
    start::check_seats(&DaemonConfig {
        paths,
        bwrap_exe,
        host_home,
        atm_exe,
        isolation,
        limits,
        launcher_exe: PathBuf::new(),
    })
}

fn raise_nofile_limit() -> io::Result<()> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes to a valid rlimit, then setrlimit reads it synchronously.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return Err(io::Error::last_os_error());
        }
        if limit.rlim_cur < limit.rlim_max {
            // Children inherit this limit: the launcher and bubblewrap still need the pins.
            // Bubblewrap closes the pins before running the harness or check command, so
            // the higher limit does not force high descriptor numbers on select() callers.
            limit.rlim_cur = limit.rlim_max;
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

fn serve(
    listener: &UnixListener,
    shutdown: &shutdown::Shutdown,
    daemon: &Arc<Daemon>,
) -> io::Result<()> {
    let identity = who::Identity::probe();
    while shutdown.next(listener)? {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                continue
            }
            Err(error) => return Err(error),
        };
        let accepted = identity.accepted(&stream);
        let daemon = Arc::clone(daemon);
        let _ = thread::Builder::new().spawn(move || {
            let _ = handle(&daemon, stream, accepted);
        });
    }
    Ok(())
}

fn handle(daemon: &Arc<Daemon>, stream: UnixStream, accepted: who::Accepted) -> io::Result<()> {
    let limit = Some(Duration::from_secs(5));
    stream.set_read_timeout(limit)?;
    let mut line = Vec::new();
    BufReader::new((&stream).take(MAX_LINE as u64)).read_until(b'\n', &mut line)?;
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(limit)?;
    let request = if line.ends_with(b"\n") {
        serde_json::from_slice(&line).map_err(invalid_params)
    } else {
        Err(invalid_params("incomplete or oversized request line"))
    };
    match request {
        Ok(request) => dispatch(daemon, request, &stream, accepted),
        Err(error) => Reply {
            stream: &stream,
            id: String::new(),
        }
        .error(error),
    }
}

fn check_files(method: &str, params: &SendParams) -> Result<(), WireError> {
    match (method == "send.attach", params.files.is_empty()) {
        (true, true) => Err(invalid_params(
            "send.attach requires a non-empty files list",
        )),
        (false, false) => Err(invalid_params("use send.attach for file attachments")),
        _ => Ok(()),
    }
}

fn dispatch(
    daemon: &Arc<Daemon>,
    request: Request,
    stream: &UnixStream,
    accepted: who::Accepted,
) -> io::Result<()> {
    let Request { id, method, params } = request;
    let mut out = Reply { stream, id };
    let caller = who::who(daemon, stream, &accepted);
    drop(accepted); // Do not retain the early pidfd for a streaming reply.

    // `via`: how a caller with the owner's login came, which only the requests that update atm ask.
    let (caller, via) = match caller {
        Ok(who::Who::Local(caller, via)) => (caller, via),
        // Restricted channels never reach the table below: they have their own.
        Ok(who::Who::Channel(channel)) => {
            return channel::dispatch(daemon, &channel, &method, params, &mut out);
        }
        Ok(who::Who::Voice(channel, owner)) => {
            return channel::dispatch_voice(daemon, &channel, owner, &method, params, &mut out);
        }
        Ok(who::Who::Check(check)) => {
            return dispatch_check(daemon, check, &method, params, &mut out);
        }
        Err(error) => return out.error(error),
    };
    let result = match method.as_str() {
        "start" => invoke(params, |p| start::start(daemon, &caller, p)),
        "stop" => invoke(params, |p| stop::stop(daemon, &caller, p)),
        "restart" => invoke(object(params), |p| restart::restart(daemon, &caller, p)),
        "channel.list" => to_value(channel::list(daemon, &caller)),
        "channel.start" => invoke(params, |p| channel::start(daemon, &caller, p)),
        "channel.stop" => invoke(params, |p| channel::stop(daemon, &caller, p)),
        "channel.show" => invoke(params, |p| channel::show(daemon, &caller, p)),
        "me" => to_value(seat::me(daemon, &caller)),
        "seat.new" => invoke(params, |p| seat::new(daemon, &caller, p)),
        "seat.update" => invoke(params, |p| seat::update(daemon, &caller, p)),
        "seat.show" => invoke(params, |p| seat::show(daemon, &caller, p)),
        "seat.choices" => invoke(params, |p| seat::choices(daemon, &caller, p, &out.id)),
        "seat.rm" => invoke(params, |p| seat::rm(daemon, &caller, p)),
        "person.add" => invoke(params, |p| people::add(daemon, &caller, p)),
        "person.assistant" => invoke(params, |p| people::assistant(daemon, &caller, p)),
        "person.tz" => invoke(params, |p| people::tz(daemon, &caller, p)),
        "person.remove" => invoke(params, |p| people::remove(daemon, &caller, p)),
        "person.list" => to_value(people::list(daemon, &caller)),
        "schedule.add" => invoke(params, |p| daemon.schedules().add(daemon, &caller, p)),
        "schedule.list" => invoke(object(params), |p| daemon.schedules().list(&caller, p)),
        "schedule.rm" => invoke(params, |p| daemon.schedules().rm(daemon, &caller, p)),
        "schedule.pause" => invoke(params, |p| daemon.schedules().pause(daemon, &caller, p)),
        "schedule.resume" => invoke(params, |p| daemon.schedules().resume(daemon, &caller, p)),
        "update.install" => invoke(params, |p| update::install(daemon, &caller, &via, p)),
        "update.report" => to_value(update::report(daemon, &caller, &via)),
        "update.candidate" => to_value(update::candidate(daemon, &caller, &via)),
        "update.status" => to_value(update::status(daemon, &caller, &via)),
        "usage" => to_value(
            caller
                .manager("subscription usage")
                .and_then(|_| usage::report(daemon)),
        ),
        "health" => to_value(health::report(daemon, &caller)),
        "peer.list" => to_value(peer::list(daemon, &caller)),
        "peer.off" | "peer.on" => {
            to_value(peer::switch(daemon, &caller, params, method == "peer.off"))
        }
        // What this daemon was built from. Nothing about the machine, so every local caller may ask.
        "version" => to_value(Ok(VersionResult {
            version: atm_core::build::VERSION.to_owned(),
            commit: atm_core::build::commit().map(str::to_owned),
        })),
        "trace.step" => invoke(params, |p| view::step_body(daemon, &caller, p)),
        "interrupt" => invoke(params, |p| view::interrupt(daemon, &caller, p)),
        "seen" => invoke(params, |p| view::seen(daemon, &caller.address(), p)),
        "send" | "send.as" | "send.fyi" | "send.attach" => {
            let Some(fields) = params.as_object() else {
                return out.error(invalid_params("Send parameters must be an object"));
            };
            // SendParams treats an absent field like []. Check presence before decoding so agents
            // are refused even when they explicitly send an empty array.
            if matches!(caller, Caller::Agent(..)) {
                if method == "send.attach" || fields.contains_key("files") {
                    return out.error(refused("only people can send file attachments"));
                }
                if fields.contains_key("images") {
                    return out.error(invalid_params("Only people can send images"));
                }
            }
            return with_params(params, &mut out, |p: SendParams, out| {
                if method == "send.as" && p.as_.is_none() {
                    return out.error(invalid_params("give --as @NAME"));
                }
                if method == "send.fyi" && !p.fyi {
                    return out.error(invalid_params("give --fyi"));
                }
                if let Err(error) = check_files(&method, &p) {
                    return out.error(error);
                }
                route::send(daemon, &caller, p, out)
            });
        }
        "quiet" => {
            return with_params(params, &mut out, |p, out| {
                route::quiet(daemon, caller.address(), p, out)
            })
        }
        "history" => {
            return with_params(params, &mut out, |p, out| {
                read::history(daemon, caller.address(), p, out)
            })
        }
        "history.image" => {
            return with_params(params, &mut out, |p, out| {
                read::image(daemon, caller.address(), p, out)
            })
        }
        "history.file" => {
            return with_params(params, &mut out, |p, out| {
                file::history_file(daemon, &caller, p, out)
            })
        }
        "trace" => {
            return with_params(params, &mut out, |p, out| {
                view::trace(daemon, &caller, p, out)
            })
        }
        "status" => {
            return with_params(object(params), &mut out, |p, out| {
                view::status(daemon, &caller, &via, p, out)
            })
        }
        "list" => invoke(object(params), |p| Ok(read::list(daemon, p))),
        _ => Err(WireError::new(code::UNKNOWN_METHOD, "unknown method")),
    };
    match result {
        Ok(value) => out.write(Body::Result(value)),
        Err(error) => out.error(error),
    }
}

/// A check has no agent or owner authority. New local methods are denied here by default.
fn dispatch_check(
    daemon: &Daemon,
    caller: schedule_check::CheckCaller,
    method: &str,
    params: Value,
    out: &mut Reply<'_>,
) -> io::Result<()> {
    const RESTRICTED: &str = "a schedule check may only use atm me, list, and usage";
    match method {
        "me" => out.result(&atm_protocol::MeResult::Check { seat: caller.seat }),
        "list" => with_params(object(params), out, |p, out| {
            out.result(&read::list(daemon, p))
        }),
        "usage" if caller.can_read_usage => match usage::report(daemon) {
            Ok(report) => out.result(&report),
            Err(error) => {
                eprintln!(
                    "atmd: cannot read usage for check of {}: {}",
                    caller.seat, error.message
                );
                out.error(internal("cannot read subscription usage"))
            }
        },
        "usage" => out.error(refused(
            "only a manage seat's check can read subscription usage",
        )),
        "status" => out.error(WireError::new(code::CHECK_STATUS_REFUSED, RESTRICTED)),
        _ => out.error(refused(RESTRICTED)),
    }
}

/// Absent params read as `{}`, for methods whose every parameter has a default.
fn object(params: Value) -> Value {
    if params.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        params
    }
}

fn with_params<P: DeserializeOwned>(
    params: Value,
    out: &mut Reply<'_>,
    operation: impl FnOnce(P, &mut Reply<'_>) -> io::Result<()>,
) -> io::Result<()> {
    match serde_json::from_value(params) {
        Ok(params) => operation(params, out),
        Err(error) => out.error(invalid_params(error)),
    }
}

fn invoke<P: DeserializeOwned, T: Serialize>(
    params: Value,
    operation: impl FnOnce(P) -> Result<T, WireError>,
) -> Result<Value, WireError> {
    let params = serde_json::from_value(params).map_err(invalid_params)?;
    to_value(operation(params))
}

fn to_value<T: Serialize>(result: Result<T, WireError>) -> Result<Value, WireError> {
    serde_json::to_value(result?).map_err(internal)
}

fn available_harness(name: &str) -> Result<Harness, WireError> {
    let harness = Harness::parse(name).map_err(invalid_params)?;
    crate::harness::adapter(harness).map_err(refused)?;
    Ok(harness)
}

pub(crate) fn harness_kind(harness: Harness) -> HarnessKind {
    match harness {
        Harness::Claude => HarnessKind::Claude,
        Harness::Pi => HarnessKind::Pi,
        Harness::Codex => HarnessKind::Codex,
        Harness::Agy => HarnessKind::Agy,
        Harness::Freehand => HarnessKind::Freehand,
    }
}

fn sandbox_error(error: SandboxError) -> WireError {
    let code = match error {
        SandboxError::BadLogins(_)
        | SandboxError::MissingDir { .. }
        | SandboxError::MissingBinary { .. }
        | SandboxError::BadGitIdentity(_)
        | SandboxError::ReservedEnv(_) => code::INVALID_PARAMS,
        SandboxError::ForbiddenPath { .. }
        | SandboxError::AgentState(_)
        | SandboxError::Escalation(_)
        | SandboxError::ReadGrantEscalation(_)
        | SandboxError::WriteGrantEscalation(_)
        | SandboxError::SeatLoginPreview(_) => code::REFUSED,
        SandboxError::Io { .. } | SandboxError::CheckSetup { .. } => code::INTERNAL,
    };
    WireError::new(code, error.to_string())
}

fn internal(error: impl ToString) -> WireError {
    WireError::new(code::INTERNAL, error.to_string())
}

fn refused(message: impl Into<String>) -> WireError {
    WireError::new(code::REFUSED, message)
}

/// Synthetic sender for daemon notices, not an agent or seat that a caller can create.
const DAEMON_SENDER: &str = "atmd";

fn check_new_agent_name(name: &str) -> Result<(), WireError> {
    if name == DAEMON_SENDER {
        return Err(refused(format!("'{name}' is reserved for daemon notices")));
    }
    Ok(())
}

fn not_found(message: impl Into<String>) -> WireError {
    WireError::new(code::NOT_FOUND, message)
}

fn invalid_params(error: impl ToString) -> WireError {
    WireError::new(code::INVALID_PARAMS, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::net::Shutdown;

    #[test]
    fn reply_writes_one_line_per_call() {
        let (server, client) = UnixStream::pair().unwrap();
        let mut reply = Reply {
            stream: &server,
            id: "request".into(),
        };
        reply.result(&json!({"body": "one\ntwo"})).unwrap();
        reply.error(WireError::new(code::REFUSED, "no")).unwrap();
        server.shutdown(Shutdown::Write).unwrap();

        let mut lines = BufReader::new(client).lines();
        for expected in [
            json!({"id": "request", "result": {"body": "one\ntwo"}}),
            json!({"id": "request", "error": {"code": "refused", "message": "no"}}),
        ] {
            let actual: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            assert_eq!(actual, expected);
        }
        assert!(lines.next().is_none());
    }

    #[test]
    fn a_follower_that_stops_reading_is_dropped_once_its_bound_fills() {
        let (server, _client) = UnixStream::pair().unwrap();
        let mut reply = Reply {
            stream: &server,
            id: "request".into(),
        };
        reply.follow(Duration::from_millis(100)).unwrap();
        let line = json!({"text": "x".repeat(1000)});
        let started = std::time::Instant::now();
        let mut written = 0;
        let error = loop {
            match reply.result(&line) {
                Ok(()) => written += 1,
                Err(error) => break error,
            }
            assert!(written < 1000, "a megabyte went unread and was still taken");
        };
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn hung_up_sees_a_closed_client() {
        let (server, client) = UnixStream::pair().unwrap();
        let mut reply = Reply {
            stream: &server,
            id: "request".into(),
        };
        // Shut down, not only dropped: a child another test forks at this moment holds a copy of every
        // descriptor until it execs, and the socket stays open while any copy does.
        client.shutdown(Shutdown::Both).unwrap();
        drop(client);
        assert!(reply.hung_up());
    }

    #[test]
    fn hung_up_is_false_while_connected() {
        let (server, mut client) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut reply = Reply {
            stream: &server,
            id: "request".into(),
        };
        assert!(!reply.hung_up());

        // The probe leaves the stream blocking, so a subsequent read can wait for input.
        let peer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            client.write_all(b"x").unwrap();
        });
        let mut byte = [0];
        (&server).read_exact(&mut byte).unwrap();
        peer.join().unwrap();
        assert_eq!(byte, *b"x");
    }

    #[test]
    fn claim_is_exclusive() {
        let home = tempfile::tempdir().unwrap();
        let schedules = schedule::Scheduler::open(
            home.path().join("schedules.json"),
            atm_core::limits::REPEAT_FLOOR,
            atm_core::limits::RETRY_GAP,
            atm_core::limits::BLOCKER_TIMEOUT,
        )
        .unwrap();
        let daemon = Daemon::for_test(home.path(), schedules);
        assert!(!daemon.is_busy("x"));
        let first = daemon.claim("x").unwrap();
        assert!(daemon.is_busy("x"));
        assert!(daemon.claim("x").is_none());
        assert!(daemon.claim("y").is_some());
        drop(first);
        assert!(!daemon.is_busy("x"));
        assert!(daemon.claim("x").is_some());
    }
}
