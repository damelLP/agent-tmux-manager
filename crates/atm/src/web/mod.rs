//! `atm web`: synchronous loopback HTTP, with the daemon reached only on its Unix socket.

mod assets;
mod config;
mod daemon;
mod document;
mod events;
mod files;
mod pairing;
mod private;
mod push;
#[cfg(test)]
mod tests;
mod transport;

use atm_core::{
    id::{AgentId, MessageId},
    paths::Paths,
};
use atm_protocol::{SeenParams, StepBodyParams, StopParams, TraceParams, UpdateInstallParams};
use config::{Config, Policy};
use daemon::{Daemon, Fault};
use events::Feed;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::json;
use std::{
    fs,
    io::{self, Read},
    net::{Ipv4Addr, TcpListener},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
    time::Duration,
};
use tiny_http::{Header, Method, Request, Response, StatusCode};

const CSP: &str = "default-src 'none'; script-src 'self'; worker-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' blob:; connect-src 'self'; manifest-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'; frame-src 'self'";
const SMALL: usize = 4096;
const CALL: Duration = Duration::from_secs(10);
/// atmd fetches from the checkout and reads the head with git before it answers, which has thirty seconds in
/// all, and asks systemd three things with ten seconds each when it starts the updater's unit.
const UPDATE: Duration = Duration::from_secs(90);
const BAD_CODE_DELAY: Duration = Duration::from_secs(3);
pub const DEDICATED_HOST: &str = "Serve only atm web on its tailnet name. Cookies also go to other paths and ports on the same name.";
static STOP: AtomicBool = AtomicBool::new(false);

pub fn pair(paths: &Paths) -> Result<String, String> {
    let state = private::state_dir(paths).map_err(|e| e.to_string())?;
    pairing::from_dir(&state)?
        .issue()
        .map_err(|e| e.to_string())
}

pub fn unpair(paths: &Paths) -> Result<(), String> {
    let state = private::state_dir(paths).map_err(|e| e.to_string())?;
    pairing::from_dir(&state)?
        .clear()
        .map_err(|e| e.to_string())
}

pub fn run(paths: &Paths) -> Result<(), String> {
    let state = private::state_dir(paths).map_err(|e| e.to_string())?;
    let pairing = pairing::from_dir(&state)?;
    let config = Config::load(paths)?;
    config.policy(config.port)?;
    install_signals().map_err(|e| e.to_string())?;
    let listener =
        TcpListener::bind((Ipv4Addr::LOCALHOST, config.port)).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let lease = private::file(&state.join("server.lock"), true).map_err(|e| e.to_string())?;
    lease
        .try_lock()
        .map_err(|e| format!("atm web is already running, or its lock cannot be taken: {e}"))?;
    let uploads = state.join("uploads");
    private::directory(&uploads).map_err(|e| e.to_string())?;
    for file in fs::read_dir(&uploads).map_err(|e| e.to_string())? {
        let file = file.map_err(|e| e.to_string())?;
        if file.file_name().as_encoded_bytes().starts_with(b"upload-") {
            fs::remove_file(file.path()).map_err(|e| e.to_string())?;
        }
    }
    let policy = config.policy(port)?;
    eprintln!("atm web: {DEDICATED_HOST}");
    if !policy.checks_login() {
        eprintln!("atm web: no public address or login configured; browser pairing is unavailable");
    }
    let app = App {
        policy,
        state,
        daemon: Daemon {
            socket: paths.socket(),
            uploads,
        },
        pairing,
        pair_gate: Mutex::new(()),
        stream_slots: transport::Slots::streams(),
        send_slots: transport::Slots::sends(),
    };
    let daemon = app.daemon.clone();
    let pairing = app.pairing.clone();
    let follower = thread::Builder::new()
        .name("web push follower".into())
        .spawn(move || push::follow::run(&daemon, &pairing, &config.push_contact))
        .map_err(|e| format!("start web push follower: {e}"))?;
    eprintln!("atm web: listening on http://127.0.0.1:{port}");
    let served = transport::serve(listener, move |request, slot| app.handle(request, slot));
    STOP.store(true, Ordering::Relaxed);
    follower
        .join()
        .map_err(|_| "web push follower stopped unexpectedly".to_owned())?;
    served
}

