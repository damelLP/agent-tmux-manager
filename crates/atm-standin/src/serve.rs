//! One connection: read the request line, answer it from the world, and for a following request keep writing
//! as the world changes. A client that does not read is disconnected by the write timeout; nothing waits on it.

use crate::world::World;
use atm_core::address::Address;
use atm_core::limits::MAX_LINE;
use atm_protocol::{
    code, Answer, Body, HistoryFileLine, HistoryFileParams, HistoryImageLine, HistoryImageParams,
    HistoryLine, HistoryParams, InterruptParams, MeResult, Request, Response, SeatChoicesParams,
    SeatNewParams, SeatShowParams, SeatUpdateParams, SeenParams, SeenResult, SendParams, Sent,
    StartParams, StatusParams, StepBodyParams, StopParams, TraceLine, TraceParams, UsageRow,
    WireError,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{de::DeserializeOwned, Serialize};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long a write may block before the client counts as stuck and is dropped.
const WRITE_LIMIT: Duration = Duration::from_secs(2);
/// How often a follower checks the client is still there.
const PROBE: Duration = Duration::from_millis(250);
const DEFAULT_LAST: usize = 50;

/// The world and the signal that it changed.
pub struct Shared {
    pub world: Mutex<World>,
    pub changed: Condvar,
}

impl Shared {
    pub fn lock(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `f` on the world at the current time and wakes followers.
    pub fn change<T>(&self, f: impl FnOnce(&mut World, u64) -> T) -> T {
        let out = f(&mut self.lock(), now());
        self.changed.notify_all();
        out
    }

    /// Waits up to `PROBE` for the world's version to pass `seen`; returns the world locked.
    fn wait(&self, seen: u64) -> MutexGuard<'_, World> {
        let world = self.lock();
        if world.version != seen {
            return world;
        }
        self.changed
            .wait_timeout(world, PROBE)
            .map(|(w, _)| w)
            .unwrap_or_else(|e| e.into_inner().0)
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

struct Out<'a> {
    stream: &'a UnixStream,
    id: String,
}

impl Out<'_> {
    fn result(&mut self, value: &impl Serialize) -> io::Result<()> {
        self.write(Body::Result(serde_json::to_value(value)?))
    }

    fn error(&mut self, error: WireError) -> io::Result<()> {
        self.write(Body::Error(error))
    }

    fn write(&mut self, body: Body) -> io::Result<()> {
        let mut line = serde_json::to_vec(&Response {
            id: self.id.clone(),
            body,
        })?;
        line.push(b'\n');
        self.stream.write_all(&line)
    }

    fn hung_up(&mut self) -> bool {
        if self.stream.set_nonblocking(true).is_err() {
            return true;
        }
        let result = self.stream.read(&mut [0]);
        self.stream.set_nonblocking(false).is_err()
            || match result {
                Ok(n) => n == 0,
                Err(e) => e.kind() != io::ErrorKind::WouldBlock,
            }
    }
}

pub fn handle(shared: &Arc<Shared>, me: &Address, stream: UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut line = Vec::new();
    BufReader::new((&stream).take(MAX_LINE as u64)).read_until(b'\n', &mut line)?;
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(WRITE_LIMIT))?;
    let request: Request = match serde_json::from_slice(&line) {
        Ok(r) => r,
        Err(e) => {
            return Out {
                stream: &stream,
                id: String::new(),
            }
            .error(WireError::new(code::INVALID_PARAMS, e.to_string()))
        }
    };
    let mut out = Out {
        stream: &stream,
        id: request.id,
    };
    let params = if request.params.is_null() {
        serde_json::json!({})
    } else {
        request.params
    };
    match request.method.as_str() {
        "me" => out.result(&MeResult::Person {
            address: me.to_string(),
            unboxed: false,
        }),
        "list" => {
            let list = shared.lock().list();
            out.result(&list)
        }
        "seat.show" => with(params, &mut out, |p: SeatShowParams, out| {
            let seat = shared.lock().seat(&p.name);
            match seat {
                Ok(view) => out.result(&view),
                Err(e) => out.error(e),
            }
        }),
        "seat.choices" => with(params, &mut out, |p: SeatChoicesParams, out| {
            let choices = shared.lock().seat_choices(&p.name);
            match choices {
                Ok(result) => out.result(&result),
                Err(e) => out.error(e),
            }
        }),
        "seat.new" => with(params, &mut out, |p: SeatNewParams, out| {
            match shared.change(|w, _| w.create_seat(p)) {
                Ok(view) => out.result(&view),
                Err(e) => out.error(e),
            }
        }),
        "start" => with(params, &mut out, |p: StartParams, out| {
            match shared.change(|w, _| w.start_seat(p)) {
                Ok(started) => out.result(&started),
                Err(e) => out.error(e),
            }
        }),
        "seat.update" => with(params, &mut out, |p: SeatUpdateParams, out| {
            match shared.change(|w, _| w.update_seat(p)) {
                Ok(view) => out.result(&view),
                Err(e) => out.error(e),
            }
        }),
        "usage" => out.result(&usage(now())),
        "status" => with(params, &mut out, |p: StatusParams, out| {
            status(shared, p, out)
        }),
        "history" => with(params, &mut out, |p: HistoryParams, out| {
            history(shared, me, p, out)
        }),
        "history.image" => with(params, &mut out, |p: HistoryImageParams, out| {
            // Hold the world only for lookup. A reader with a slow socket must not stop the cast.
            let picture = shared.lock().picture(me, p.id, p.number);
            let picture = match picture {
                Ok(picture) => picture,
                Err(error) => return out.error(error),
            };
            out.result(&HistoryImageLine::Image {
                media_type: picture.info.media_type,
                bytes: picture.info.bytes,
            })?;
            for chunk in picture.bytes.chunks(MAX_LINE / 4) {
                out.result(&HistoryImageLine::Chunk(STANDARD.encode(chunk)))?;
            }
            Ok(())
        }),
        "history.file" => with(params, &mut out, |p: HistoryFileParams, out| {
            let file = shared.lock().file(me, &p);
            let (name, bytes) = match file {
                Ok(file) => file,
                Err(error) => return out.error(error),
            };
            out.result(&HistoryFileLine::File {
                name: name.into(),
                bytes: bytes.len() as u64,
            })?;
            for chunk in bytes.chunks(MAX_LINE / 4) {
                out.result(&HistoryFileLine::Chunk(STANDARD.encode(chunk)))?;
            }
            Ok(())
        }),
        "send" => with(params, &mut out, |p: SendParams, out| {
            send(shared, me, p, out)
        }),
        "seen" => with(params, &mut out, |p: SeenParams, out| {
            match shared.change(|w, _| w.seen(&p.with, &p.up_to)) {
                Ok(unseen) => out.result(&SeenResult { unseen }),
                Err(e) => out.error(e),
            }
        }),
        "interrupt" => with(params, &mut out, |p: InterruptParams, out| {
            match shared.change(|w, now| w.interrupt(me, &p.id, now)) {
                Ok(r) => out.result(&r),
                Err(e) => out.error(e),
            }
        }),
        "stop" => with(params, &mut out, |p: StopParams, out| {
            match shared.change(|w, now| w.stop(&p.id, now)) {
                Ok(r) => out.result(&r),
                Err(e) => out.error(e),
            }
        }),
        "trace" => with(params, &mut out, |p: TraceParams, out| {
            trace(shared, p, out)
        }),
        "trace.step" => with(params, &mut out, |p: StepBodyParams, out| {
            if let Err(error) = same_run(&p.id, p.run.as_deref()) {
                return out.error(error);
            }
            // Read, then write with the world unlocked: a client that does not read holds up nobody.
            let body = shared.lock().step_body(&p.id, p.step);
            match body {
                Ok(body) => out.result(&body),
                Err(e) => out.error(e),
            }
        }),
        "quiet" => out.error(WireError::new(
            code::REFUSED,
            "quiet is for agents; the stand-in plays the agents itself",
        )),
        _ => out.error(WireError::new(code::UNKNOWN_METHOD, "unknown method")),
    }
}

