//! Admit ordinary requests and event streams separately.

use super::{json_response, STOP};
use serde_json::json;
use std::{
    net::TcpListener,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};
use tiny_http::{Request, Server};

const REQUEST_LIMIT: usize = 256;
const STREAM_LIMIT: usize = 64;
const SEND_LIMIT: usize = 4;
const POLL: Duration = Duration::from_millis(200);

pub(super) fn serve(
    listener: TcpListener,
    handle: impl Fn(Request, Slot) + Send + Sync + 'static,
) -> Result<(), String> {
    // tiny_http exposes no per-socket read timeout; our listener is loopback behind Tailscale Serve.
    let server = Server::from_listener(listener, None).map_err(|e| e.to_string())?;
    let requests = Slots::requests();
    let handle = Arc::new(handle);
    while !STOP.load(Ordering::Relaxed) {
        match server.recv_timeout(POLL) {
            Ok(Some(request)) => {
                let Some(slot) = requests.take() else {
                    let _ =
                        request.respond(json_response(503, json!({"error": "atm web is busy"})));
                    continue;
                };
                let handle = Arc::clone(&handle);
                let _ = thread::Builder::new()
                    .name("web request".into())
                    .spawn(move || handle(request, slot));
            }
            Ok(None) => (),
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

pub(super) struct Slots {
    active: Arc<AtomicUsize>,
    limit: usize,
}

impl Slots {
    pub fn requests() -> Self {
        Self::new(REQUEST_LIMIT)
    }

    pub fn streams() -> Self {
        Self::new(STREAM_LIMIT)
    }

    pub fn sends() -> Self {
        Self::new(SEND_LIMIT)
    }

    fn new(limit: usize) -> Self {
        Self {
            active: Arc::new(AtomicUsize::new(0)),
            limit,
        }
    }

    pub fn take(&self) -> Option<Slot> {
        self.active
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < self.limit).then_some(n + 1)
            })
            .ok()?;
        Some(Slot(Arc::clone(&self.active)))
    }
}

pub(super) struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_open_streams_have_independent_budgets() {
        let requests = Slots::requests();
        let streams = Slots::streams();
        let open: Vec<_> = (0..64).map(|_| streams.take().unwrap()).collect();
        assert!(streams.take().is_none());
        let mut in_flight: Vec<_> = (0..256).map(|_| requests.take().unwrap()).collect();
        assert!(requests.take().is_none());
        drop(in_flight.pop());
        assert!(requests.take().is_some());
        assert!(streams.take().is_none());
        drop(open);
        assert!(streams.take().is_some());
    }
}