fn install_signals() -> io::Result<()> {
    extern "C" fn stop(_: libc::c_int) {
        STOP.store(true, Ordering::Relaxed);
    }
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the process-wide handler sets only a lock-free atomic flag. Install before serving.
        if unsafe { libc::signal(signal, stop as *const () as libc::sighandler_t) } == libc::SIG_ERR
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

struct App {
    policy: Policy,
    state: PathBuf,
    daemon: Daemon,
    pairing: pairing::Pairing,
    pair_gate: Mutex<()>,
    stream_slots: transport::Slots,
    send_slots: transport::Slots,
}

impl App {
    fn handle(&self, mut request: Request, request_slot: transport::Slot) {
        let result = self.route(&mut request);
        match result {
            Ok(Reply::Body(body)) => {
                let _ = request.respond(body);
            }
            Ok(Reply::File(file)) => {
                let _ = request.respond(file);
            }
            Ok(Reply::Events(feed, cookie)) => {
                let Some(_stream_slot) = self.stream_slots.take() else {
                    let _ = request.respond(json_response(
                        503,
                        json!({"error": "too many open event streams"}),
                    ));
                    return;
                };
                // The stream now occupies only a stream slot, not a regular request slot.
                drop(request_slot);
                let allowed = || self.pairing.valid(cookie.as_deref());
                let _ = match feed {
                    Event::Follow(feed) => events::serve(request, &self.daemon, feed, allowed),
                    Event::Trace(params) => events::trace(request, &self.daemon, params, allowed),
                };
            }
            Err(fault) => respond_fault(request, fault),
        }
    }

    fn route(&self, request: &mut Request) -> Result<Reply, Fault> {
        let host = header(request, "Host")?;
        let login = header(request, "Tailscale-User-Login")?;
        let allowed = self.policy.allows(
            host,
            header(request, "Origin")?,
            request.method() == &Method::Post,
            login,
        );
        if !allowed {
            return Err(Fault(403, "request is not from this site and login".into()));
        }
        let (path, query) = request.url().split_once('?').unwrap_or((request.url(), ""));
        let asset = assets::get(path);
        let wanted = match path {
            _ if asset.is_some() => Method::Get,
            "/api/session" | "/api/status" | "/api/usage" => Method::Get,
            "/api/update" | "/api/update/status" | "/api/push/key" => Method::Get,
            "/api/pair" | "/api/send" | "/api/stop" | "/api/seen" => Method::Post,
            "/api/update/install" | "/api/push/subscribe" | "/api/push/unsubscribe" => Method::Post,
            _ if files::route(path).is_some() => Method::Get,
            _ if ["/api/history/", "/api/pictures/", "/api/trace/"]
                .into_iter()
                .any(|prefix| path.starts_with(prefix)) =>
            {
                Method::Get
            }
            _ => return Err(Fault(404, "not found".into())),
        };
        if request.method() != &wanted {
            return Err(Fault(405, "method not allowed".into()));
        }
        if let Some((mime, bytes)) = asset {
            let cache = if path.starts_with(assets::KATEX) {
                "public, max-age=31536000, immutable"
            } else {
                "no-store"
            };
            return Ok(Reply::Body(response_with_cache(
                200,
                mime,
                bytes.to_vec(),
                cache,
            )?));
        }
        let cookie = header(request, "Cookie")?.map(str::to_owned);
        if path == "/api/session" {
            return Ok(Reply::Body(json_response(
                200,
                self.pairing.valid(cookie.as_deref()),
            )));
        }
        if path == "/api/pair" {
            if !self.policy.is_public(host) {
                return Err(Fault(403, "pairing needs the public HTTPS address".into()));
            }
            #[derive(serde::Deserialize)]
            struct Pair {
                code: Option<String>,
            }
            // None of the gate failures above (including method and JSON) touch the code or misses.
            let input: Pair = json_body(request, SMALL)?;
            // Check immediately. Hold the rate gate during the delay, but not the state-file lock.
            // Concurrent requests are busy refusals; they do not check or consume another try.
            let _attempt = self
                .pair_gate
                .try_lock()
                .map_err(|_| Fault(503, "pairing is busy; try again".into()))?;
            let Some(cookie) = self
                .pairing
                .exchange(input.code.as_deref())
                .map_err(|_| Fault::internal())?
            else {
                thread::sleep(BAD_CODE_DELAY);
                return Err(Fault(401, pairing::BAD_CODE.into()));
            };
            let reply = json_response(200, true).with_header(http_header("Set-Cookie", &cookie)?);
            return Ok(Reply::Body(reply));
        }
        if !self.pairing.valid(cookie.as_deref()) {
            return Err(Fault(401, "device not paired".into()));
        }
        if path == "/api/status" {
            return Ok(Reply::Events(Event::Follow(Feed::Status), cookie));
        }
        if path == "/api/usage" {
            if !self.policy.is_owner(login) {
                return Err(Fault(403, "only the owner can read usage".into()));
            }
            // A cold read can start harnesses. Only this request's worker waits for it.
            let report = self.daemon.usage();
            if !self.pairing.valid(cookie.as_deref()) {
                return Err(Fault(401, "device not paired".into()));
            }
            return Ok(Reply::Body(json_response(200, report?)));
        }
        if let "/api/push/key" | "/api/push/subscribe" | "/api/push/unsubscribe" = path {
            self.owner_page(request, login, "only the owner can manage notifications")?;
            let unpaired = || Fault(401, "device not paired".into());
            let change = match path {
                "/api/push/key" => {
                    let key = self
                        .pairing
                        .push_key(cookie.as_deref())
                        .map_err(|_| Fault::internal())?
                        .ok_or_else(unpaired)?;
                    return Ok(Reply::Body(json_response(200, push::public_key(&key))));
                }
                "/api/push/subscribe" => {
                    let input: push::Subscription = json_body(request, SMALL)?;
                    if push::origin(&input.endpoint).is_none() {
                        return Err(Fault::bad(push::ADDRESS_REFUSED));
                    }
                    if input.keys.decode().is_none() {
                        return Err(Fault::bad("invalid push subscription keys"));
                    }
                    pairing::PushChange::Subscribe(input)
                }
                _ => {
                    #[derive(serde::Deserialize)]
                    struct Unsubscribe {
                        endpoint: String,
                    }
                    pairing::PushChange::Unsubscribe(
                        json_body::<Unsubscribe>(request, SMALL)?.endpoint,
                    )
                }
            };
            if !self
                .pairing
                .update_push(cookie.as_deref(), change)
                .map_err(|_| Fault::internal())?
            {
                return Err(unpaired());
            }
            return Ok(Reply::Body(json_response(200, true)));
        }
        if let "/api/update" | "/api/update/status" | "/api/update/install" = path {
            // atmd then asks the same of this channel: its settings must mark it (`update = true`).
            self.owner_page(request, login, "only the owner can update atm")?;
            let answer = match path {
                // atmd fetches main of the owner's checkout before it answers.
                "/api/update" => self.daemon.action("update.candidate", json!({}), UPDATE),
                "/api/update/status" => self.daemon.action("update.status", json!({}), CALL),
                _ => {
                    // The page names one commit and nothing else. That it must be the head of main, and
                    // not what is live, is said here, where a page cannot leave it out.
                    #[derive(serde::Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct Install {
                        commit: String,
                    }
                    let Install { commit } = json_body(request, SMALL)?;
                    let params = UpdateInstallParams {
                        commit,
                        notify: Vec::new(),
                        head: true,
                    };
                    // An update that was started is running whoever hears of it: that answer is given.
                    let (status, answer) = self.daemon.install(params, UPDATE)?;
                    return Ok(Reply::Body(json_response(status, answer)));
                }
            };
            // What was read is not handed to a browser that was unpaired meanwhile.
            if !self.pairing.valid(cookie.as_deref()) {
                return Err(Fault(401, "device not paired".into()));
            }
            return Ok(Reply::Body(json_response(200, answer?)));
        }
        if let Some(agent) = path.strip_prefix("/api/history/") {
            let last = match query {
                "" => 50,
                query => query
                    .strip_prefix("last=")
                    .and_then(|n| n.parse::<usize>().ok())
                    .filter(|&n| n > 0)
                    .ok_or_else(|| Fault::bad("invalid history size"))?,
            };
            let agent: AgentId = agent.parse().map_err(|_| Fault::bad("invalid agent id"))?;
            return Ok(Reply::Events(
                Event::Follow(Feed::History(agent, last)),
                cookie,
            ));
        }
        if let Some(path) = path.strip_prefix("/api/trace/") {
            // Site admission and pairing are not trace permission. If the site admits more
            // logins in the future, the trace still needs the exact owner principal.
            if !self.policy.is_owner(login) {
                return Err(Fault(403, "only the owner can read traces".into()));
            }
            return self.trace(path, query, cookie);
        }
        if let Some((id, form)) = files::route(path) {
            if !self.policy.is_owner(login) {
                return Err(Fault(403, "only the owner can read message files".into()));
            }
            let paired = || self.pairing.valid(cookie.as_deref());
            let file = files::prepare(&self.daemon, &self.state, id, query, form, paired);
            if !paired() {
                return Err(Fault(401, "device not paired".into()));
            }
            return file;
        }
        if let Some(path) = path.strip_prefix("/api/pictures/") {
            let (id, number) = path
                .split_once('/')
                .ok_or_else(|| Fault::bad("expected a message and picture number"))?;
            let id: MessageId = id.parse().map_err(|_| Fault::bad("invalid message id"))?;
            let number = number
                .parse()
                .map_err(|_| Fault::bad("invalid picture number"))?;
            let (mime, bytes) = self.daemon.picture(id, number)?;
            return Ok(Reply::Body(response(200, mime, bytes)?));
        }
        let value = match path {
            "/api/send" => {
                // Large sends also hold an ordinary slot. Admit only four before reading a body.
                let _send = self.send_slots.take().ok_or_else(|| {
                    Fault(503, "Too many messages are being sent. Try again.".into())
                })?;
                self.daemon.send(json_body(request, daemon::SEND_LIMIT)?)?
            }
            "/api/seen" => self.daemon.action(
                "seen",
                json!(json_body::<SeenParams>(request, SMALL)?),
                CALL,
            )?,
            "/api/stop" => self.daemon.action(
                "stop",
                json!(json_body::<StopParams>(request, SMALL)?),
                crate::stop::WAIT,
            )?,
            _ => return Err(Fault(404, "not found".into())),
        };
        Ok(Reply::Body(json_response(200, value)))
    }

    fn owner_page(
        &self,
        request: &Request,
        login: Option<&str>,
        not_owner: &str,
    ) -> Result<(), Fault> {
        // Site admission and pairing are not owner permission. If a browser says where the
        // request comes from, it must also say this site's own page. The POST origin is checked above.
        if !self.policy.is_owner(login) {
            return Err(Fault(403, not_owner.into()));
        }
        if header(request, "Sec-Fetch-Site")?.is_some_and(|site| site != "same-origin") {
            return Err(Fault(403, "request is not from this site's page".into()));
        }
        Ok(())
    }

    fn trace(&self, path: &str, query: &str, cookie: Option<String>) -> Result<Reply, Fault> {
        let (id, step) = path
            .split_once("/step/")
            .map_or((path, None), |(id, n)| (id, Some(n)));
        let id: AgentId = id.parse().map_err(|_| Fault::bad("invalid agent id"))?;
        let id = id.to_string();
        let (mut before, mut run) = (None, None);
        for pair in query.split('&').filter(|_| !query.is_empty()) {
            match pair.split_once('=') {
                Some(("before", turn)) if before.is_none() && step.is_none() => {
                    before = Some(positive(turn).ok_or_else(|| Fault::bad("invalid trace turn"))?);
                }
                Some(("run", name))
                    if run.is_none()
                        && !name.is_empty()
                        && name.len() <= 128
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)) =>
                {
                    run = Some(name.to_owned());
                }
                _ => return Err(Fault::bad("invalid trace query")),
            }
        }
        if (step.is_some() || before.is_some()) && run.is_none() {
            return Err(Fault::bad("name the trace's run"));
        }
        if let Some(step) = step {
            let step = positive(step).ok_or_else(|| Fault::bad("invalid trace step"))?;
            let body = self.daemon.step_body(StepBodyParams { id, step, run });
            if !self.pairing.valid(cookie.as_deref()) {
                return Err(Fault(401, "device not paired".into()));
            }
            return Ok(Reply::Body(json_response(200, body?)));
        }
        let follow = before.is_none();
        let params = TraceParams {
            id,
            follow,
            turns: if follow { 3 } else { 1 },
            before,
            run,
        };
        Ok(Reply::Events(Event::Trace(params), cookie))
    }
}