fn with<P: DeserializeOwned>(
    params: serde_json::Value,
    out: &mut Out<'_>,
    f: impl FnOnce(P, &mut Out<'_>) -> io::Result<()>,
) -> io::Result<()> {
    match serde_json::from_value(params) {
        Ok(p) => f(p, out),
        Err(e) => out.error(WireError::new(code::INVALID_PARAMS, e.to_string())),
    }
}

/// A local fixture, never a harness call. The protocol names reset times in seconds.
fn usage(now_ms: u64) -> [UsageRow; 7] {
    let now = (now_ms / 1000) as i64;
    let window = |harness: &str, login: &str, name: &str, percent, remaining, binding| UsageRow {
        harness: harness.into(),
        login: Some(login.into()),
        window: Some(name.into()),
        used_percent: Some(percent),
        resets_at: Some(now + remaining),
        binding,
        error: None,
    };
    [
        window("claude", "~/demo-logins/first", "5h", 96.0, 20 * 60, true),
        window(
            "claude",
            "~/demo-logins/first",
            "7d all",
            41.0,
            3 * 86_400,
            false,
        ),
        window("claude", "~/demo-logins/second", "5h", 82.0, 90 * 60, false),
        window(
            "claude",
            "~/demo-logins/second",
            "7d all",
            22.0,
            5 * 86_400,
            false,
        ),
        window("openai", "~/demo-logins/third", "5h", 48.0, 70 * 60, false),
        window("openai", "~/demo-logins/third", "7d", 12.0, 86_400, false),
        UsageRow {
            harness: "gemini".into(),
            login: Some("~/demo-logins/unreadable".into()),
            window: None,
            used_percent: None,
            resets_at: None,
            binding: false,
            error: Some("This example login could not be read.".into()),
        },
    ]
}

fn status(shared: &Shared, p: StatusParams, out: &mut Out<'_>) -> io::Result<()> {
    let (mut line, mut version) = {
        let w = shared.lock();
        (w.status(), w.version)
    };
    out.result(&line)?;
    if !p.follow {
        return Ok(());
    }
    loop {
        let next = {
            let w = shared.wait(version);
            version = w.version;
            w.status()
        };
        if next != line {
            line = next;
            out.result(&line)?;
        } else if out.hung_up() {
            return Ok(());
        }
    }
}

fn history(shared: &Shared, _me: &Address, p: HistoryParams, out: &mut Out<'_>) -> io::Result<()> {
    let with: Vec<Address> = match p.with.iter().map(|s| s.parse()).collect() {
        Ok(with) => with,
        Err(e) => return out.error(WireError::new(code::INVALID_PARAMS, format!("{e}"))),
    };
    let (backlog, mut version) = {
        let w = shared.lock();
        (w.history(&with), w.version)
    };
    let mut last = backlog.last().map_or(0, |m| m.number());
    let skip = backlog.len().saturating_sub(p.last.unwrap_or(DEFAULT_LAST));
    for m in backlog.into_iter().skip(skip) {
        out.result(&HistoryLine::Message(m))?;
    }
    if !p.follow {
        return out.result(&HistoryLine::End(true));
    }
    loop {
        let new = {
            let w = shared.wait(version);
            version = w.version;
            w.history_after(&with, last)
        };
        if new.is_empty() && out.hung_up() {
            return Ok(());
        }
        for m in new {
            last = m.number();
            out.result(&HistoryLine::Message(m))?;
        }
    }
}

fn send(shared: &Shared, me: &Address, p: SendParams, out: &mut Out<'_>) -> io::Result<()> {
    let waiting = p.wait;
    let message = match shared.change(|w, now| w.send(me, &p, now)) {
        Ok(m) => m,
        Err(e) => return out.error(e),
    };
    out.result(&Sent {
        id: message.id,
        to: message.to.to_string(),
        waiting,
        queued: None,
    })?;
    if !waiting {
        return Ok(());
    }
    // A person's wait has no limit.
    let mut version = 0;
    loop {
        let reply = {
            let w = shared.wait(version);
            version = w.version;
            w.answer_to(&message.id)
        };
        if let Some(reply) = reply {
            return out.result(&Answer { reply: Some(reply) });
        }
        if out.hung_up() {
            return Ok(());
        }
    }
}

// The stand-in never restarts an agent within a process. Name the run so the demo's
// earlier-turn and body requests make the same run-scoped round trips as real chat.
fn trace_run() -> &'static str {
    static RUN: OnceLock<String> = OnceLock::new();
    RUN.get_or_init(|| format!("{}.{}", std::process::id(), now()))
}

