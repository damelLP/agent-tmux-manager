//! One paired seat directory backed by the organisation journal. Only the
//! diagnostic names and lease are process-local.

mod caller;
mod config;
mod device;
mod mail;
mod outbound;
mod seats;

pub(crate) use caller::LocalPeer;
use outbound::{Note, Outbox};

use crate::{
    org::{
        agent_find::{self, FindCoverage, FindLease, MAX_SEATS},
        InstalledPeerVersion, OrgHandle, OrgServiceError, PeerDiagnostic,
    },
    peer_transport::*,
    server::methods::{parse_params, require_empty_peer_params, MethodError, MethodRouter},
};
use atm_core::HostId;
use atm_org::{AgentId, Incarnation, MessageId, OrgCommand, PeerBound, PeerSeats, Refusal};
use atm_protocol::{error_code, PeerFrame};
use config::Config;
use device::{Device, Observer};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch, Semaphore},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const ROUND: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_secs(1);
const FRESH: Duration = Duration::from_secs(4);
const SETUP: Duration = Duration::from_secs(5);
const RECHECK: Duration = Duration::from_millis(200);

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{0}")]
    Config(&'static str),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Tls(#[from] openssl::error::ErrorStack),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("invalid peer frame")]
    BadFrame,
    #[error("peer Hello does not match the configured host, version or journal")]
    WrongHello,
    #[error("invalid seat snapshot (expected at most {MAX_SEATS} unique project/name IDs)")]
    BadSeats,
    #[error(transparent)]
    Org(#[from] OrgServiceError),
    #[error(transparent)]
    Outbox(#[from] outbound::Error),
}

#[derive(Clone)]
struct Directory {
    host: HostId,
    peer: HostId,
    remote: Option<CachedSeats>,
}

#[derive(Clone)]
struct CachedSeats {
    expires: Option<Instant>,
    head: InstalledPeerVersion,
    names: Vec<AgentId>,
}

impl CachedSeats {
    fn online(&self, installed: Option<&InstalledPeerVersion>, now: Instant) -> bool {
        installed == Some(&self.head) && self.expires.is_some_and(|until| now < until)
    }
}

impl Directory {
    fn offline(&mut self, tx: &watch::Sender<Option<Arc<Self>>>) {
        if let Some(cache) = &mut self.remote {
            if cache.expires.take().is_some() {
                tx.send_replace(Some(Arc::new(self.clone())));
            }
        }
    }
}

#[derive(Default)]
struct RoundWarnings {
    over_cap: AtomicBool,
    refused: AtomicBool,
    foreign_holds: AtomicBool,
}

enum Round {
    Idle,
    Completed(Option<PeerSeats>),
}

struct Binding<L> {
    device: Option<Device>,
    listener: Option<L>,
}

impl<L> Binding<L> {
    fn update(&mut self, device: Option<Device>) -> bool {
        if self.device == device {
            return false;
        }
        self.device = device;
        self.listener = None;
        true
    }
}

#[derive(Serialize)]
struct Row<'a> {
    host: &'a HostId,
    name: &'a AgentId,
    online: bool,
}

fn find_lease(rx: watch::Receiver<Option<Arc<Directory>>>) -> FindLease {
    Arc::new(move |head| {
        rx.has_changed().is_ok()
            && rx
                .borrow()
                .as_ref()
                .and_then(|dir| dir.remote.as_ref())
                .is_some_and(|cache| cache.online(Some(head), Instant::now()))
    })
}

pub(super) fn register(
    router: &mut MethodRouter,
    org: OrgHandle,
    state_dir: PathBuf,
    setup: Option<(PathBuf, CancellationToken)>,
) -> Result<(), MethodError> {
    let (tx, rx) = watch::channel(None::<Arc<Directory>>);
    let coverage = if setup.is_some() {
        FindCoverage::PeerRequested(Some(find_lease(rx.clone())))
    } else {
        FindCoverage::SingleHostCandidate
    };
    agent_find::register(router, org.clone(), coverage)?;
    let (outbox, mailbox) = watch::channel(None::<Outbox>);
    let admission = Arc::new(Semaphore::new(4));
    for reply in [false, true] {
        register_send(
            router,
            org.clone(),
            rx.clone(),
            mailbox.clone(),
            Arc::clone(&admission),
            reply,
        )?;
    }
    let local_org = org.clone();
    router.register("peer.seats", ROUND, move |_, params| {
        let directory = rx.borrow().clone();
        let org = local_org.clone();
        async move {
            require_empty_peer_params(&params)?;
            let directory = directory.ok_or_else(|| {
                MethodError::new(
                    error_code::UNAVAILABLE,
                    "peer directory is not configured or failed to start",
                )
            })?;
            let PeerDiagnostic { names, installed } = org
                .peer_diagnostic(MAX_SEATS + 1)
                .await
                .map_err(|err| MethodError::new(error_code::UNAVAILABLE, err.to_string()))?;
            if names.len() > MAX_SEATS {
                return Err(MethodError::new(
                    error_code::UNAVAILABLE,
                    Error::BadSeats.to_string(),
                ));
            }
            let mut rows = names
                .iter()
                .map(|name| Row {
                    host: &directory.host,
                    name,
                    online: true,
                })
                .collect::<Vec<_>>();
            if let Some(cache) = &directory.remote {
                let online = cache.online(installed.as_ref(), Instant::now());
                rows.extend(cache.names.iter().map(|name| Row {
                    host: &directory.peer,
                    name,
                    online,
                }));
            }
            serde_json::to_value(rows).map_err(|_| {
                MethodError::new(error_code::UNAVAILABLE, "could not encode peer seats")
            })
        }
    })?;
    if let Some((path, cancel)) = setup {
        tokio::spawn(async move {
            let result = run(path, org, &tx, &cancel, (state_dir, outbox, mailbox)).await;
            if let Err(error) = result {
                if !cancel.is_cancelled() {
                    tracing::warn!(%error, "Peer directory unavailable; local server unaffected");
                }
            }
        });
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendParams {
    host: HostId,
    to: AgentId,
    body: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyParams {
    id: MessageId,
    body: String,
}

fn register_send(
    router: &mut MethodRouter,
    org: OrgHandle,
    directory: watch::Receiver<Option<Arc<Directory>>>,
    outbox: watch::Receiver<Option<Outbox>>,
    admission: Arc<Semaphore>,
    reply: bool,
) -> Result<(), MethodError> {
    let tmux = Arc::new(atm_tmux::RealTmuxClient::new());
    router.register_scoped(
        if reply { "peer.reply" } else { "peer.send" },
        Duration::from_secs(20),
        move |_, scope, params| {
            let org = org.clone();
            let directory = directory.borrow().clone();
            let outbox = outbox.clone();
            let tmux = Arc::clone(&tmux);
            let permit = Arc::clone(&admission).try_acquire_owned();
            async move {
                let (destination, id, body) = if reply {
                    let ReplyParams { id, body } = parse_params(params)?;
                    (None, Some(id), body)
                } else {
                    let SendParams { host, to, body } = parse_params(params)?;
                    (Some((host, to)), None, body)
                };
                let directory = directory.ok_or_else(|| {
                    MethodError::new(
                        error_code::UNAVAILABLE,
                        "peer directory is not configured or failed to start",
                    )
                })?;
                let refused = || {
                    MethodError::new(
                        error_code::REFUSED,
                        "peer mail requires a live local named seat and replies require its own peer inbox ID",
                    )
                };
                let peer = scope.1.as_ref().ok_or_else(refused)?;
                let _permit = permit.map_err(|_| {
                    MethodError::new(error_code::UNAVAILABLE, "peer send admission is busy")
                })?;
                let pane = peer.pane(&tmux).await.ok_or_else(refused)?;
                let (from, origin) = org
                    .peer_seat(pane, id)
                    .await
                    .map_err(|err| MethodError::new(error_code::UNAVAILABLE, err.to_string()))?
                    .ok_or_else(refused)?;
                let (host, to) = destination.or_else(|| origin.map(|origin| (origin.host, origin.from))).ok_or_else(refused)?;
                if host != directory.peer {
                    return Err(MethodError::new(error_code::REFUSED, "destination is not the configured remote host"));
                }
                if !peer.live() || scope.closed_at().is_some() {
                    return Err(refused());
                }
                let outbox = outbox.borrow().clone().ok_or_else(|| {
                    MethodError::new(error_code::UNAVAILABLE, "peer outbox is not ready")
                })?;
                let id = outbox
                    .queue(Note {
                        local: directory.host.clone(),
                        host,
                        from,
                        to,
                        body,
                    })
                    .await
                    .map_err(|err| {
                        let code = if matches!(err, outbound::Error::InvalidNote) {
                            error_code::INVALID_PARAMS
                        } else {
                            error_code::UNAVAILABLE
                        };
                        MethodError::new(code, err.to_string())
                    })?;
                Ok(serde_json::json!({ "id": id }))
            }
        },
    )
}

async fn run(
    path: PathBuf,
    org: OrgHandle,
    tx: &watch::Sender<Option<Arc<Directory>>>,
    cancel: &CancellationToken,
    (state_dir, outbox, mailbox): (
        PathBuf,
        watch::Sender<Option<Outbox>>,
        watch::Receiver<Option<Outbox>>,
    ),
) -> Result<(), Error> {
    let (done, loaded) = oneshot::channel();
    std::thread::Builder::new()
        .name("atmd-peer-config".into())
        .spawn(move || {
            let _ = done.send(Config::load(&path));
        })?;
    let cfg = within(
        Budget {
            until: Instant::now() + SETUP,
            cancel,
        },
        loaded,
    )
    .await?
    .map_err(|_| Error::Config("peer configuration read ended without a result"))??;
    let mut directory = Directory {
        host: cfg.host.clone(),
        peer: cfg.peer_host.clone(),
        remote: None,
    };
    tx.send_replace(Some(Arc::new(directory.clone())));
    let outbox_cancel = cancel.clone();
    tokio::spawn(async move {
        match Outbox::start(state_dir, outbox_cancel).await {
            Ok(handle) => {
                outbox.send_replace(Some(handle));
            }
            Err(error) => tracing::warn!(%error, "Peer outbox unavailable; directory unaffected"),
        }
    });
    // A deterministic role avoids two races for one cache and halves the work.
    let accept = cfg.host.to_string() < cfg.peer_host.to_string();
    let observer = Observer::start(cfg.bind.0.ip())?;
    let mut binding = Binding {
        device: None,
        listener: None,
    };
    let warnings = RoundWarnings::default();
    let mut reported_absent = false;
    while !cancel.is_cancelled() {
        let observed = observer.current(cancel).await;
        if binding.update(observed) {
            directory.offline(tx);
        }
        if let Some(device) = observed {
            reported_absent = false;
            let b = Budget {
                until: Instant::now() + ROUND,
                cancel,
            };
            let outbox = mailbox.borrow().clone();
            let link = Link {
                device,
                observer: &observer,
                org: &org,
                outbox: outbox.as_ref(),
                warnings: &warnings,
            };
            let round = async {
                let result = if accept {
                    received(&cfg, &mut binding.listener, &link, b).await?
                } else {
                    dial(&cfg, &link, b).await?
                };
                if let Round::Completed(Some(list)) = &result {
                    // An admitted append can survive losing its round waiter.
                    let view = within(b, org.peer_diagnostic(0)).await??;
                    if !view.installed.is_some_and(|(inc, version)| {
                        inc == list.incarnation && version == list.version
                    }) {
                        return Ok(Round::Completed(None));
                    }
                }
                Ok::<_, Error>(result)
            };
            let current = || observer.current(cancel);
            match while_current(current, device, cancel, round).await {
                Some(Ok(Round::Completed(Some(list)))) => {
                    let head = (list.incarnation, list.version);
                    let mut names = list
                        .entries
                        .into_iter()
                        .map(|entry| entry.name)
                        .collect::<Vec<_>>();
                    names.sort_unstable();
                    directory.remote = Some(CachedSeats {
                        expires: Some(Instant::now() + FRESH),
                        head,
                        names,
                    });
                    tx.send_replace(Some(Arc::new(directory.clone())));
                }
                Some(Ok(Round::Completed(None))) => {}
                Some(Ok(Round::Idle)) => continue, // No handshake work to rate-limit.
                Some(Err(error)) => tracing::debug!(%error, "Peer seat exchange did not complete"),
                None => {
                    binding.update(None);
                    directory.offline(tx);
                    continue;
                }
            }
            // Backoff rate-limits traffic, not checks of the retained listener.
            if while_current(current, device, cancel, tokio::time::sleep(RETRY))
                .await
                .is_none()
            {
                binding.update(None);
                directory.offline(tx);
            }
        } else {
            if !reported_absent {
                tracing::warn!("Peer directory waiting: bind address is not on the local tailnet interface tailscale0");
                reported_absent = true;
            }
            tokio::select! {
                () = cancel.cancelled() => break,
                () = tokio::time::sleep(RETRY) => {},
            }
        }
    }
    Ok(())
}

// Checking while the operation is pending also drops a stalled handshake or
// read immediately on observed loss. Check once more before publishing results.
async fn while_current<T, F: std::future::Future<Output = Option<Device>>>(
    mut observe: impl FnMut() -> F,
    device: Device,
    cancel: &CancellationToken,
    operation: impl std::future::Future<Output = T>,
) -> Option<T> {
    let guarded = async {
        let result = {
            tokio::pin!(operation);
            loop {
                // Start the next delay only after a check completes. Keep
                // polling the operation (including its own deadline) both
                // during the delay and while waiting on the observer.
                tokio::select! {
                    result = &mut operation => break result,
                    () = tokio::time::sleep(RECHECK) => {},
                }
                let checking = observe();
                tokio::pin!(checking);
                let (observed, completed) = tokio::select! {
                    biased;
                    observed = &mut checking => (observed, None),
                    result = &mut operation => (checking.await, Some(result)),
                };
                if observed != Some(device) {
                    return None;
                }
                if let Some(result) = completed {
                    break result;
                }
            }
        };
        // Finish any in-flight check above so a fresh query does not queue
        // behind it. Only this post-result observation can authorize output.
        (observe().await == Some(device)).then_some(result)
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        result = guarded => result,
    }
}

struct Link<'a> {
    device: Device,
    observer: &'a Observer,
    org: &'a OrgHandle,
    outbox: Option<&'a Outbox>,
    warnings: &'a RoundWarnings,
}

impl Link<'_> {
    async fn authorize(&self, b: Budget<'_>) -> Result<(), Error> {
        if within(b, self.observer.current(b.cancel)).await? == Some(self.device) {
            Ok(())
        } else {
            Err(Error::Config("peer device changed before writer handoff"))
        }
    }

    async fn command(&self, command: OrgCommand, b: Budget<'_>) -> Result<(), Error> {
        self.authorize(b).await?;
        within(b, self.org.execute(command, chrono::Utc::now())).await??;
        Ok(())
    }

    async fn hello(&self, host: &HostId, b: Budget<'_>) -> Result<(Incarnation, PeerFrame), Error> {
        let (stored, installed) = within(b, self.org.peer_hello()).await??;
        let incarnation = match stored {
            Some(id) => id,
            None => {
                let mut bytes = [0; 16];
                openssl::rand::rand_bytes(&mut bytes)?;
                let id: Incarnation = seats::hex(&bytes).try_into().map_err(|_| Error::BadFrame)?;
                self.command(OrgCommand::SetJournalIncarnation(id.clone()), b)
                    .await?;
                id
            }
        };
        let frame = PeerFrame::Hello {
            version: 2,
            host: host.clone(),
            incarnation: incarnation.to_string(),
            holds: installed.as_ref().map(seats::head),
        };
        Ok((incarnation, frame))
    }

    async fn install(
        &self,
        frame: PeerFrame,
        remote: &Incarnation,
        b: Budget<'_>,
    ) -> Result<Option<PeerSeats>, Error> {
        let list = seats::parse(frame, remote)?;
        match self
            .command(OrgCommand::InstallPeerSeats(list.clone()), b)
            .await
        {
            Ok(()) => Ok(Some(list)),
            Err(Error::Org(OrgServiceError::Refused(Refusal::PeerListConflict))) => {
                if !self.warnings.refused.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        "Peer seat list contradicts the installed list; keeping the installed list"
                    );
                }
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }
}

async fn received(
    cfg: &Config,
    listener: &mut Option<TcpListener>,
    link: &Link<'_>,
    b: Budget<'_>,
) -> Result<Round, Error> {
    if listener.is_none() {
        let socket = cfg.socket(link.device)?;
        socket.set_reuseaddr(true)?;
        socket.bind(cfg.bind.0)?;
        *listener = Some(socket.listen(4)?);
    }
    let listener = listener
        .as_ref()
        .ok_or(Error::Config("peer listener unavailable"))?;
    let (tcp, source) = match within(b, listener.accept()).await {
        Err(TransportError::Deadline) => return Ok(Round::Idle),
        result => result??,
    };
    if source.ip() != cfg.peer.0.ip() {
        return Err(Error::Config("connection from an unconfigured address"));
    }
    // The idle accept has its own bound; the entire accepted exchange has one deadline.
    let b = Budget {
        until: Instant::now() + ROUND,
        ..b
    };
    let stream = cfg.tls.server(tcp, b).await?;
    exchange(stream, &cfg.host, link, false, b)
        .await
        .map(Round::Completed)
}

async fn dial(cfg: &Config, link: &Link<'_>, b: Budget<'_>) -> Result<Round, Error> {
    let socket = cfg.socket(link.device)?;
    let mut source = cfg.bind.0;
    source.set_port(0);
    socket.bind(source)?;
    let tcp = within(b, socket.connect(cfg.peer.0)).await??;
    let stream = cfg.tls.client(tcp, b).await?;
    exchange(stream, &cfg.host, link, true, b)
        .await
        .map(Round::Completed)
}

async fn exchange(
    mut stream: PeerStream<HostId>,
    host: &HostId,
    link: &Link<'_>,
    initiator: bool,
    b: Budget<'_>,
) -> Result<Option<PeerSeats>, Error> {
    let (incarnation, remote_frame) = if initiator {
        let (incarnation, hello) = link.hello(host, b).await?;
        write_frame(&mut stream, hello, b).await?;
        (Some(incarnation), read_frame(&mut stream, b).await?)
    } else {
        (None, read_frame(&mut stream, b).await?)
    };
    let PeerFrame::Hello {
        version: 2,
        host: remote,
        incarnation: remote_inc,
        holds,
    } = remote_frame
    else {
        return Err(Error::WrongHello);
    };
    if remote == *host
        || remote != *stream.expected_peer()
        || holds.as_ref().is_some_and(|head| !seats::valid_head(head))
    {
        return Err(Error::WrongHello);
    }
    let remote_inc: Incarnation = remote_inc.try_into().map_err(|_| Error::WrongHello)?;
    let (incarnation, reply) = match incarnation {
        Some(id) => (id, None),
        None => {
            let (id, hello) = link.hello(host, b).await?;
            (id, Some(hello))
        }
    };
    link.command(
        OrgCommand::BindPeer(PeerBound {
            host: remote,
            incarnation: remote_inc.clone(),
        }),
        b,
    )
    .await?;
    if let Some(reply) = reply {
        write_frame(&mut stream, reply, b).await?;
    }
    let entries = within(b, link.org.own_peer_seats(MAX_SEATS + 1)).await??;
    let version = entries.last().map_or(0, |entry| entry.number);
    if !agent_find::sendable(entries.len(), version) {
        if !link.warnings.over_cap.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                count = entries.len(),
                version,
                "Peer round stopped: local seat list exceeds its bounds"
            );
        }
        return Err(Error::BadSeats);
    }
    let own = PeerSeats {
        incarnation,
        version,
        entries,
    };
    let local = seats::frame(&own);
    if let (
        Some(holds),
        PeerFrame::Seats {
            incarnation,
            version,
            digest,
            ..
        },
    ) = (holds, &local)
    {
        if holds.incarnation != *incarnation || holds.version > *version {
            if !link.warnings.foreign_holds.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    "Peer Hello acknowledges another journal or an ahead seat-list version"
                );
            }
        } else {
            // Informational only; never retain or rely on remote holds.
            tracing::trace!(
                acknowledged = holds.version == *version && holds.digest == *digest,
                "Peer seat-list acknowledgement"
            );
        }
    }
    let queued = match link.outbox {
        Some(outbox) => within(b, outbox.next(host, stream.expected_peer()))
            .await?
            .unwrap_or(None),
        None => None,
    };
    mail::round(
        &mut stream,
        local,
        queued,
        initiator,
        b,
        (
            async |peer, frame| {
                let Some(note) = mail::decode(peer, frame) else {
                    return Ok(false);
                };
                link.authorize(b).await?;
                Ok(link.org.receive_peer(note).await?.is_some())
            },
            async |frame| link.install(frame, &remote_inc, b).await,
        ),
        async |receipt| {
            link.authorize(b).await?;
            let outbox = link.outbox.ok_or(Error::BadFrame)?;
            within(b, outbox.resolve(host, receipt))
                .await??
                .map(|_| ())
                .ok_or(Error::BadFrame)
        },
    )
    .await
}

async fn read_frame(stream: &mut PeerStream<HostId>, b: Budget<'_>) -> Result<PeerFrame, Error> {
    let line = stream.read_line(b).await?;
    serde_json::from_slice(&line).map_err(|_| Error::BadFrame)
}

async fn write_frame(
    stream: &mut PeerStream<HostId>,
    frame: PeerFrame,
    b: Budget<'_>,
) -> Result<(), Error> {
    let mut line = serde_json::to_vec(&frame).map_err(|_| Error::BadFrame)?;
    line.push(b'\n');
    Ok(stream.write_all(&line, b).await?)
}

#[cfg(test)]
mod incoming;
#[cfg(test)]
mod incoming_tests;
#[cfg(test)]
mod mail_tests;
#[cfg(test)]
mod outbound_tests;
#[cfg(test)]
mod tests;