fn positive(input: &str) -> Option<u64> {
    input.parse().ok().filter(|&n| n > 0)
}

type Body = Response<io::Cursor<Vec<u8>>>;

enum Reply {
    Body(Body),
    File(Response<fs::File>),
    Events(Event, Option<String>),
}

enum Event {
    Follow(Feed),
    Trace(TraceParams),
}

fn header<'a>(request: &'a Request, name: &'static str) -> Result<Option<&'a str>, Fault> {
    let mut headers = request.headers().iter().filter(|h| h.field.equiv(name));
    let first = headers.next().map(|h| h.value.as_str());
    if headers.next().is_some() {
        return Err(Fault::bad(format!("multiple {name} headers")));
    }
    Ok(first)
}

fn json_body<T: DeserializeOwned>(request: &mut Request, limit: usize) -> Result<T, Fault> {
    if !header(request, "Content-Type")?
        .and_then(|h| h.split(';').next())
        .is_some_and(|h| h.trim().eq_ignore_ascii_case("application/json"))
    {
        return Err(Fault(415, "expected application/json".into()));
    }
    let too_big = || Fault(413, "request is too large".into());
    if request.body_length().is_some_and(|length| length > limit) {
        return Err(too_big());
    }
    let mut data = Vec::new();
    request
        .as_reader()
        .take((limit + 1) as u64)
        .read_to_end(&mut data)
        .map_err(|_| Fault::bad("cannot read request body"))?;
    if data.len() > limit {
        return Err(too_big());
    }
    serde_json::from_slice(&data).map_err(|_| Fault::bad("invalid JSON body"))
}