fn same_run(id: &str, run: Option<&str>) -> Result<(), WireError> {
    if run.is_some_and(|run| run != trace_run()) {
        return Err(WireError::new(
            code::NOT_FOUND,
            format!("{id}'s run you are reading has ended"),
        ));
    }
    Ok(())
}

fn trace(shared: &Shared, p: TraceParams, out: &mut Out<'_>) -> io::Result<()> {
    if let Err(error) = same_run(&p.id, p.run.as_deref()) {
        return out.error(error);
    }
    let (backlog, mut cursor, mut version) = {
        let w = shared.lock();
        match w.trace(&p.id, p.turns, p.before) {
            Ok((lines, cursor)) => (lines, cursor, w.version),
            Err(e) => {
                drop(w);
                return out.error(e);
            }
        }
    };
    out.result(&TraceLine::Run(trace_run().to_owned()))?;
    for line in backlog {
        out.result(&line)?;
    }
    if !p.follow {
        return out.result(&TraceLine::End(true));
    }
    out.result(&TraceLine::Live(true))?;
    loop {
        let new = {
            let w = shared.wait(version);
            version = w.version;
            w.trace_since(&p.id, cursor)
        };
        let Some((lines, next)) = new else {
            return out.result(&TraceLine::End(true));
        };
        cursor = next;
        if lines.is_empty() && out.hung_up() {
            return Ok(());
        }
        for line in lines {
            out.result(&line)?;
        }
    }
}
