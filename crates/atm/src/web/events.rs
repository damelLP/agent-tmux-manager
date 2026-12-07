//! An HTTP event stream follows one daemon socket at a time. The browser can keep cached data
//! across a reconnect, then merge the replayed messages by ID.

use super::{daemon, STOP};
use crate::client::CallError;
use atm_core::id::AgentId;
use atm_protocol::{HistoryLine, StatusLine};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    io::{self, Write},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use tiny_http::Request;

const CHECK: Duration = Duration::from_millis(250);
const RETRY: Duration = Duration::from_secs(1);
const SESSION_CHECK: Duration = Duration::from_secs(1);
const HEARTBEAT: Duration = Duration::from_secs(15);

pub(super) enum Feed {
    Status,
    History(AgentId, usize),
}

pub(super) fn serve(
    request: Request,
    daemon: &daemon::Daemon,
    feed: Feed,
    allowed: impl Fn() -> bool,
) -> io::Result<()> {
    let mut stream = Stream {
        out: request.into_writer(),
        heartbeat: Instant::now() + HEARTBEAT,
    };
    // tiny_http exposes a writer so that a short event can be flushed immediately, without waiting
    // for its buffered Response reader to fill. Finish with the ordinary HTTP/1.1 chunk terminator.
    write!(
        stream.out,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
        Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
        X-Accel-Buffering: no\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
    )?;
    stream.chunk(b": atm\n\n")?;
    let mut session = SessionCheck {
        next: Instant::now(),
        live: true,
    };
    let mut running = || !STOP.load(Ordering::Relaxed) && session.allows(Instant::now(), &allowed);
    let mut online = None;
    while running() {
        let opened = daemon.owner().and_then(|me| {
            let lines = match &feed {
                Feed::Status => daemon.open("status", json!({"follow": true})),
                Feed::History(agent, last) => daemon.open("history", daemon::history(agent, *last)),
            }?;
            Ok((me, lines))
        });
        if let Ok((me, mut lines)) = opened {
            if !running() {
                break;
            }
            if matches!(&feed, Feed::History(..)) {
                changed(&mut stream, &mut online, true)?;
            }
            while running() {
                stream.heartbeat()?;
                match lines.next(Some(CHECK)) {
                    Ok(Some(value)) if running() => match event(&feed, value, &me) {
                        Ok(Some((kind, value))) => {
                            changed(&mut stream, &mut online, true)?;
                            stream.event(kind, value)?;
                        }
                        _ => break,
                    },
                    Err(CallError::Timeout) => (),
                    _ => break,
                }
            }
        }
        if !running() {
            break;
        }
        changed(&mut stream, &mut online, false)?;
        let until = Instant::now() + RETRY;
        while running() && Instant::now() < until {
            std::thread::sleep(CHECK);
            stream.heartbeat()?;
        }
    }
    stream.out.write_all(b"0\r\n\r\n")?;
    stream.out.flush()
}

// Reading an idle feed needs short waits for heartbeats and shutdown. Neither those waits nor a
// burst of messages should reopen the pairing file several times a second. A refusal ends the
// stream permanently, even across the transition out of its inner read loop.
struct SessionCheck {
    next: Instant,
    live: bool,
}

impl SessionCheck {
    fn allows(&mut self, now: Instant, verify: impl FnOnce() -> bool) -> bool {
        if self.live && now >= self.next {
            self.next = now + SESSION_CHECK;
            self.live = verify();
        }
        self.live
    }
}

fn event(
    feed: &Feed,
    data: Value,
    me: &str,
) -> Result<Option<(&'static str, Value)>, serde_json::Error> {
    Ok(match feed {
        Feed::Status => {
            let line: StatusLine = serde_json::from_value(data)?;
            Some(("status", daemon::status(line, me)))
        }
        Feed::History(..) => match serde_json::from_value::<HistoryLine>(data)? {
            HistoryLine::Message(message) => {
                #[derive(Serialize)]
                struct WebMessage {
                    #[serde(flatten)]
                    message: atm_core::message::Message,
                    html: String,
                    preview: String,
                }
                let html = crate::chat::markdown::html(&message.body);
                let preview = crate::chat::markdown::preview(&message.body);
                Some((
                    "message",
                    serde_json::to_value(WebMessage {
                        message,
                        html,
                        preview,
                    })?,
                ))
            }
            HistoryLine::End(_) => None,
        },
    })
}

fn changed(stream: &mut Stream, online: &mut Option<bool>, connected: bool) -> io::Result<()> {
    if *online != Some(connected) {
        *online = Some(connected);
        stream.event("connection", json!({"connected": connected}))?;
    }
    Ok(())
}

struct Stream {
    out: Box<dyn Write + Send>,
    heartbeat: Instant,
}

impl Stream {
    fn chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        write!(self.out, "{:x}\r\n", bytes.len())?;
        self.out.write_all(bytes)?;
        self.out.write_all(b"\r\n")?;
        self.out.flush()
    }

    fn event(&mut self, name: &str, data: impl Serialize) -> io::Result<()> {
        let data = serde_json::to_string(&data)?;
        self.chunk(format!("event: {name}\ndata: {data}\n\n").as_bytes())
    }

    fn heartbeat(&mut self) -> io::Result<()> {
        if Instant::now() >= self.heartbeat {
            self.heartbeat = Instant::now() + HEARTBEAT;
            self.chunk(b": heartbeat\n\n")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_stream_rechecks_only_once_a_second_and_a_refusal_sticks() {
        let start = Instant::now();
        let mut check = SessionCheck {
            next: start,
            live: true,
        };
        assert!(check.allows(start, || true));
        for ms in [0, 250, 500, 750, 999] {
            assert!(check.allows(start + Duration::from_millis(ms), || panic!(
                "checked too soon"
            )));
        }
        assert!(!check.allows(start + SESSION_CHECK, || false));
        assert!(!check.allows(start + SESSION_CHECK * 2, || panic!(
            "checked after refusal"
        )));
    }
}
