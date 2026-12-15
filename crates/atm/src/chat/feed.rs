//! The daemon's streams a part follows, each on its own thread: status, one conversation, one trace. A stream that
//! breaks is opened again after a pause; the part is told to start over first, because the daemon sends the
//! backlog again on every connection. One-shot requests also run off the drawing thread.

use super::profile::Seat;
use super::{seat_create, seat_edit};
use crate::client::{self, CallError};
use atm_core::id::SeatName;
use atm_core::message::Message;
use atm_core::seat::SeatView;
use atm_protocol::{
    code, HistoryLine, HistoryParams, StatusLine, StatusParams, StopParams, StopResult, TraceLine,
    TraceParams, UsageRow,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

/// How long a stream waits before opening again.
const RETRY: Duration = Duration::from_secs(1);
/// How often a stream's thread looks to see whether it is still wanted.
const CHECK: Duration = Duration::from_millis(250);
/// How long a one-shot request waits.
const CALL_WAIT: Duration = Duration::from_secs(10);
/// How long an interrupt waits: atmd waits up to 10 seconds for the agent's worker, then 10 for the turn to end.
const INTERRUPT_WAIT: Duration = Duration::from_secs(25);
/// A cold usage probe gets up to ten seconds; allow time for the daemon's setup and reply, as in `atm usage`.
const USAGE_WAIT: Duration = Duration::from_secs(15);

/// What the threads tell the drawing thread.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // History is a common update; don't allocate a box for every message.
pub enum Update {
    Status(StatusLine),
    Usage(Result<Vec<UsageRow>, String>),
    /// The status stream broke; the text says why.
    Lost(String),
    /// A stream (re)opened: drop what it sent before. Carries the agent it is for.
    Reset(Stream),
    Message(String, Message),
    Trace(String, TraceLine),
    /// Earlier turns of an agent's trace, read back on request for the trace's generation.
    Earlier(String, u64, Vec<TraceLine>),
    /// One tool result's body: agent, step, the trace's generation it was asked for, the body.
    Body(String, u64, u64, String),
    /// The seat lookup for this profile selection's generation.
    Profile(u64, Seat),
    /// The editor closed; a successful save may invalidate a pending profile read.
    SeatEdited(SeatName, Result<seat_edit::Outcome, String>),
    /// The name popup closed. A tmux error asks for the name in the footer instead.
    SeatNamed(u64, Result<Option<SeatName>, String>),
    /// The picker of a seat's model or effort closed: what to say of it, nothing when nothing changed.
    SeatChosen(Result<Option<String>, String>),
    /// The requested defaults, tagged so a cancelled read cannot reopen a question.
    SeatDefaults(u64, Result<Box<seat_create::Proposal>, String>),
    /// A start succeeded, was refused, or was not attempted because the editor was cancelled.
    SeatCreated(Result<Option<SeatName>, String>),
    /// The outcome of an action, for the part's last line.
    Said(Result<String, String>),
    /// One answer from a confirmed stop batch.
    AgentStopped(Result<StopResult, String>),
    /// Completion of the pending send for this agent, with its status or error for the last row.
    Sent(String, Result<String, String>),
    /// The clipboard's picture, read for the draft to this agent; or why there is none.
    Picture(String, Result<super::picture::Picture, String>),
    /// The recorder finished or reached its limit; the job is turning it into text.
    Transcribing(u64),
    /// A good interim transcription. Ignore it once its job is no longer recording.
    DictationPreview(u64, String),
    /// The job finished; the ID protects the draft from a cancelled job's late result.
    Dictated(u64, Result<String, String>),
    /// atmd did not mark a conversation seen (with, up to, why): the talk pane asks again.
    NotSeen(String, String, String),
    /// A line a `:` command printed (run number, line, from its error output).
    Output(u64, String, bool),
    /// A `:` command ended: `Err` says how, when not well.
    Ran(u64, Result<(), String>),
}

/// What a trace part shows, for a request to name: the times its trace started over, and the run it is of.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shown {
    pub generation: u64,
    pub run: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stream {
    Status,
    /// A conversation: its latest messages, this many, then what comes.
    History(String, usize),
    Trace(String),
}

/// A followed stream; dropping it stops its thread and prevents any further send.
pub struct Feed {
    /// Shared with the feed thread: `Drop` sets this to `true` under the lock, and every `tx.send` checks it
    /// under the same lock. Because `run.rs` drops the old `Feed` (`feeds.retain`) before starting its
    /// replacement, no row of an old stream can ever follow its replacement's `Reset`.
    stop: Arc<Mutex<bool>>,
}

impl Drop for Feed {
    fn drop(&mut self) {
        let mut stopped = self.stop.lock().unwrap_or_else(PoisonError::into_inner);
        *stopped = true;
    }
}

fn stopped(stop: &Mutex<bool>) -> bool {
    *stop.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Sends `update` while the feed is live; returns `false` once dropped or the receiver is gone.
fn send(tx: &Sender<Update>, stop: &Mutex<bool>, update: Update) -> bool {
    let stopped = stop.lock().unwrap_or_else(PoisonError::into_inner);
    !*stopped && tx.send(update).is_ok()
}

impl Feed {
    pub fn start(socket: PathBuf, stream: Stream, tx: Sender<Update>) -> Feed {
        let stop = Arc::new(Mutex::new(false));
        let flag = Arc::clone(&stop);
        let _ = thread::Builder::new()
            .name("feed".into())
            .spawn(move || follow(&socket, &stream, &tx, &flag));
        Feed { stop }
    }
}

fn follow(socket: &Path, stream: &Stream, tx: &Sender<Update>, stop: &Mutex<bool>) {
    while !stopped(stop) {
        let outcome = once(socket, stream, tx, stop);
        if stopped(stop) {
            return;
        }
        if let (Stream::Status, Err(why)) = (stream, outcome) {
            if !send(tx, stop, Update::Lost(why)) {
                return;
            }
        }
        let mut waited = Duration::ZERO;
        while waited < RETRY && !stopped(stop) {
            thread::sleep(CHECK);
            waited += CHECK;
        }
    }
}

/// One connection, until it ends. `Err`: why it ended, to show.
fn once(
    socket: &Path,
    stream: &Stream,
    tx: &Sender<Update>,
    stop: &Mutex<bool>,
) -> Result<(), String> {
    let (method, params) = match stream {
        Stream::Status => ("status", json(&StatusParams { follow: true })),
        Stream::History(id, last) => (
            "history",
            json(&HistoryParams {
                with: vec![id.clone()],
                last: Some(*last),
                after: None,
                follow: true,
            }),
        ),
        Stream::Trace(id) => (
            "trace",
            json(&TraceParams {
                id: id.clone(),
                follow: true,
                turns: 3,
                before: None,
                run: None,
            }),
        ),
    };
    let mut lines = client::open(socket, method, params, CALL_WAIT).map_err(|e| e.to_string())?;
    // A feed dropped while it connected must not clear what its replacement has sent.
    if !send(tx, stop, Update::Reset(stream.clone())) {
        return Ok(());
    }
    loop {
        if stopped(stop) {
            return Ok(());
        }
        let value = match lines.next(Some(CHECK)) {
            Ok(Some(value)) => value,
            Ok(None) => return Err("atmd closed the connection".into()),
            Err(CallError::Timeout) => continue,
            Err(e) => return Err(e.to_string()),
        };
        let update = match stream {
            Stream::Status => parse::<StatusLine>(value).map(Update::Status),
            Stream::History(id, _) => match parse::<HistoryLine>(value)? {
                HistoryLine::Message(m) => Ok(Update::Message(id.clone(), m)),
                HistoryLine::End(_) => return Ok(()),
            },
            Stream::Trace(id) => parse::<TraceLine>(value).map(|l| Update::Trace(id.clone(), l)),
        }?;
        if !send(tx, stop, update) {
            return Ok(());
        }
    }
}

fn json(value: &impl Serialize) -> serde_json::Value {
    serde_json::to_value(value).unwrap_or_default()
}

fn parse<T: DeserializeOwned>(value: serde_json::Value) -> Result<T, String> {
    serde_json::from_value(value)
        .map_err(|e| format!("atmd sent a line this atm does not understand: {e}"))
}

/// Runs one request off the drawing thread; `done` turns its reply into an update, or none.
pub fn call<T: DeserializeOwned>(
    socket: PathBuf,
    method: &'static str,
    params: serde_json::Value,
    tx: Sender<Update>,
    done: impl FnOnce(Result<T, String>) -> Option<Update> + Send + 'static,
) {
    let _ = try_call(socket, method, params, tx, done);
}

/// As `call`, but reports a failure to start the request before its completion callback can run.
pub fn try_call<T: DeserializeOwned>(
    socket: PathBuf,
    method: &'static str,
    params: serde_json::Value,
    tx: Sender<Update>,
    done: impl FnOnce(Result<T, String>) -> Option<Update> + Send + 'static,
) -> std::io::Result<()> {
    thread::Builder::new()
        .name("call".into())
        .spawn(move || {
            let wait = match method {
                "interrupt" => INTERRUPT_WAIT,
                "usage" => USAGE_WAIT,
                _ => CALL_WAIT,
            };
            let reply = client::call(&socket, method, params, wait)
                .map_err(|e| e.to_string())
                .and_then(parse::<T>);
            if let Some(update) = done(reply) {
                let _ = tx.send(update);
            }
        })
        .map(drop)
}

/// Set the section name on its head's seat. The new heading arrives separately through status.
pub fn rename_section(
    socket: PathBuf,
    head: String,
    text: String,
    tx: Sender<Update>,
) -> std::io::Result<()> {
    thread::Builder::new()
        .name("name section".into())
        .spawn(move || {
            let params = serde_json::json!({ "name": head, "section": text });
            let reply = client::call(&socket, "seat.update", params, CALL_WAIT);
            let _ = tx.send(Update::Said(section_result(&head, reply)));
        })
        .map(drop)
}

fn section_result(
    head: &str,
    reply: Result<serde_json::Value, CallError>,
) -> Result<String, String> {
    match reply {
        Ok(value) => parse::<SeatView>(value).map(|seat| {
            if seat.section.is_some() {
                "section named".into()
            } else {
                "section name cleared".into()
            }
        }),
        Err(CallError::Daemon(e)) if e.code == code::NOT_FOUND => {
            Err(format!("no seat for {head}"))
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Read the seat off the drawing thread. A missing seat is ordinary, not a failed lookup.
pub fn seat(socket: PathBuf, id: String, generation: u64, tx: Sender<Update>) {
    let send = tx.clone();
    let started = thread::Builder::new()
        .name("seat profile".into())
        .spawn(move || {
            let result = match client::call(
                &socket,
                "seat.show",
                serde_json::json!({ "name": id }),
                Duration::from_secs(2),
            ) {
                Ok(value) => parse(value).map_or(Seat::Unavailable, Seat::Known),
                Err(CallError::Daemon(e)) if e.code == code::NOT_FOUND => Seat::Missing,
                Err(_) => Seat::Unavailable,
            };
            let _ = send.send(Update::Profile(generation, result));
        });
    if started.is_err() {
        let _ = tx.send(Update::Profile(generation, Seat::Unavailable));
    }
}

/// Carry out the individual stops in confirmation order. Finish the lead's stop before asking
/// for the next one, so the lead does not start a turn about a member going away.
pub fn stop_agents(socket: PathBuf, ids: Vec<String>, tx: Sender<Update>) -> std::io::Result<()> {
    thread::Builder::new()
        .name("stop agents".into())
        .spawn(move || {
            for id in ids {
                let result =
                    client::call(&socket, "stop", json(&StopParams { id }), crate::stop::WAIT)
                        .map_err(|e| e.to_string())
                        .and_then(parse::<StopResult>);
                if tx.send(Update::AgentStopped(result)).is_err() {
                    break;
                }
            }
        })
        .map(drop)
}

/// Reads earlier turns of a trace (all lines up to `end`) off the drawing thread.
pub fn earlier(socket: PathBuf, id: String, before: u64, shown: Shown, tx: Sender<Update>) {
    let _ = thread::Builder::new()
        .name("earlier".into())
        .spawn(move || {
            let params = json(&TraceParams {
                id: id.clone(),
                follow: false,
                turns: 1,
                before: Some(before),
                run: shown.run,
            });
            let mut got = Vec::new();
            let outcome =
                client::open(&socket, "trace", params, CALL_WAIT).and_then(|mut lines| {
                    while let Some(value) = lines.next(Some(CALL_WAIT))? {
                        match serde_json::from_value::<TraceLine>(value) {
                            Ok(TraceLine::End(_)) | Err(_) => break,
                            Ok(TraceLine::Run(_)) => (),
                            Ok(line) => got.push(line),
                        }
                    }
                    Ok(())
                });
            let update = match outcome {
                Ok(()) => Update::Earlier(id, shown.generation, got),
                Err(e) => Update::Said(Err(e.to_string())),
            };
            let _ = tx.send(update);
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::app::Kind;
    use crate::chat::fixtures::{app, text};
    use atm_protocol::WireError;

    #[test]
    fn section_refusals_use_the_normal_fault_line() {
        let daemon = |code, why| Err(CallError::Daemon(WireError::new(code, why)));
        let why = "invalid seat config: a section name must be at most 40 characters";
        let result = section_result("ux", daemon(code::INVALID_PARAMS, why));
        assert_eq!(result.as_ref().unwrap_err(), why);
        let mut a = app(Kind::Agents);
        a.update(Update::Said(result));
        assert_eq!(text(&a.footer(30).0), "NORMAL  invalid seat config: …");

        a.update(Update::Said(section_result(
            "pi-1",
            daemon(code::NOT_FOUND, "seat 'pi-1' not found"),
        )));
        assert_eq!(text(&a.footer(30).0), "NORMAL  no seat for pi-1");
    }

    #[test]
    fn dropped_feed_sends_nothing_more() {
        let (tx, rx) = std::sync::mpsc::channel();
        let stop = Arc::new(Mutex::new(false));
        let feed = Feed {
            stop: Arc::clone(&stop),
        };

        assert!(send(
            &tx,
            &stop,
            Update::Reset(Stream::History("chief".into(), 200)),
        ));
        assert!(send(&tx, &stop, Update::Lost("reconnecting".into())));
        assert!(matches!(
            rx.try_recv(),
            Ok(Update::Reset(Stream::History(id, 200))) if id == "chief"
        ));
        assert!(matches!(rx.try_recv(), Ok(Update::Lost(_))));

        drop(feed);
        assert!(stopped(&stop));
        assert!(!send(
            &tx,
            &stop,
            Update::Reset(Stream::History("chief".into(), 200)),
        ));
        assert!(!send(&tx, &stop, Update::Lost("stale".into())));
        assert!(rx.try_recv().is_err());
    }
}