fn http_header(key: &str, value: &str) -> Result<Header, Fault> {
    Header::from_bytes(key, value).map_err(|_| Fault::internal())
}

fn response(status: u16, mime: &str, body: Vec<u8>) -> Result<Body, Fault> {
    response_with_cache(status, mime, body, "no-store")
}

fn response_with_cache(status: u16, mime: &str, body: Vec<u8>, cache: &str) -> Result<Body, Fault> {
    Ok(Response::from_data(body)
        .with_status_code(StatusCode(status))
        .with_header(http_header("Content-Type", mime)?)
        .with_header(http_header("Cache-Control", cache)?)
        .with_header(http_header("Referrer-Policy", "no-referrer")?)
        .with_header(http_header("X-Content-Type-Options", "nosniff")?)
        .with_header(http_header("Content-Security-Policy", CSP)?))
}

fn respond_fault(request: Request, Fault(status, message): Fault) {
    if files::is_request(&request) {
        files::error(request, status, message);
    } else {
        let _ = request.respond(json_response(status, json!({"error": message})));
    }
}

fn json_response(status: u16, value: impl Serialize) -> Body {
    let (status, body) = match serde_json::to_vec(&value) {
        Ok(body) => (status, body),
        Err(_) => (500, br#"{"error":"web request failed"}"#.to_vec()),
    };
    response(status, "application/json", body).unwrap_or_else(|_| {
        // No content is safe to send if the required response headers could not be built.
        Response::from_data(Vec::new()).with_status_code(StatusCode(500))
    })
}
