use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::{self, File, OpenOptions, TryLockError},
    future::Future,
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use jiff::{civil::Date, tz::TimeZone};
use qrcode::{QrCode, render::unicode::Dense1x2};
use tokio::{
    signal::unix::{Signal, SignalKind, signal},
    sync::mpsc,
    task::{AbortHandle, JoinError, JoinHandle, JoinSet},
    time::{MissedTickBehavior, interval, timeout},
};
use whatsapp_rust::{
    ConflictKind, Jid, PollVoteCiphertext, ProtocolTerminalReason, RunCompletionReason, Server,
    ShutdownReport, Timestamp,
    bot::Bot,
    client::Client,
    download::{DownloadLimits, Downloadable},
    prelude::MessageBuilderExt,
    store::SqliteStore,
    types::events::{Event, EventHandler, EventInterest, EventKind, MessageBatch, Subscription},
    waproto::whatsapp::{Message, message::AudioMessage},
};

use crate::{
    account, atm, attachment, call,
    config::{Config, LiveConfig, Route},
    echo::EchoBook,
    ingress::{self, Inbound, RecentMessages, Sender},
    poll, state,
    voice::{self, TranscribeConfig},
};

mod unknown;

const READY_TIMEOUT: Duration = Duration::from_secs(60);
const UNKNOWN_NOTICE_TIMEOUT: Duration = Duration::from_secs(8);
const NEEDS_PAIRING_FILE: &str = "needs-pairing";
const SESSION_FILES: [&str; 4] = [
    "session.db",
    "session.db-wal",
    "session.db-shm",
    "session.db-journal",
];

#[derive(Debug)]
pub struct NeedsPairing;

impl fmt::Display for NeedsPairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("needs pairing: WhatsApp unlinked this bridge.")
    }
}

impl std::error::Error for NeedsPairing {}

fn driver_ended(outcome: Result<RunCompletionReason, JoinError>) -> Result<()> {
    if let RunCompletionReason::AutoReconnectDisabled {
        protocol_error: Some(reason),
        ..
    } = outcome.context("WhatsApp run task failed")?
    {
        match reason {
            ProtocolTerminalReason::StreamErrorCode(401 | 516)
            | ProtocolTerminalReason::Conflict(
                ConflictKind::DeviceRemoved | ConflictKind::Unknown,
            ) => {
                return Err(NeedsPairing.into());
            }
            ProtocolTerminalReason::ConnectFailure(reason) if reason.is_logged_out() => {
                return Err(NeedsPairing.into());
            }
            _ => (),
        }
    }
    bail!("WhatsApp run loop ended")
}

struct StopSignals {
    interrupt: Signal,
    terminate: Signal,
}

impl StopSignals {
    fn listen() -> Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt()).context("listen for SIGINT")?,
            terminate: signal(SignalKind::terminate()).context("listen for SIGTERM")?,
        })
    }

    async fn wait(&mut self) -> &'static str {
        tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
        }
    }
}

async fn shutdown(client: &Arc<Client>, driver: JoinHandle<RunCompletionReason>) -> ShutdownReport {
    let report = client.shutdown().await;
    // A completed handle may already have been consumed by select!.
    if !driver.is_finished() {
        let _ = driver.await;
    }
    report
}

fn prepare_pair_db(dir: &Path) -> Result<(File, PathBuf)> {
    state::create_state_dir(dir)?;
    let lock = lock_state_dir(dir)?;
    let marker = dir.join(NEEDS_PAIRING_FILE);
    match fs::read(&marker) {
        Ok(contents) if contents.is_empty() => {
            // An empty marker revokes the old session. Keep a nonempty marker
            // until re-pair succeeds, but never use it to delete new credentials.
            remove_session_files(dir).context("discard revoked WhatsApp session")?;
            crate::state::write_atomic(&marker, b"awaiting successful pairing\n")
                .context("update needs-pairing marker")?;
        }
        Ok(_) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error).context("read needs-pairing marker"),
    }
    for name in SESSION_FILES {
        match fs::symlink_metadata(dir.join(name)) {
            Ok(_) => bail!(
                "state_dir already holds {name}; unlink the bridge on your phone if present, then delete state_dir before retrying"
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error).context("check for an existing session"),
        }
    }
    let db = dir.join("session.db");
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&db)
        .context("create session.db for pairing")?;
    Ok((lock, db))
}

fn remove_session_files(dir: &Path) -> Result<()> {
    // Leave the main file in place until last in case cleanup fails.
    for name in SESSION_FILES.into_iter().rev() {
        match fs::remove_file(dir.join(name)) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error).with_context(|| format!("remove {name}")),
        }
    }
    Ok(())
}

fn lock_state_dir(dir: &Path) -> Result<File> {
    state::check_state_dir(dir)?;
    // Keep the file in place so all processes lock the same inode.
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("session.lock"))
        .context("open session.lock")?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => bail!(
            "WhatsApp session is in use by another atm-wa run or pair; stop that process before retrying"
        ),
        Err(TryLockError::Error(error)) => Err(error).context("lock session.lock"),
    }
}

async fn open_bot(db: &Path) -> Result<Bot> {
    let db = std::path::absolute(db).context("resolve session.db path")?;
    // Avoid logging SDK/database errors that may contain session details.
    let backend = SqliteStore::open(db.to_str().context("session.db path is not UTF-8")?)
        .await
        .map_err(|_| anyhow::anyhow!("could not open session.db"))?;
    Bot::builder()
        .with_backend(backend)
        .skip_history_sync()
        .build()
        .await
        .map_err(|_| anyhow::anyhow!("could not load WhatsApp state from session.db"))
}

struct ReceivedEvent {
    event: Arc<Event>,
    received_at: Timestamp,
}

struct QueueEvents(mpsc::UnboundedSender<ReceivedEvent>, EventInterest);

impl EventHandler for QueueEvents {
    fn handle_event(&self, event: Arc<Event>) {
        let _ = self.0.send(ReceivedEvent {
            event,
            received_at: whatsapp_rust::time::now_utc(),
        });
    }

    fn interest(&self) -> EventInterest {
        self.1
    }
}

fn subscribe(
    client: &Client,
    kinds: &[EventKind],
) -> (Subscription, mpsc::UnboundedReceiver<ReceivedEvent>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let subscription =
        client.subscribe_handler(Arc::new(QueueEvents(tx, EventInterest::of(kinds))));
    (subscription, rx)
}

fn check_linked_number(client: &Client, expected: &str) -> Result<()> {
    let pn = client
        .pn()
        .context("session has no linked WhatsApp number")?;
    ensure!(
        pn.server == Server::Pn,
        "linked WhatsApp JID has server {}, expected {} (masked user {}, expected bot_number {})",
        pn.server,
        Server::Pn,
        mask_number(pn.user.as_str()),
        mask_number(expected)
    );
    ensure!(
        pn.user == expected,
        "linked WhatsApp number does not match bot_number (expected {}, linked {})",
        mask_number(expected),
        mask_number(pn.user.as_str())
    );
    Ok(())
}

pub(super) fn mask_number(number: &str) -> String {
    const TWO_DIGIT_CODES: &str = concat!(
        "20 27 30 31 32 33 34 36 39 40 41 43 44 45 46 47 48 49 ",
        "51 52 53 54 55 56 57 58 60 61 62 63 64 65 66 81 82 84 86 90 91 92 93 94 95 98"
    );
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return "<invalid number>".into();
    }
    let country_len = match number.as_bytes() {
        [b'1' | b'7', ..] => 1,
        [b'0', ..] => 0, // Not an international country code.
        _ if TWO_DIGIT_CODES
            .split_ascii_whitespace()
            .any(|code| number.starts_with(code)) =>
        {
            2
        }
        _ => 3,
    };
    const SUFFIX_LEN: usize = 3;
    if number.len() <= country_len + SUFFIX_LEN {
        return "x".repeat(number.len());
    }
    let suffix_start = number.len() - SUFFIX_LEN;
    let Some((country, suffix)) = number.get(..country_len).zip(number.get(suffix_start..)) else {
        return "x".repeat(number.len());
    };
    format!(
        "{country}{}{suffix}",
        "x".repeat(suffix_start - country_len)
    )
}

pub async fn pair(config: &Config) -> Result<()> {
    let mut stop = StopSignals::listen()?;
    let (_lock, db) = prepare_pair_db(&config.state_dir)?;
    let mut paired = false;
    let result = pair_session(config, &db, &mut stop, &mut paired).await;
    finish_pair(&config.state_dir, paired, result)?;
    println!("Pairing successful. You can now run atm-wa.");
    Ok(())
}

fn finish_pair(dir: &Path, paired: bool, result: Result<()>) -> Result<()> {
    if paired {
        result.context("WhatsApp linked a device; unlink it on your phone and delete state_dir before retrying")?;
        return match fs::remove_file(dir.join(NEEDS_PAIRING_FILE)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("remove needs-pairing marker after pairing"),
        };
    }
    if let Err(error) = remove_session_files(dir) {
        eprintln!(
            "atm-wa: could not discard incomplete session: {error:#}; unlink the bridge on your phone if present and delete state_dir before retrying"
        );
    }
    result.context(
        "if the bridge appeared in Linked Devices on your phone, unlink it before retrying",
    )
}

async fn pair_session(
    config: &Config,
    db: &Path,
    stop: &mut StopSignals,
    paired: &mut bool,
) -> Result<()> {
    let bot = open_bot(db).await?;
    let client = bot.client();
    let released = client.store_release();
    // WhatsApp normally sends a 515 after PairSuccess and expects a fresh login.
    client.set_auto_reconnect(true);
    let (_subscription, mut events) = subscribe(
        &client,
        &[
            EventKind::PairingQrCode,
            EventKind::PairSuccess,
            EventKind::PairError,
            EventKind::PairingQrCodesExhausted,
            EventKind::QrScannedWithoutMultidevice,
        ],
    );
    let mut driver = tokio::spawn(bot.run());
    let result = tokio::select! {
        biased;
        result = async {
            client.wait_for_socket_ready(READY_TIMEOUT).await.context("wait for the pairing socket")?;
            while let Some(event) = events.recv().await {
                match &*event.event {
                    Event::PairingQrCode(qr) => print_qr(&qr.code)?,
                    Event::PairSuccess(_) => {
                        *paired = true;
                        check_linked_number(&client, &config.bot_number)?;
                        eprintln!("atm-wa: QR accepted; waiting for the companion's first login");
                        client.wait_for_session_ready(READY_TIMEOUT).await
                            .context("wait for the first WhatsApp login after QR pairing")?;
                        return check_linked_number(&client, &config.bot_number);
                    }
                    Event::PairError(_) => bail!("WhatsApp rejected pairing"),
                    Event::PairingQrCodesExhausted(_) => bail!("the pairing QR codes expired"),
                    Event::QrScannedWithoutMultidevice(_) => bail!("the phone did not accept companion mode"),
                    _ => (),
                }
            }
            bail!("WhatsApp pairing event stream ended")
        } => result,
        signal = stop.wait() => Err(anyhow::anyhow!("pairing interrupted by {signal}")),
        _ = &mut driver => Err(anyhow::anyhow!("WhatsApp disconnected during pairing")),
    };
    let report = shutdown(&client, driver).await;
    drop(client);
    // Wait for the SDK to release its storage owners before unlinking SQLite files.
    released.wait().await;
    // A signal may have won the select while successful pairing was being published.
    *paired |= std::iter::from_fn(|| events.try_recv().ok())
        .any(|event| matches!(&*event.event, Event::PairSuccess(_)));
    result?;
    ensure!(report.is_clean(), "could not fully save the paired session");
    Ok(())
}

fn print_qr(code: &str) -> Result<()> {
    let qr = QrCode::new(code)
        .map_err(|_| anyhow::anyhow!("could not render pairing QR"))?
        .render::<Dense1x2>()
        .quiet_zone(true)
        .build();
    let mut stdout = io::stdout().lock();
    writeln!(
        stdout,
        "Scan in WhatsApp > Linked Devices > Link a Device:\n\x1b[30;47m{qr}\x1b[0m"
    )?;
    stdout.flush()?;
    Ok(())
}

pub async fn run(
    config: &Config,
    config_path: &Path,
    transcribe: Option<&TranscribeConfig>,
) -> Result<()> {
    let mut stop = StopSignals::listen()?;
    ensure!(
        config
            .state_dir
            .try_exists()
            .context("check for state_dir")?,
        "no session.db; run atm-wa pair first"
    );
    let _lock = lock_state_dir(&config.state_dir)?;
    attachment::clear_stale_transfers(&config.state_dir)?;
    let marker = config.state_dir.join(NEEDS_PAIRING_FILE);
    if marker.try_exists().context("check needs-pairing marker")? {
        return Err(NeedsPairing.into());
    }
    let db = config.state_dir.join("session.db");
    ensure!(
        db.try_exists().context("check for session.db")?,
        "no session.db; run atm-wa pair first"
    );
    let bot = open_bot(&db).await?;
    let client = bot.client();
    let released = client.store_release();
    check_linked_number(&client, &config.bot_number)
        .context("check the paired session and bot_number before running")?;
    let echo = Arc::new(EchoBook::new(config.state_dir.clone()));
    let inbound = InboundState::load(&config.state_dir, echo.clone())?;
    let polls = inbound.polls.clone();
    let live = Arc::new(LiveConfig::new(config, config_path));
    migrate_legacy_cursors(&live).context("migrate WhatsApp reply cursors")?;
    client.set_auto_reconnect(true);
    // The subscription is on the Client, not on an individual connection.
    let (_subscription, events) = subscribe(
        &client,
        &[
            EventKind::Messages,
            EventKind::Connected,
            EventKind::Disconnected,
        ],
    );

    // Keep logout separate from inbound delivery so slow processing cannot hide it.
    let (_logout_subscription, mut logout) = subscribe(&client, &[EventKind::LoggedOut]);
    let mut calls = JoinSet::new();
    let call_replies = Arc::new(call::Replies::default());
    if config.calls {
        let client = client.clone();
        let live = live.clone();
        let replies = call_replies.clone();
        let echo = echo.clone();
        let transcribe = transcribe.cloned().map(Arc::new);
        let speak = call::speak::SpeakConfig::load_atm().map(Arc::new);
        calls.spawn(call::listen(client.clone(), move |incoming| {
            let client = client.clone();
            let live = live.clone();
            let replies = replies.clone();
            let echo = echo.clone();
            let transcribe = transcribe.clone();
            let speak = speak.clone();
            async move {
                let config = live.startup();
                if !call::is_owner(&client, &incoming, &config.owner).await? {
                    return Ok(());
                }
                check_linked_number(&client, &config.bot_number)
                    .context("identity check: verify linked device")?;
                let route = live
                    .route(&config.owner)
                    .context("no owner route for call")?;
                let speech = Arc::new(call::speak::CallSpeech::new(speak, &config.atm, &route));
                let check_voice = speech.clone();
                let conversation = call::run(
                    &client,
                    &incoming,
                    &replies,
                    route.clone(),
                    |route| live.route(&route.number).as_ref() == Some(route),
                    call::TurnServices {
                        interaction: call::Interaction {
                            barge_in: config.barge_in,
                            call_filler: config.call_filler(),
                        },
                        recognize: move |wav: Vec<u8>| {
                            let transcribe = transcribe.clone();
                            async move { voice::transcribe_call(transcribe.as_deref(), &wav).await }
                        },
                        deliver: {
                            let (live, route, echo) = (live.clone(), route.clone(), echo.clone());
                            move |transcript| {
                                let (live, route, echo) =
                                    (live.clone(), route.clone(), echo.clone());
                                async move {
                                    call::relay_utterance(transcript, async |text| {
                                        ensure!(
                                            live.route(&route.number).as_ref() == Some(&route),
                                            "owner route changed during call"
                                        );
                                        send_call_message(&live.startup().atm, &echo, &route, &text)
                                            .await
                                    })
                                    .await
                                }
                            }
                        },
                        render: move |text: String| {
                            let speech = speech.clone();
                            async move { speech.synthesize(&text).await }
                        },
                    },
                );
                // Check the voice while the call connects, not before answering or listening.
                tokio::pin!(conversation);
                let ended = tokio::select! {
                    result = &mut conversation => result,
                    () = check_voice.prepare() => conversation.await,
                }?;
                if let Err(error) =
                    send_call_message(&config.atm, &echo, &route, &ended.message()).await
                {
                    eprintln!("atm-wa: call: deliver ended notice: {error:#}");
                }
                ended.result
            }
        }));
    }
    let (unknown_tx, unknown_rx) = mpsc::unbounded_channel();
    eprintln!("atm-wa: starting");
    let mut driver = tokio::spawn(bot.run());
    let result = tokio::select! {
        biased;
        Some(_) = logout.recv() => Err(NeedsPairing.into()),
        signal = stop.wait() => {
            eprintln!("atm-wa: received {signal}; stopping");
            Ok(())
        },
        outcome = &mut driver => driver_ended(outcome),
        never = call::monitor(&mut calls), if config.calls => match never {},
        result = forward_inbound(&live, &client, inbound, events, transcribe, unknown_tx) => result,
        result = forward_outbound(&live, &client, &call_replies, &echo, &polls) => result,
        never = forward_unknown_notices(config, &client, unknown_rx) => match never {},
        () = account::watch(config.account_dir.as_deref(), &client, || check_linked_number(&client, &config.bot_number)) => {
            Err(anyhow::anyhow!("WhatsApp account watcher stopped"))
        }
    };
    // Stop the isolated worker before shutting down and waiting for SDK store release.
    calls.shutdown().await;
    if !shutdown(&client, driver).await.is_clean() {
        eprintln!("atm-wa: could not fully save WhatsApp state on exit");
    }
    drop(client);
    released.wait().await;
    // A different branch (e.g. an outbound send error) can win the select
    // while the logout event is being published. Let the final log line say why.
    if result
        .as_ref()
        .is_err_and(|error| error.is::<NeedsPairing>())
        || logout.try_recv().is_ok()
    {
        if let Err(error) = crate::state::write_atomic(&marker, b"") {
            eprintln!("atm-wa: could not save needs-pairing marker: {error:#}");
        }
        return Err(NeedsPairing.into());
    }
    result
}

struct InboundState {
    recent: RecentMessages,
    echo: Arc<EchoBook>,
    polls: Arc<poll::Book>,
}

impl InboundState {
    fn load(state_dir: &Path, echo: Arc<EchoBook>) -> Result<Self> {
        Ok(Self {
            recent: RecentMessages::load(state_dir)?,
            echo,
            polls: Arc::new(poll::Book::new(state_dir)),
        })
    }
}

async fn forward_inbound(
    live: &LiveConfig,
    client: &Client,
    mut inbound: InboundState,
    mut events: mpsc::UnboundedReceiver<ReceivedEvent>,
    transcribe: Option<&TranscribeConfig>,
    unknown: mpsc::UnboundedSender<Sender<String>>,
) -> Result<()> {
    let config = live.startup();
    let timezone = TimeZone::system();
    while let Some(ReceivedEvent { event, received_at }) = events.recv().await {
        match &*event {
            Event::Connected(_) => eprintln!("atm-wa: WhatsApp connected"),
            Event::Disconnected(_) => {
                eprintln!("atm-wa: WhatsApp disconnected; waiting for reconnect")
            }
            Event::Messages(batch) => {
                if let Err(error) = check_linked_number(client, &config.bot_number) {
                    eprintln!("atm-wa: ignored WhatsApp message batch: {error}");
                    continue;
                }
                forward_batch(
                    live,
                    &mut inbound,
                    batch,
                    received_at,
                    &timezone,
                    InboundMedia {
                        transcribe,
                        render_voice: async |settings: &TranscribeConfig, audio: &AudioMessage| {
                            voice::relay(
                                audio.seconds.unwrap_or_default(),
                                voice::request(settings),
                                async {
                                    Ok(client.download(audio, DownloadLimits::default()).await?)
                                },
                            )
                            .await
                        },
                        download_file: async |media: &dyn Downloadable, file| {
                            client
                                .download_to_writer(media, file, DownloadLimits::default())
                                .await?;
                            Ok(())
                        },
                        decrypt_vote: async |poll: &poll::StoredPoll,
                                             ciphertext: PollVoteCiphertext<'_>,
                                             voter: &Jid| {
                            poll.decrypt(client, ciphertext, voter).await
                        },
                    },
                    |sender| {
                        if !unknown.is_closed() {
                            let _ = unknown.send(sender.to_owned());
                        }
                    },
                )
                .await?;
            }
            _ => (),
        }
    }
    bail!("WhatsApp event stream ended")
}

struct InboundMedia<'a, Voice, Attachment, Vote> {
    transcribe: Option<&'a TranscribeConfig>,
    render_voice: Voice,
    download_file: Attachment,
    decrypt_vote: Vote,
}

async fn forward_batch(
    live: &LiveConfig,
    inbound: &mut InboundState,
    batch: &MessageBatch,
    received_at: Timestamp,
    timezone: &TimeZone,
    media: InboundMedia<
        '_,
        impl AsyncFn(&TranscribeConfig, &AudioMessage) -> String,
        impl AsyncFn(&dyn Downloadable, File) -> Result<()>,
        impl AsyncFn(&poll::StoredPoll, PollVoteCiphertext<'_>, &Jid) -> Result<Vec<Vec<u8>>>,
    >,
    mut unknown: impl FnMut(Sender<&str>),
) -> Result<()> {
    let config = live.startup();
    for item in batch {
        let (sender, body) =
            match ingress::classify(&item.info, &item.message, media.transcribe.is_some()) {
                Ok(candidate) => candidate,
                Err(reason) => {
                    eprintln!("atm-wa: ignored WhatsApp message: {reason}");
                    continue;
                }
            };
        let id = item.info.id.as_str();
        if inbound.recent.contains(id) {
            eprintln!("atm-wa: ignored WhatsApp message: duplicate message id");
            continue;
        }
        let mapped = match sender {
            Sender::Number { number, .. } => live.route(number).map(|route| (number, route)),
            Sender::Lid(_) => None,
        };
        let Some((number, route)) = mapped else {
            eprintln!("atm-wa: ignored WhatsApp message: sender not mapped");
            // A vote for a poll cannot be attributed without a mapped thread.
            if !matches!(body, Inbound::PollVote(_)) {
                unknown(sender);
            }
            continue;
        };
        // Process media before moving on to the next message to preserve arrival order.
        let is_file = matches!(body, Inbound::File(_));
        let text = match body {
            Inbound::Text(text) => Cow::Borrowed(text),
            Inbound::Voice(audio) => {
                let Some(settings) = media.transcribe else {
                    eprintln!("atm-wa: ignored WhatsApp message: not text");
                    continue;
                };
                Cow::Owned((media.render_voice)(settings, audio).await)
            }
            Inbound::File(file) => {
                let name = file.name(id);
                let caption = file.caption();
                let attempt = async {
                    let stage = attachment::stage_dir(&config.state_dir)?;
                    let path = stage.path().join(&name);
                    file.download(&path, &media.download_file).await?;
                    let sent_at = u64::try_from(item.info.timestamp.as_millis()).ok();
                    let person = route.guest.then_some(route.address.as_str());
                    inbound
                        .echo
                        .thread(&route)
                        .record_send(atm::send_attachment(
                            &config.atm,
                            &route.agent,
                            person,
                            caption,
                            sent_at,
                            file.for_atm(&path),
                        ))
                        .await
                }
                .await;
                match attempt {
                    Ok(_) => {
                        inbound.recent.record(id)?;
                        continue;
                    }
                    Err(error) => {
                        // The agent gets the failure reason; logs don't expose file or SDK details.
                        eprintln!("atm-wa: could not save WhatsApp file {}", id.escape_debug());
                        let mut notice = format!("[file] {name} could not be saved: {error}");
                        if !caption.is_empty() {
                            notice.push('\n');
                            notice.push_str(caption);
                        }
                        Cow::Owned(notice)
                    }
                }
            }
            Inbound::PollVote(vote) => {
                let thread = inbound.polls.thread(&route);
                match thread
                    .notice(vote, &item.info.source.sender, &media.decrypt_vote)
                    .await
                {
                    Ok(notice) if live.route(number).as_ref() == Some(&route) => Cow::Owned(notice),
                    Ok(_) => {
                        eprintln!(
                            "atm-wa: ignored WhatsApp poll vote {}: route changed",
                            id.escape_debug()
                        );
                        continue;
                    }
                    Err(reason) => {
                        eprintln!(
                            "atm-wa: ignored WhatsApp poll vote {}: {reason}",
                            id.escape_debug()
                        );
                        continue;
                    }
                }
            }
        };
        match send_inbound(
            &config.atm,
            &inbound.echo,
            &route,
            &text,
            item.info.timestamp,
            received_at,
            timezone,
        )
        .await
        {
            Ok(_) => inbound.recent.record(id)?,
            Err(_) if is_file => eprintln!(
                "atm-wa: could not send WhatsApp file notice {}",
                id.escape_debug()
            ),
            Err(error) if route.guest => eprintln!(
                "atm-wa: dropping WhatsApp message: ATM person send refused or failed: {error:#}"
            ),
            Err(error) => {
                eprintln!("atm-wa: dropping WhatsApp message after ATM send retries: {error:#}")
            }
        }
    }
    Ok(())
}

// Runs alongside ingress so an offline or slow WhatsApp send cannot hold up
// text, media or poll processing for mapped senders.
async fn forward_unknown_notices(
    config: &Config,
    client: &Client,
    mut queue: mpsc::UnboundedReceiver<Sender<String>>,
) -> ! {
    match unknown::Notices::open(&config.state_dir) {
        Ok(notices) => {
            let timezone = TimeZone::system();
            while let Some(sender) = queue.recv().await {
                // Like replies, keep the queued item across readiness timeouts.
                // Don't spend its daily reservation before a send can be attempted.
                while client.wait_for_session_ready(READY_TIMEOUT).await.is_err() {}
                if let Err(error) = check_linked_number(client, &config.bot_number) {
                    eprintln!("atm-wa: skipped unknown WhatsApp notice: {error}");
                    continue;
                }
                let today = jiff::Timestamp::now()
                    .to_zoned_datetime(timezone.clone())
                    .date();
                if let Err(error) = notify_unknown(
                    &notices,
                    sender,
                    today,
                    &config.owner,
                    async |to, message| {
                        timeout(UNKNOWN_NOTICE_TIMEOUT, send_whatsapp(client, to, message))
                            .await
                            .context("unknown WhatsApp notice timed out")?
                    },
                )
                .await
                {
                    eprintln!("atm-wa: could not send unknown WhatsApp notice: {error:#}");
                }
            }
        }
        Err(error) => eprintln!("atm-wa: unknown WhatsApp notices disabled: {error:#}"),
    }
    drop(queue);
    std::future::pending().await
}

async fn notify_unknown(
    notices: &unknown::Notices,
    sender: Sender<impl AsRef<str>>,
    today: Date,
    owner: &str,
    send: impl AsyncFnOnce(Jid, Message) -> Result<()>,
) -> Result<()> {
    if let Some(text) = notices.reserve(sender, today)? {
        send(Jid::pn(owner), Message::text(text)).await?;
    }
    Ok(())
}

async fn send_whatsapp(client: &Client, to: Jid, message: Message) -> Result<()> {
    client
        .send_message(to, message)
        .await
        .map_err(|_| anyhow::anyhow!("could not send message to WhatsApp"))?;
    Ok(())
}

async fn send_inbound(
    atm: &Path,
    echo: &EchoBook,
    route: &Route,
    text: &str,
    sent: Timestamp,
    received: Timestamp,
    timezone: &TimeZone,
) -> Result<atm::MessageId> {
    // ATM only accepts unsigned epoch milliseconds. A timestamp before the
    // epoch has no wire representation; keep the legacy body in that case.
    let sent_at = u64::try_from(sent.as_millis()).ok();
    let person = route.guest.then_some(route.address.as_str());
    echo.thread(route)
        .record_send(atm::send(atm, &route.agent, person, text, sent_at, || {
            ingress::mark_late(text, sent, received, timezone)
        }))
        .await
}

async fn send_call_message(
    atm: &Path,
    echo: &EchoBook,
    route: &Route,
    text: &str,
) -> Result<atm::MessageId> {
    let now = whatsapp_rust::time::now_utc();
    send_inbound(atm, echo, route, text, now, now, &TimeZone::UTC).await
}

fn route_snapshot_matches(config: &Config, path: &Path, route: &Route, snapshot: &File) -> bool {
    let Ok(before) = snapshot.metadata() else {
        return false;
    };
    let Ok(now) = fs::metadata(path) else {
        return false;
    };
    before.dev() == now.dev()
        && before.ino() == now.ino()
        && config
            .reload(path)
            .ok()
            .and_then(|current| current.route(&route.number))
            .as_ref()
            == Some(route)
}

async fn forward_outbound(
    live: &Arc<LiveConfig>,
    client: &Arc<Client>,
    call_replies: &Arc<call::Replies>,
    echo: &Arc<EchoBook>,
    polls: &Arc<poll::Book>,
) -> Result<()> {
    supervise_routes(live, |route| {
        let (live, client, replies, echo, polls) = (
            live.clone(),
            client.clone(),
            call_replies.clone(),
            echo.clone(),
            polls.clone(),
        );
        async move { forward_thread(&live, &client, &route, &replies, &echo, &polls).await }
    })
    .await
}

async fn supervise_routes<F>(live: &LiveConfig, worker: impl Fn(Route) -> F) -> Result<()>
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    let mut workers = JoinSet::new();
    let mut running: BTreeMap<Route, AbortHandle> = BTreeMap::new();
    let mut observed: BTreeSet<_> = live.startup().routes().collect();
    let mut poll = interval(Duration::from_secs(1));
    poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = poll.tick() => {
                let current = live.current();
                let desired: BTreeSet<_> = current.routes().collect();
                for route in observed.difference(&desired) {
                    let _routes = state::lock_routes(&current.state_dir)?;
                    if live.route(&route.number).as_ref() != Some(route) {
                        // Manual edits also retire the old thread. Its cursor
                        // is distinct from any CLI-prepared replacement.
                        match fs::remove_file(route.cursor_path(&current.state_dir)) {
                            Ok(()) => File::open(&current.state_dir)?.sync_all()?,
                            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                            Err(error) => return Err(error).context("remove retired WhatsApp reply cursor"),
                        }
                    }
                }
                observed = desired.clone();
                for (route, task) in &running {
                    if !desired.contains(route) {
                        // Keep the handle until it is reaped, so two workers
                        // can never write the same cursor concurrently.
                        task.abort();
                    }
                }
                for route in desired {
                    // Reap a retiring worker before replacing its person or number.
                    if !running.keys().any(|old| old.address == route.address || old.number == route.number) {
                        running.insert(route.clone(), workers.spawn(worker(route)));
                    }
                }
            }
            Some(completed) = workers.join_next_with_id() => {
                let id = match &completed {
                    Ok((id, _)) => *id,
                    Err(error) => error.id(),
                };
                let route = running.iter().find_map(|(route, task)| (task.id() == id).then(|| route.clone()))
                    .context("untracked history follower stopped")?;
                running.remove(&route);
                match completed {
                    Ok((_, Ok(()))) => (), // Mapping no longer matches.
                    Ok((_, Err(error))) if route.guest => {
                        eprintln!("atm-wa: retrying replies for {}: {error:#}", route.address);
                    }
                    Ok((_, Err(error))) => return Err(error),
                    Err(error) if error.is_cancelled() => (),
                    Err(error) => return Err(error).context("ATM reply worker failed"),
                }
            }
        }
    }
}

fn migrate_legacy_cursors(live: &LiveConfig) -> Result<()> {
    let dir = &live.startup().state_dir;
    let _routes = state::lock_routes(dir)?;
    let marker = dir.join("history.scoped");
    if marker.try_exists()? {
        return Ok(());
    }
    let config = live.current();
    for route in config.routes().filter(|route| route.agent == config.agent) {
        let scoped = route.cursor_path(dir);
        if scoped.try_exists()? {
            continue; // A newer command may already have seeded this cursor.
        }
        let legacy = if route.guest {
            dir.join(format!("history.{}.{}.cursor", route.name(), route.number))
        } else {
            dir.join("history.cursor")
        };
        match fs::rename(&legacy, &scoped) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error).with_context(|| format!("move {}", legacy.display())),
        }
    }
    // Also fsyncs the directory after moving cursor files. Never adopt old
    // cursors when an override is removed later, even after restarting.
    state::write_atomic(&marker, b"")
}

async fn open_thread_cursor(live: &LiveConfig, route: &Route) -> Result<Option<atm::ReplyCursor>> {
    let config = live.startup();
    let path = route.cursor_path(&config.state_dir);
    {
        let _routes = state::lock_routes(&config.state_dir)?;
        if live.route(&route.number).as_ref() != Some(route) {
            return Ok(None);
        }
        state::clear_cursors(&config.state_dir, route.name(), Some(&path))?;
        if path
            .try_exists()
            .context("check for WhatsApp reply cursor")?
        {
            return atm::ReplyCursor::open(path).map(Some);
        }
    }

    // Without a CLI-prepared baseline, take one when the mapping is observed.
    let snapshot = File::open(live.path()).context("open config before history snapshot")?;
    if !route_snapshot_matches(config, live.path(), route, &snapshot) {
        return Ok(None);
    }
    let baseline = atm::history_tip(&config.atm, route.conversation()).await?;
    let _routes = state::lock_routes(&config.state_dir)?;
    if !route_snapshot_matches(config, live.path(), route, &snapshot) {
        return Ok(None);
    }
    atm::seed_cursor(&path, baseline)?;
    atm::ReplyCursor::open(path).map(Some)
}

async fn forward_thread(
    live: &LiveConfig,
    client: &Client,
    route: &Route,
    call_replies: &call::Replies,
    echo: &EchoBook,
    polls: &poll::Book,
) -> Result<()> {
    let config = live.startup();
    let destination = Jid::pn(route.number.as_str());
    let thread = route.conversation();
    let Some(mut cursor) = open_thread_cursor(live, route).await? else {
        return Ok(());
    };
    let after = cursor.last();
    let echo = echo.thread(route);
    let polls = polls.thread(route);
    let (tx, mut rx) = mpsc::unbounded_channel();
    // Keep supervising history even while a reply is waiting for WhatsApp.
    tokio::select! {
        () = atm::follow_thread(&config.atm, thread, after, tx) => bail!("ATM history follower stopped"),
        result = async {
            while let Some(reply) = rx.recv().await {
                while client.wait_for_session_ready(READY_TIMEOUT).await.is_err() {}
                // An offline reply may have waited since before a removal or rebind.
                {
                    let _routes = state::lock_routes(&config.state_dir)?;
                    if live.route(&route.number).as_ref() != Some(route) || !cursor.is_current()? {
                        return Ok(());
                    }
                }
                check_linked_number(client, &config.bot_number)?;
                // Don't advance past a failure: restart will replay from the cursor.
                if !cursor.deliver(reply, async |reply| {
                    echo.deliver(call_replies, route, reply, async |reply| {
                        reply.send(
                            &config.atm,
                            &config.state_dir,
                            || async {
                                // Attribution, playback and uploads can all take time.
                                while client.wait_for_session_ready(READY_TIMEOUT).await.is_err() {}
                                if live.route(&route.number).as_ref() != Some(route) {
                                    return Ok(false);
                                }
                                check_linked_number(client, &config.bot_number)?;
                                Ok(true)
                            },
                            |file| file.upload(client),
                            |message| {
                                let to = destination.clone();
                                async move { send_whatsapp(client, to, message).await }
                            },
                            |definition| polls.send(client, &destination, definition),
                        ).await
                    }).await
                }, || state::lock_routes(&config.state_dir)).await? {
                    return Ok(());
                }
            }
            bail!("ATM reply queue closed")
        } => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::DirBuilder,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
    };
    use whatsapp_rust::types::events::ConnectFailureReason;

    use crate::PROCESS_TEST_LOCK;

    async fn no_voice(_: &TranscribeConfig, _: &AudioMessage) -> String {
        panic!("unexpected voice note")
    }

    async fn no_file(_: &dyn Downloadable, _: File) -> Result<()> {
        panic!("unexpected file")
    }

    async fn no_vote(
        _: &poll::StoredPoll,
        _: PollVoteCiphertext<'_>,
        _: &Jid,
    ) -> Result<Vec<Vec<u8>>> {
        panic!("unexpected poll vote")
    }

    #[tokio::test]
    async fn unknown_sender_notices_are_private_and_once_per_local_day_across_restarts() {
        use whatsapp_rust::types::{
            events::{BatchOrigin, InboundMessage},
            message::{MessageInfo, MessageSource},
        };

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        fs::write(
            &file,
            r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "./unused-atm"
"#,
        )
        .unwrap();
        let config = Config::load(&file).unwrap();
        state::create_state_dir(&config.state_dir).unwrap();
        let live = LiveConfig::new(&config, &file);
        let echo = Arc::new(EchoBook::new(config.state_dir.clone()));
        let timestamp = Timestamp::from_secs(10).unwrap();
        let item = |id: &str, source, is_status_stanza| {
            InboundMessage::builder()
                .info(Arc::new(MessageInfo {
                    source,
                    id: id.into(),
                    timestamp,
                    is_status_stanza,
                    ..Default::default()
                }))
                .message(Arc::new(Message::text("private message text")))
                .build()
        };
        let direct = |jid: Jid| MessageSource {
            chat: jid.to_non_ad(),
            sender: jid,
            ..Default::default()
        };
        let pn = Jid::pn("15550123123");
        let mut broadcast = direct(Jid::pn("15550123001"));
        broadcast.broadcast_list_owner = Some(Jid::pn("15550123001"));
        let mut alt = direct(Jid::lid("11123456789123"));
        alt.sender_alt = Some(pn.clone());
        let batch = MessageBatch::builder()
            .origin(BatchOrigin::OfflineDrain)
            .messages(Arc::new([
                item("first", direct(pn.clone()), false),
                item("same-number", direct(pn.with_device(2)), false),
                item("same-number-via-lid", alt, false),
                item(
                    "same-number-bare-lid",
                    direct(Jid::lid("11123456789123")),
                    false,
                ),
                item("same-suffix", direct(Jid::pn("15550124123")), false),
                item("lid-only", direct(Jid::lid("11123456789234")), false),
                item("group", direct(Jid::group("12345")), false),
                item("status", direct(Jid::pn("15550123002")), true),
                item("newsletter", direct(Jid::newsletter("12345")), false),
                item("broadcast-list", broadcast, false),
                item(
                    "broadcast-jid",
                    direct("12345@broadcast".parse().unwrap()),
                    false,
                ),
            ]))
            .build();
        let local = TimeZone::get("Asia/Kathmandu").unwrap();
        let before: jiff::Timestamp = "2026-02-10T18:14:59Z".parse().unwrap();
        let after: jiff::Timestamp = "2026-02-10T18:15:00Z".parse().unwrap();
        let numbered = "A WhatsApp message from an unknown number ending 123 was ignored.";
        let lid_only = "A WhatsApp message from an unknown sender was ignored.";
        for (now, expected) in [
            (before, &[numbered, numbered, lid_only][..]),
            (before, &[][..]), // A restart doesn't forget today's notices.
            (after, &[numbered, numbered, lid_only][..]),
        ] {
            let notices = unknown::Notices::open(&config.state_dir).unwrap();
            let mut inbound = InboundState::load(&config.state_dir, echo.clone()).unwrap();
            let mut pending = Vec::new();
            forward_batch(
                &live,
                &mut inbound,
                &batch,
                timestamp,
                &local,
                InboundMedia {
                    transcribe: None,
                    render_voice: no_voice,
                    download_file: no_file,
                    decrypt_vote: no_vote,
                },
                |sender| pending.push(sender.to_owned()),
            )
            .await
            .unwrap();
            let mut sent = Vec::new();
            for sender in pending {
                notify_unknown(
                    &notices,
                    sender,
                    now.to_zoned_datetime(local.clone()).date(),
                    &config.owner,
                    async |to, message| {
                        assert_eq!(to, Jid::pn("200"));
                        sent.push(message);
                        Ok(())
                    },
                )
                .await
                .unwrap();
            }
            assert_eq!(
                sent,
                expected
                    .iter()
                    .map(|text| Message::text(*text))
                    .collect::<Vec<_>>()
            );
        }
        let records = fs::read_dir(config.state_dir.join("unknown-notices")).unwrap();
        let mut dates = 0;
        for record in records {
            let record = record.unwrap();
            let name = record.file_name().into_string().unwrap();
            if name == "key" {
                continue;
            }
            let contents = fs::read_to_string(record.path()).unwrap();
            if let Some(alias) = name.strip_suffix(".alias") {
                assert_eq!(hex::decode(alias).unwrap().len(), 32);
                assert_eq!(hex::decode(contents).unwrap().len(), 32);
            } else {
                assert_eq!(hex::decode(name).unwrap().len(), 32);
                assert_eq!(contents, "2026-02-11");
                dates += 1;
            }
        }
        assert_eq!(dates, 3);
    }

    #[tokio::test]
    async fn offline_readiness_wait_does_not_spend_the_notice_date() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::parse_at(
            &dir.path().join("config.toml"),
            r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "./unused-atm"
"#,
        )
        .unwrap();
        state::create_state_dir(&config.state_dir).unwrap();
        let bot = open_bot(&config.state_dir.join("session.db"))
            .await
            .unwrap();
        let client = bot.client(); // Never run the driver or connect.
        let sender = Sender::Number {
            number: "15550123123",
            lid: None,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(sender.to_owned()).unwrap();
        tokio::time::pause();
        tokio::select! {
            never = forward_unknown_notices(&config, &client, rx) => match never {},
            () = tokio::time::sleep(READY_TIMEOUT * 2) => (),
        }
        let notices = unknown::Notices::open(&config.state_dir).unwrap();
        let today = jiff::Timestamp::now()
            .to_zoned_datetime(TimeZone::system())
            .date();
        let mut sent = false;
        notify_unknown(&notices, sender, today, &config.owner, async |_, _| {
            sent = true;
            Ok(())
        })
        .await
        .unwrap();
        assert!(sent, "a readiness timeout cannot consume the first send");
    }

    #[tokio::test]
    async fn unknown_notice_is_not_retried_after_an_uncertain_send() {
        let dir = tempfile::tempdir().unwrap();
        let today = Date::new(2026, 2, 10).unwrap();
        let sender = Sender::Number {
            number: "15550123123",
            lid: None,
        };
        let notices = unknown::Notices::open(dir.path()).unwrap();
        let result = notify_unknown(&notices, sender, today, "200", async |_, _| {
            bail!("uncertain send outcome")
        })
        .await;
        assert!(result.is_err());

        let restarted = unknown::Notices::open(dir.path()).unwrap();
        notify_unknown(&restarted, sender, today, "200", async |_, _| {
            panic!("must not retry an uncertain send")
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn voice_and_text_share_order_routing_timestamp_and_dedupe() {
        use whatsapp_rust::{
            types::{
                events::{BatchOrigin, InboundMessage},
                message::{MessageInfo, MessageSource},
                wire_enums::StanzaMessageType,
            },
            waproto::whatsapp::Message,
        };

        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        fs::write(
            &file,
            r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "./fake-atm"
[people]
300 = "friend"
[agents]
friend = "reviewer"
"#,
        )
        .unwrap();
        let config = Config::load(&file).unwrap();
        state::create_state_dir(&config.state_dir).unwrap();
        fs::write(
            &config.atm,
            r#"#!/bin/sh
set -eu
{ printf '%s\n' "$*"; cat; printf '\n'; } >> "${0%/*}/sent"
case "$*" in
    *' --sent-at 10000 -- '*) printf 'm10\n';;
    *' --sent-at 11000 -- '*) printf 'm11\n';;
    *' --sent-at 12000 -- '*) printf 'm12\n';;
    *' --sent-at 13000 -- '*) printf 'm13\n';;
    *) printf 'm99\n';;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&config.atm, fs::Permissions::from_mode(0o700)).unwrap();
        let live = LiveConfig::new(&config, &file);
        let settings_path = dir.path().join("atm-config.toml");
        fs::write(
            &settings_path,
            "[transcribe]\nurl = 'https://whisper.example:8787'",
        )
        .unwrap();
        let transcribe = TranscribeConfig::load(&settings_path).unwrap();
        let at = |secs| Timestamp::from_secs(secs).unwrap();
        let item = |id: &str, number, kind, timestamp, message| {
            InboundMessage::builder()
                .info(Arc::new(MessageInfo {
                    source: MessageSource {
                        sender: Jid::pn(number),
                        chat: Jid::pn(number),
                        ..Default::default()
                    },
                    id: id.into(),
                    r#type: Some(kind),
                    timestamp: at(timestamp),
                    ..Default::default()
                }))
                .message(Arc::new(message))
                .build()
        };
        let ptt = |seconds| {
            let mut audio = AudioMessage::default();
            audio.ptt = Some(true);
            audio.seconds = Some(seconds);
            let mut message = Message::default();
            message.audio_message = audio.into();
            message
        };
        let batch = MessageBatch::builder()
            .origin(BatchOrigin::OfflineDrain)
            .messages(Arc::new([
                item("unknown", "400", StanzaMessageType::Media, 14, ptt(5)),
                item("voice", "300", StanzaMessageType::Media, 10, ptt(67)),
                item(
                    "text",
                    "300",
                    StanzaMessageType::Text,
                    11,
                    Message::default().with_conversation("typed reply"),
                ),
                item("failed-voice", "200", StanzaMessageType::Media, 12, ptt(9)),
                item(
                    "owner-text",
                    "200",
                    StanzaMessageType::Text,
                    13,
                    Message::default().with_conversation("still flowing"),
                ),
            ]))
            .build();
        let downloads = std::cell::Cell::new(0);
        let download = async |audio: &AudioMessage| {
            downloads.set(downloads.get() + 1);
            match audio.seconds {
                Some(67) => {
                    tokio::task::yield_now().await;
                    Ok(b"spoken words".to_vec())
                }
                Some(9) => bail!("fake download failure"),
                _ => panic!("unmapped sender must not be downloaded"),
            }
        };
        let echo = Arc::new(EchoBook::new(config.state_dir.clone()));
        // Leave the notice queue undrained: mapped voice and text still finish.
        let (notices, mut pending) = mpsc::unbounded_channel();
        for _ in 0..2 {
            let mut inbound = InboundState::load(&config.state_dir, echo.clone()).unwrap();
            forward_batch(
                &live,
                &mut inbound,
                &batch,
                at(300),
                &TimeZone::UTC,
                InboundMedia {
                    transcribe: transcribe.as_ref(),
                    render_voice: async |_: &TranscribeConfig, audio: &AudioMessage| {
                        voice::relay(
                            audio.seconds.unwrap_or_default(),
                            tokio::process::Command::new("cat"),
                            download(audio),
                        )
                        .await
                    },
                    download_file: no_file,
                    decrypt_vote: no_vote,
                },
                |sender| notices.send(sender.to_owned()).unwrap(),
            )
            .await
            .unwrap();
            assert!(
                matches!(pending.try_recv().unwrap(), Sender::Number { number, .. } if number == "400")
            );
            assert!(inbound.recent.contains("voice"));
            assert!(inbound.recent.contains("failed-voice"));
            assert!(!inbound.recent.contains("unknown"));
        }
        assert_eq!(downloads.get(), 2, "redelivery should not download again");
        assert_eq!(
            fs::read_to_string(dir.path().join("sent")).unwrap(),
            "\
send --as @friend --sent-at 10000 -- reviewer\n[voice note 1:07] spoken words\n\
send --as @friend --sent-at 11000 -- reviewer\ntyped reply\n\
send --sent-at 12000 -- helper\n[voice note 0:09, could not transcribe]\n\
send --sent-at 13000 -- helper\nstill flowing\n"
        );

        // The same batch still delivers both texts when startup disables voice.
        let without_voice = tempfile::tempdir().unwrap();
        let mut inbound = InboundState::load(without_voice.path(), echo).unwrap();
        fs::remove_file(dir.path().join("sent")).unwrap();
        forward_batch(
            &live,
            &mut inbound,
            &batch,
            at(300),
            &TimeZone::UTC,
            InboundMedia {
                transcribe: None,
                render_voice: no_voice,
                download_file: no_file,
                decrypt_vote: no_vote,
            },
            |_| panic!("disabled voice must not enqueue a notice"),
        )
        .await
        .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("sent")).unwrap(),
            "\
send --as @friend --sent-at 11000 -- reviewer\ntyped reply\n\
send --sent-at 13000 -- helper\nstill flowing\n"
        );
        // Text, voice-note transcript/failure and call transcript all register
        // their ATM send IDs, not the original WhatsApp stanza IDs.
        let owner = live.route("200").unwrap();
        send_call_message(&config.atm, &inbound.echo, &owner, "[call] words")
            .await
            .unwrap();
        let reopened = EchoBook::new(config.state_dir.clone());
        for (route, ids) in [
            (&owner, &["m12", "m13", "m99"][..]),
            (&live.route("300").unwrap(), &["m10", "m11"][..]),
        ] {
            let thread = reopened.thread(route);
            for id in ids {
                assert!(thread.has_sent(atm::MessageId::parse(id).unwrap()));
            }
        }
    }

    #[tokio::test]
    async fn files_use_atm_attachments_and_echo_failure_notices() {
        use whatsapp_rust::{
            types::{
                events::{BatchOrigin, InboundMessage},
                message::{MessageInfo, MessageSource},
                wire_enums::StanzaMessageType,
            },
            waproto::whatsapp::{
                Message,
                message::{DocumentMessage, FutureProofMessage, ImageMessage},
            },
        };

        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let config_file = dir.path().join("config.toml");
        fs::write(
            &config_file,
            r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state-link"
atm = "./fake-atm"
[people]
300 = "friend"
[agents]
friend = "reviewer"
"#,
        )
        .unwrap();
        let config = Config::load(&config_file).unwrap();
        // ATM rejects symlink components in attachment paths, even though
        // the bridge's configured state directory can be reached via a link.
        let real_state = dir.path().join("state");
        state::create_state_dir(&real_state).unwrap();
        std::os::unix::fs::symlink(&real_state, &config.state_dir).unwrap();
        fs::write(
            &config.atm,
            r#"#!/bin/sh
set -eu
base=$(cd "${0%/*}" && pwd -P)
[ "$1" = send ]
shift
who=owner
if [ "$1" = --as ]; then
    [ "$2" = @friend ]
    who=friend
    shift 2
fi
[ "$1" = --sent-at ]
stamp=$2
shift 2
name=none
flag=none
if [ "$1" = --attach ] || [ "$1" = --attach-file ]; then
    flag=$1
    file=$2
    name=${file##*/}
    case "$file" in
        "$base"/state/transfer-*/"$name") ;;
        *) exit 7 ;;
    esac
    [ "$(stat -c %a "${file%/*}")" = 700 ]
    [ "$(stat -c %a "$file")" = 600 ]
    size=$(stat -c %s "$file")
    if [ "$size" -gt 10485760 ]; then
        printf '%s: %s bytes\n' "$name" "$size" >> "${0%/*}/files"
    else
        printf '%s: %s\n' "$name" "$(cat "$file")" >> "${0%/*}/files"
    fi
    shift 2
fi
[ "$#" = 2 ]
[ "$1" = -- ]
case "$who:$stamp:$flag:$name:$2" in
    'friend:86401000:--attach-file:Report_01.pdf:reviewer') id=m101 ;;
    'friend:86402000:--attach:wa-image.jpg:reviewer') id=m102 ;;
    'friend:86403000:none:none:reviewer') id=m103 ;;
    'owner:86404000:--attach-file:without-caption.pdf:helper') id=m104 ;;
    'friend:86405000:--attach:wa-oversized-photo.jpg:reviewer')
        [ "$size" -gt 10485760 ]
        printf '%s\n' 'atm: Image #1 is 12 MB; the limit is 10 MB' 'internal detail' >&2
        exit 1 ;;
    'friend:86405000:none:none:reviewer') id=m105 ;;
    'friend:86406000:--attach-file:original.jpg:reviewer') id=m106 ;;
    'friend:86408000:none:none:reviewer') id=m108 ;;
    *) exit 7 ;;
esac
{ printf '%s\n' "$id"; cat; printf '\n'; } >> "${0%/*}/sent"
printf '%s sent\n' "$id"
"#,
        )
        .unwrap();
        fs::set_permissions(&config.atm, fs::Permissions::from_mode(0o700)).unwrap();
        let live = LiveConfig::new(&config, &config_file);
        let item = |id: &str, number, kind, sec: i64, message| {
            InboundMessage::builder()
                .info(Arc::new(MessageInfo {
                    source: MessageSource {
                        sender: Jid::pn(number),
                        chat: Jid::pn(number),
                        ..Default::default()
                    },
                    id: id.into(),
                    r#type: Some(kind),
                    timestamp: Timestamp::from_secs(86400 + sec).unwrap(),
                    ..Default::default()
                }))
                .message(Arc::new(message))
                .build()
        };
        let doc = |length, mime, name, caption| {
            let mut message = Message::default();
            message.document_message = DocumentMessage::default()
                .with_mimetype(mime)
                .with_file_length(length)
                .with_file_name(name)
                .with_caption(caption)
                .into();
            message
        };
        let mut wrapper = FutureProofMessage::default();
        wrapper.message = doc(
            1000,
            "application/pdf",
            "../Report 01.pdf",
            "document caption",
        )
        .into();
        let mut document = Message::default();
        document.document_with_caption_message = wrapper.into();
        let photo = |length, caption| {
            let mut image = Message::default();
            image.image_message = ImageMessage::default()
                .with_mimetype("image/jpeg")
                .with_file_length(length)
                .with_caption(caption)
                .into();
            image
        };
        const TOO_LARGE_FOR_ATM_IMAGE: u64 = 12 * 1024 * 1024;
        let batch = MessageBatch::builder()
            .origin(BatchOrigin::OfflineDrain)
            .messages(Arc::new([
                item("document", "300", StanzaMessageType::Media, 1, document),
                item(
                    "image",
                    "300",
                    StanzaMessageType::Media,
                    2,
                    photo(2000, "image caption"),
                ),
                item(
                    "partial",
                    "300",
                    StanzaMessageType::Media,
                    3,
                    doc(
                        3000,
                        "application/pdf",
                        "failed.pdf",
                        "still tell the agent",
                    ),
                ),
                item(
                    "no-caption",
                    "200",
                    StanzaMessageType::Media,
                    4,
                    doc(4000, "application/pdf", "without-caption.pdf", ""),
                ),
                item(
                    "oversized-photo",
                    "300",
                    StanzaMessageType::Media,
                    5,
                    photo(TOO_LARGE_FOR_ATM_IMAGE, "photo caption"),
                ),
                item(
                    "large-document",
                    "300",
                    StanzaMessageType::Media,
                    6,
                    // A JPEG sent as a document must bypass ATM's picture limit.
                    doc(
                        TOO_LARGE_FOR_ATM_IMAGE,
                        "image/jpeg",
                        "original.jpg",
                        "document JPEG caption",
                    ),
                ),
                item(
                    "unknown",
                    "400",
                    StanzaMessageType::Media,
                    7,
                    doc(6000, "application/pdf", "discarded.pdf", ""),
                ),
                item(
                    "text",
                    "300",
                    StanzaMessageType::Text,
                    8,
                    Message::default().with_conversation("still flowing"),
                ),
            ]))
            .build();
        let downloads = std::cell::Cell::new(0);
        for _ in 0..2 {
            let mut inbound = InboundState::load(
                &config.state_dir,
                Arc::new(EchoBook::new(config.state_dir.clone())),
            )
            .unwrap();
            forward_batch(
                &live,
                &mut inbound,
                &batch,
                Timestamp::from_secs(86400 * 3).unwrap(),
                &TimeZone::UTC,
                InboundMedia {
                    transcribe: None,
                    render_voice: no_voice,
                    download_file: async |media: &dyn Downloadable, mut file: File| {
                        downloads.set(downloads.get() + 1);
                        match media.file_length() {
                            Some(1000) => file.write_all(b"PDF")?,
                            Some(2000) => file.write_all(b"JPEG")?,
                            Some(3000) => {
                                file.write_all(b"partial")?;
                                bail!("private SDK diagnostic");
                            }
                            Some(4000) => file.write_all(b"no caption")?,
                            Some(TOO_LARGE_FOR_ATM_IMAGE) => {
                                file.write_all(b"\xff\xd8\xff")?;
                                file.set_len(TOO_LARGE_FOR_ATM_IMAGE)?;
                            }
                            _ => panic!("unmapped sender must not download"),
                        }
                        Ok(())
                    },
                    decrypt_vote: no_vote,
                },
                |_| {},
            )
            .await
            .unwrap();
            for id in [
                "document",
                "image",
                "partial",
                "no-caption",
                "oversized-photo",
                "large-document",
                "text",
            ] {
                assert!(inbound.recent.contains(id));
            }
            assert!(!inbound.recent.contains("unknown"));
        }
        assert_eq!(downloads.get(), 6);
        assert!(fs::read_dir(&config.state_dir).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("transfer-")
        }));
        assert_eq!(
            fs::read_to_string(dir.path().join("files")).unwrap(),
            "Report_01.pdf: PDF\nwa-image.jpg: JPEG\nwithout-caption.pdf: no caption\nwa-oversized-photo.jpg: 12582912 bytes\noriginal.jpg: 12582912 bytes\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("sent")).unwrap(),
            "\
m101\ndocument caption\n\
m102\nimage caption\n\
m103\n[file] failed.pdf could not be saved: WhatsApp download failed\nstill tell the agent\n\
m104\n\n\
m105\n[file] wa-oversized-photo.jpg could not be saved: ATM attachment send failed: Image #1 is 12 MB; the limit is 10 MB\nphoto caption\n\
m106\ndocument JPEG caption\n\
m108\nstill flowing\n"
        );

        let echo = EchoBook::new(config.state_dir.clone());
        for (number, ids) in [
            ("300", &["m101", "m102", "m103", "m105", "m106"][..]),
            ("200", &["m104"][..]),
        ] {
            let route = live.route(number).unwrap();
            let thread = echo.thread(&route);
            for id in ids {
                let parent = atm::MessageId::parse(id).unwrap();
                assert!(thread.has_sent(parent));
                let mut echoed = false;
                thread
                    .deliver(
                        &call::Replies::default(),
                        &route,
                        atm::Reply::new(
                            atm::MessageId::parse("m108").unwrap(),
                            Some(parent),
                            "reply to file",
                        ),
                        async |reply| {
                            echoed = true;
                            assert_eq!(reply.text, "reply to file");
                            assert!(reply.items.is_empty());
                            Ok(())
                        },
                    )
                    .await
                    .unwrap();
                assert!(echoed);
            }
        }
    }

    #[tokio::test]
    async fn poll_votes_use_persisted_route_and_normal_dedupe_timestamp_and_echo() {
        use whatsapp_rust::{
            types::{
                events::{BatchOrigin, InboundMessage},
                message::{MessageInfo, MessageSource},
                wire_enums::StanzaMessageType,
            },
            waproto::whatsapp::{Message, message::PollUpdateMessage},
        };

        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let config_file = dir.path().join("config.toml");
        fs::write(
            &config_file,
            r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "./fake-atm"
[people]
300 = "friend"
[agents]
friend = "reviewer"
"#,
        )
        .unwrap();
        let config = Config::load(&config_file).unwrap();
        state::create_state_dir(&config.state_dir).unwrap();
        fs::write(
            &config.atm,
            r#"#!/bin/sh
set -eu
case "$*" in
    'send --sent-at 11000 -- helper') id=m11 ;;
    'send --sent-at 19000 -- helper') id=m19 ;;
    'send --sent-at 20000 -- helper') id=m20 ;;
    'send --as @friend --sent-at 21000 -- reviewer') id=m21 ;;
    *) exit 7 ;;
esac
{ printf '%s\n' "$id"; cat; printf '\n'; } >> "${0%/*}/sent"
printf '%s sent\n' "$id"
"#,
        )
        .unwrap();
        fs::set_permissions(&config.atm, fs::Permissions::from_mode(0o700)).unwrap();
        let live = LiveConfig::new(&config, &config_file);
        let owner_route = live.route("200").unwrap();
        let guest_route = live.route("300").unwrap();
        let creator = Jid::pn("100");
        let owner = Jid::pn("200");
        let guest = Jid::pn("300");
        let owner_lid = Jid::lid("999");
        let secret = [1; 32];
        {
            let book = poll::Book::new(&config.state_dir);
            book.thread(&owner_route)
                .record_test("owner-poll", &creator, secret)
                .await
                .unwrap();
            book.thread(&guest_route)
                .record_test("guest-poll", &creator, secret)
                .await
                .unwrap();
        }
        let item = |id: &str, sender: &Jid, sender_alt, is_group, sec, vote: PollUpdateMessage| {
            let mut message = Message::default();
            message.poll_update_message = vote.into();
            InboundMessage::builder()
                .info(Arc::new(MessageInfo {
                    source: MessageSource {
                        sender: sender.clone(),
                        chat: sender.to_non_ad(),
                        sender_alt,
                        is_group,
                        ..Default::default()
                    },
                    id: id.into(),
                    r#type: Some(StanzaMessageType::Poll),
                    timestamp: Timestamp::from_secs(sec).unwrap(),
                    ..Default::default()
                }))
                .message(Arc::new(message))
                .build()
        };
        let owner_vote =
            |voter, options| poll::test_vote("owner-poll", &creator, voter, &secret, options);
        let batch = MessageBatch::builder()
            .origin(BatchOrigin::OfflineDrain)
            .messages(Arc::new([
                item(
                    "first",
                    &owner,
                    None,
                    false,
                    11,
                    owner_vote(&owner, &["Yes"]),
                ),
                item(
                    "first",
                    &owner,
                    None,
                    false,
                    11,
                    owner_vote(&owner, &["Yes"]),
                ),
                item(
                    "wrong-route",
                    &guest,
                    None,
                    false,
                    12,
                    owner_vote(&guest, &["Yes"]),
                ),
                item(
                    "unknown-sender",
                    &Jid::pn("400"),
                    None,
                    false,
                    13,
                    owner_vote(&Jid::pn("400"), &["Yes"]),
                ),
                item(
                    "group",
                    &owner,
                    None,
                    true,
                    14,
                    owner_vote(&owner, &["Yes"]),
                ),
                item(
                    "unknown-poll",
                    &owner,
                    None,
                    false,
                    15,
                    poll::test_vote("missing", &creator, &owner, &secret, &["Yes"]),
                ),
                item(
                    "bad-secret",
                    &owner,
                    None,
                    false,
                    16,
                    poll::test_vote("owner-poll", &creator, &owner, &[2; 32], &["Yes"]),
                ),
                item(
                    "too-many",
                    &owner,
                    None,
                    false,
                    17,
                    owner_vote(&owner, &["Yes", "No"]),
                ),
                item(
                    "unknown-option",
                    &owner,
                    None,
                    false,
                    18,
                    owner_vote(&owner, &["Maybe"]),
                ),
                item(
                    "changed",
                    &owner_lid,
                    Some(owner.clone()),
                    false,
                    19,
                    owner_vote(&owner_lid, &["No"]),
                ),
                item("removed", &owner, None, false, 20, owner_vote(&owner, &[])),
                item(
                    "guest",
                    &guest,
                    None,
                    false,
                    21,
                    poll::test_vote("guest-poll", &creator, &guest, &secret, &["Yes"]),
                ),
            ]))
            .build();
        let decrypted = std::cell::Cell::new(0);
        for _ in 0..2 {
            let mut inbound = InboundState::load(
                &config.state_dir,
                Arc::new(EchoBook::new(config.state_dir.clone())),
            )
            .unwrap();
            forward_batch(
                &live,
                &mut inbound,
                &batch,
                Timestamp::from_secs(30).unwrap(),
                &TimeZone::UTC,
                InboundMedia {
                    transcribe: None,
                    render_voice: no_voice,
                    download_file: no_file,
                    decrypt_vote: async |poll: &poll::StoredPoll,
                                         ciphertext: PollVoteCiphertext<'_>,
                                         voter: &Jid| {
                        decrypted.set(decrypted.get() + 1);
                        poll.decrypt_test(ciphertext, voter)
                    },
                },
                |_| panic!("an unmapped poll vote must not enqueue a notice"),
            )
            .await
            .unwrap();
            for id in ["first", "changed", "removed", "guest"] {
                assert!(inbound.recent.contains(id));
            }
            for id in [
                "wrong-route",
                "unknown-sender",
                "group",
                "unknown-poll",
                "bad-secret",
                "too-many",
                "unknown-option",
            ] {
                assert!(!inbound.recent.contains(id));
            }
        }
        assert_eq!(
            decrypted.get(),
            10,
            "only matching polls and new vote IDs are decrypted"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("sent")).unwrap(),
            "\
m11\n[poll vote] Question?: Yes\n\
m19\n[poll vote] Question?: No\n\
m20\n[poll vote] Question?: (vote removed)\n\
m21\n[poll vote] Question?: Yes\n"
        );
        let echo = EchoBook::new(config.state_dir.clone());
        let msg = |id| atm::MessageId::parse(id).unwrap();
        assert!(echo.thread(&owner_route).has_sent(msg("m11")));
        assert!(echo.thread(&owner_route).has_sent(msg("m19")));
        assert!(echo.thread(&owner_route).has_sent(msg("m20")));
        assert!(!echo.thread(&owner_route).has_sent(msg("m21")));
        assert!(echo.thread(&guest_route).has_sent(msg("m21")));
    }

    #[tokio::test]
    async fn stalled_and_panicking_call_does_not_hold_up_text() {
        use tokio::sync::Notify;
        use whatsapp_rust::{
            types::{
                call::{CallAction, IncomingCall},
                events::{BatchOrigin, InboundMessage},
                message::{MessageInfo, MessageSource},
            },
            waproto::whatsapp::Message,
        };

        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        fs::write(
            &file,
            r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "./fake-atm"
calls = true
"#,
        )
        .unwrap();
        let config = Config::load(&file).unwrap();
        state::create_state_dir(&config.state_dir).unwrap();
        fs::write(
            &config.atm,
            "#!/bin/sh\ncat >> \"${0%/*}/sent\"\nprintf 'm1\\n'\n",
        )
        .unwrap();
        fs::set_permissions(&config.atm, fs::Permissions::from_mode(0o700)).unwrap();
        let live = LiveConfig::new(&config, &file);
        let echo = Arc::new(EchoBook::new(config.state_dir.clone()));
        let mut inbound = InboundState::load(&config.state_dir, echo).unwrap();

        let (tx, rx) = mpsc::channel(1);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let faulting = Arc::new(Notify::new());
        let listener = tokio::spawn(call::run_jobs(rx, {
            let (started, release, faulting) = (started.clone(), release.clone(), faulting.clone());
            move |_| {
                let (started, release, faulting) =
                    (started.clone(), release.clone(), faulting.clone());
                async move {
                    started.notify_one();
                    release.notified().await;
                    faulting.notify_one();
                    panic!("injected call worker fault");
                }
            }
        }));
        let owner = Jid::pn("200");
        let fake = IncomingCall::builder()
            .from(owner.clone())
            .stanza_id("stanza".into())
            .offline(false)
            .action(CallAction::OfferNotice {
                call_id: "call".into(),
                call_creator: owner.clone(),
                is_video: false,
                is_group: false,
            })
            .build();
        tx.send(Arc::new(Event::IncomingCall(Box::new(fake))))
            .await
            .unwrap();
        let wall = Duration::from_secs(3);
        tokio::time::timeout(wall, started.notified())
            .await
            .unwrap();
        let now = Timestamp::from_secs(1).unwrap();
        for body in ["before the fault", "after the fault"] {
            let item = InboundMessage::builder()
                .info(Arc::new(MessageInfo {
                    source: MessageSource {
                        sender: owner.clone(),
                        chat: owner.clone(),
                        ..Default::default()
                    },
                    id: body.into(),
                    timestamp: now,
                    ..Default::default()
                }))
                .message(Arc::new(Message::default().with_conversation(body)))
                .build();
            let batch = MessageBatch::builder()
                .origin(BatchOrigin::OfflineDrain)
                .messages(Arc::new([item]))
                .build();
            tokio::time::timeout(
                wall,
                forward_batch(
                    &live,
                    &mut inbound,
                    &batch,
                    now,
                    &TimeZone::UTC,
                    InboundMedia {
                        transcribe: None,
                        render_voice: no_voice,
                        download_file: no_file,
                        decrypt_vote: no_vote,
                    },
                    |_| panic!("unexpected unmapped sender"),
                ),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(inbound.recent.contains(body));
            if body == "before the fault" {
                release.notify_one();
                tokio::time::timeout(wall, faulting.notified())
                    .await
                    .unwrap();
            }
        }
        assert_eq!(
            fs::read_to_string(dir.path().join("sent")).unwrap(),
            "before the faultafter the fault"
        );
        assert!(!listener.is_finished());
        listener.abort();
        assert!(listener.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn in_flight_history_snapshot_does_not_seed_after_rebind_and_return() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        let original = r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "atm"
[people]
300 = "friend"
"#;
        fs::write(&file, original).unwrap();
        let config = Config::load(&file).unwrap();
        let route = config.route("300").unwrap();
        let in_flight = File::open(&file).unwrap();
        assert!(route_snapshot_matches(&config, &file, &route, &in_flight));
        crate::state::write_atomic(&file, original.replace("300 =", "400 =").as_bytes()).unwrap();
        assert!(!route_snapshot_matches(&config, &file, &route, &in_flight));
        crate::state::write_atomic(&file, original.as_bytes()).unwrap();
        assert!(!route_snapshot_matches(&config, &file, &route, &in_flight));
        let next_snapshot = File::open(&file).unwrap();
        assert!(route_snapshot_matches(
            &config,
            &file,
            &route,
            &next_snapshot
        ));
    }

    #[test]
    fn first_run_moves_default_cursors_without_overwriting_newer_cursors() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        let settings = r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "atm"
[people]
300 = "friend"
400 = "other"
500 = "ready"
"#;
        fs::write(
            &file,
            format!("{settings}\n[agents]\nother = 'specialist'\n"),
        )
        .unwrap();
        let config = Config::load(&file).unwrap();
        let state = &config.state_dir;
        state::create_state_dir(state).unwrap();
        let old_owner = state.join("history.cursor");
        let old_friend = state.join("history.friend.300.cursor");
        let old_other = state.join("history.other.400.cursor");
        let old_ready = state.join("history.ready.500.cursor");
        for (path, cursor) in [
            (&old_owner, "m80\n"),
            (&old_friend, "m81\n"),
            (&old_other, "m82\n"),
            (&old_ready, "m83\n"),
        ] {
            fs::write(path, cursor).unwrap();
        }
        let scoped = |number| config.route(number).unwrap().cursor_path(state);
        fs::write(scoped("500"), "m95\n").unwrap();

        migrate_legacy_cursors(&LiveConfig::new(&config, &file)).unwrap();
        assert_eq!(fs::read_to_string(scoped("200")).unwrap(), "m80\n");
        assert_eq!(fs::read_to_string(scoped("300")).unwrap(), "m81\n");
        assert_eq!(fs::read_to_string(scoped("500")).unwrap(), "m95\n");
        assert!(!old_owner.exists());
        assert!(!old_friend.exists());
        assert!(!scoped("400").exists());
        assert!(old_other.exists());

        fs::write(&file, settings).unwrap();
        let after = Config::load(&file).unwrap();
        migrate_legacy_cursors(&LiveConfig::new(&after, &file)).unwrap();
        assert!(!after.route("400").unwrap().cursor_path(state).exists());
    }

    #[tokio::test]
    async fn a_new_config_mapping_takes_a_history_tip_without_an_inbound_text() {
        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        let text = r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "./fake-atm"
"#;
        fs::write(&file, text).unwrap();
        let config = Config::load(&file).unwrap();
        state::create_state_dir(&config.state_dir).unwrap();
        fs::write(
            &config.atm,
            r#"#!/bin/sh
set -eu
[ "$*" = 'history --json --last 1 -- @friend helper' ]
printf '%s\n' '{"id":"m57","from":"helper","to":"@friend","body":"before mapping"}'
"#,
        )
        .unwrap();
        fs::set_permissions(&config.atm, fs::Permissions::from_mode(0o700)).unwrap();
        let live = LiveConfig::new(&config, &file);
        fs::write(&file, format!("{text}\n[people]\n300 = \"friend\"\n")).unwrap();
        let route = live.route("300").unwrap();
        let path = route.cursor_path(&config.state_dir);
        assert!(!path.exists());
        assert!(open_thread_cursor(&live, &route).await.unwrap().is_some());
        assert_eq!(fs::read_to_string(&path).unwrap(), "m57\n");
        fs::remove_file(&config.atm).unwrap();
        assert!(open_thread_cursor(&live, &route).await.unwrap().is_some());
        assert_eq!(fs::read_to_string(&path).unwrap(), "m57\n");
    }

    #[tokio::test]
    async fn selected_assistants_receive_inbound_texts_and_supply_the_history_tip() {
        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        let text = r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "./fake-atm"
[people]
300 = "friend"
400 = "other"
[agents]
friend = "specialist"
owner = "reviewer"
"#;
        fs::write(&file, text).unwrap();
        let config = Config::load(&file).unwrap();
        state::create_state_dir(&config.state_dir).unwrap();
        fs::write(
            &config.atm,
            r#"#!/bin/sh
set -eu
case "$*" in
    'send --sent-at 14400123 -- reviewer'|'send --as @friend --sent-at 14400123 -- specialist'|'send --as @other --sent-at 14400123 -- helper')
        [ "$(/bin/cat)" = hello ]; printf '%s\n' 'm12 sent';;
    'history --json --last 1 -- @friend specialist')
        printf '%s\n' '{"id":"m21","from":"specialist","to":"@friend","body":"old"}';;
    'history --json --last 1 -- reviewer')
        printf '%s\n' '{"id":"m24","from":"reviewer","to":"@owner","body":"old owner"}';;
    *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&config.atm, fs::Permissions::from_mode(0o700)).unwrap();
        let stale = config.state_dir.join("history.friend.300@helper.cursor");
        fs::write(&stale, "m2\n").unwrap();
        let live = LiveConfig::new(&config, &file);
        let echo = EchoBook::new(config.state_dir.clone());
        let sent = Timestamp::from_millis(14_400_123).unwrap();
        let received = Timestamp::from_millis(14_700_000).unwrap();
        let zone = TimeZone::fixed(jiff::tz::offset(2));
        for (number, tip) in [
            ("200", Some("m24\n")),
            ("300", Some("m21\n")),
            ("400", None),
        ] {
            let route = live.route(number).unwrap();
            send_inbound(&config.atm, &echo, &route, "hello", sent, received, &zone)
                .await
                .unwrap();
            if let Some(tip) = tip {
                assert!(open_thread_cursor(&live, &route).await.unwrap().is_some());
                let path = route.cursor_path(&config.state_dir);
                assert_eq!(fs::read_to_string(path).unwrap(), tip);
            }
        }
        assert!(!stale.exists());
    }

    #[tokio::test]
    async fn old_atm_retries_owner_and_guest_once_with_the_legacy_late_prefix() {
        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let atm = dir.path().join("old-atm");
        fs::write(
            &atm,
            r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "${0%/*}/calls"
case "$*" in
    'send --sent-at 14400123 -- reviewer'|'send --as @friend --sent-at 14400123 -- specialist')
        printf '%s\n' "error: unexpected argument '--sent-at' found" >&2; exit 2;;
    'send -- reviewer'|'send --as @friend -- specialist')
        /bin/cat >> "${0%/*}/delivered"
        printf '\n' >> "${0%/*}/delivered"
        printf '%s\n' 'm12 sent';;
    *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&atm, fs::Permissions::from_mode(0o700)).unwrap();
        let sent = Timestamp::from_millis(14_400_123).unwrap();
        let received = Timestamp::from_millis(14_700_000).unwrap();
        let zone = TimeZone::fixed(jiff::tz::offset(2));
        let echo = EchoBook::new(dir.path().to_path_buf());
        for (number, address, agent, guest) in [
            ("200", "@owner", "reviewer", false),
            ("300", "@friend", "specialist", true),
        ] {
            let route = Route {
                number: number.into(),
                address: address.into(),
                agent: agent.into(),
                guest,
            };
            send_inbound(&atm, &echo, &route, "hello", sent, received, &zone)
                .await
                .unwrap();
        }
        assert_eq!(
            fs::read_to_string(dir.path().join("calls")).unwrap(),
            concat!(
                "send --sent-at 14400123 -- reviewer\n",
                "send -- reviewer\n",
                "send --as @friend --sent-at 14400123 -- specialist\n",
                "send --as @friend -- specialist\n",
            )
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("delivered")).unwrap(),
            "[sent 06:00, delivered late] hello\n".repeat(2)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn followers_start_on_mapping_and_track_live_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        let settings = r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "atm"
"#;
        let map = |number| {
            fs::write(
                &file,
                format!("{settings}\n[people]\n{number} = \"friend\"\n"),
            )
            .unwrap()
        };
        map("300");
        let config = Config::load(&file).unwrap();
        fs::create_dir(&config.state_dir).unwrap();
        let old = config.route("300").unwrap();
        let (tx, mut changes) = mpsc::unbounded_channel();
        struct NotifyStop(mpsc::UnboundedSender<(bool, Route)>, Route);
        impl Drop for NotifyStop {
            fn drop(&mut self) {
                let _ = self.0.send((false, self.1.clone()));
            }
        }
        let live = LiveConfig::new(&config, &file);
        let supervise = supervise_routes(&live, |route| {
            let tx = tx.clone();
            async move {
                tx.send((true, route.clone())).unwrap();
                let _stop = NotifyStop(tx, route);
                std::future::pending().await
            }
        });
        tokio::select! {
            result = supervise => panic!("unexpected supervisor exit: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(10), async {
                assert_eq!(changes.recv().await.unwrap(), (true, config.route("200").unwrap()));
                assert_eq!(changes.recv().await.unwrap(), (true, old.clone()));
                fs::write(old.cursor_path(&config.state_dir), "m5\n").unwrap();

                fs::write(&file, format!("{settings}\n[people]\ninvalid = [")).unwrap();
                tokio::time::sleep(Duration::from_secs(2)).await;
                assert!(changes.try_recv().is_err()); // keep both workers on failed reload

                map("400");
                assert_eq!(changes.recv().await.unwrap(), (false, old.clone()));
                assert!(!old.cursor_path(&config.state_dir).exists());
                let new = config.reload(&file).unwrap().route("400").unwrap();
                assert_eq!(changes.recv().await.unwrap(), (true, new.clone()));
                fs::write(new.cursor_path(&config.state_dir), "m7\n").unwrap();

                fs::write(&file, format!("{settings}\n[people]\n400 = 'friend'\n[agents]\nfriend = 'specialist'\n")).unwrap();
                let switched = live.route("400").unwrap();
                assert_ne!(switched.cursor_path(&config.state_dir), new.cursor_path(&config.state_dir));
                assert_eq!(changes.recv().await.unwrap(), (false, new.clone()));
                assert_eq!(changes.recv().await.unwrap(), (true, switched.clone()));
                assert!(!new.cursor_path(&config.state_dir).exists());
                assert!(changes.try_recv().is_err()); // owner follower was not restarted

                fs::write(&file, settings).unwrap();
                assert_eq!(changes.recv().await.unwrap(), (false, switched));
            }) => result.unwrap(),
        }
    }

    #[tokio::test]
    async fn switching_assistants_replaces_an_idle_follower_and_delivers_the_new_reply() {
        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        let settings = r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "./fake-atm"
[people]
300 = "friend"
"#;
        fs::write(&file, settings).unwrap();
        let config = Config::load(&file).unwrap();
        state::create_state_dir(&config.state_dir).unwrap();
        fs::write(
            &config.atm,
            r#"#!/bin/sh
set -eu
case "$*" in
    'history --json --last 1 -- @friend helper') exit 0;;
    'history --follow --json --last 50 -- @friend helper')
        : > "${0%/*}/old-follow-started"; exec /bin/sleep 120;;
    'history --json --last 1 -- @friend specialist')
        printf '%s\n' '{"id":"m61","from":"specialist","to":"@friend","body":"old reply"}';;
    'history --follow --json --last 50 -- @friend specialist')
        printf '%s\n' '{"id":"m61","from":"specialist","to":"@friend","body":"old reply"}' \
            '{"id":"m62","from":"specialist","to":"@friend","body":"new reply"}'
        exec /bin/sleep 120;;
    *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&config.atm, fs::Permissions::from_mode(0o700)).unwrap();
        let live = Arc::new(LiveConfig::new(&config, &file));
        let (sent, mut deliveries) = mpsc::unbounded_channel();
        let supervise = supervise_routes(&live, |route| {
            let (live, sent) = (live.clone(), sent.clone());
            async move {
                if !route.guest {
                    return std::future::pending().await;
                }
                let Some(mut cursor) = open_thread_cursor(&live, &route).await? else {
                    return Ok(());
                };
                let (tx, mut rx) = mpsc::unbounded_channel();
                let config = live.startup();
                tokio::select! {
                    () = atm::follow_thread(&config.atm, route.conversation(), cursor.last(), tx) => {
                        bail!("history follower ended unexpectedly")
                    }
                    result = async {
                        while let Some(reply) = rx.recv().await {
                            let mut delivered = String::new();
                            if !cursor.deliver(reply, async |reply| {
                                delivered = reply.text;
                                Ok(())
                            }, || state::lock_routes(&config.state_dir)).await? {
                                return Ok(());
                            }
                            sent.send(delivered)?;
                        }
                        Ok(())
                    } => result,
                }
            }
        });
        tokio::select! {
            result = supervise => panic!("unexpected supervisor exit: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(8), async {
                while !dir.path().join("old-follow-started").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert!(deliveries.try_recv().is_err());
                state::write_atomic(&file, format!("{settings}\n[agents]\nfriend = 'specialist'\n").as_bytes()).unwrap();
                assert_eq!(deliveries.recv().await.as_deref(), Some("new reply"));
                assert!(!config.route("300").unwrap().cursor_path(&config.state_dir).exists());
                let switched = live.route("300").unwrap();
                assert_eq!(fs::read_to_string(switched.cursor_path(&config.state_dir)).unwrap(), "m62\n");
            }) => result.expect("the idle follower should not block the replacement"),
        }
    }

    #[test]
    fn terminal_logout_needs_pairing_but_a_replaced_stream_does_not() {
        for (reason, needs_pairing) in [
            (ProtocolTerminalReason::StreamErrorCode(401), true),
            (ProtocolTerminalReason::StreamErrorCode(516), true),
            (
                ProtocolTerminalReason::Conflict(ConflictKind::DeviceRemoved),
                true,
            ),
            (
                ProtocolTerminalReason::Conflict(ConflictKind::Replaced),
                false,
            ),
            (
                ProtocolTerminalReason::ConnectFailure(ConnectFailureReason::LoggedOut),
                true,
            ),
            (
                ProtocolTerminalReason::ConnectFailure(ConnectFailureReason::ServiceUnavailable),
                false,
            ),
        ] {
            let error = driver_ended(Ok(RunCompletionReason::AutoReconnectDisabled {
                connection: None,
                connect_error: None,
                protocol_error: Some(reason),
            }))
            .unwrap_err();
            assert_eq!(error.is::<NeedsPairing>(), needs_pairing, "{reason:?}");
        }
    }

    #[tokio::test]
    async fn can_open_a_fresh_session_db_without_connecting() {
        let parent = tempfile::tempdir().unwrap();
        let (_lock, db) = prepare_pair_db(&parent.path().join("state")).unwrap();
        let bot = open_bot(&db).await.unwrap();
        assert!(check_linked_number(&bot.client(), "100").is_err());
    }

    #[tokio::test]
    async fn linked_number_errors_distinguish_the_failed_check() {
        let parent = tempfile::tempdir().unwrap();
        let (_lock, db) = prepare_pair_db(&parent.path().join("state")).unwrap();
        let client = open_bot(&db).await.unwrap().client();
        client
            .persistence_manager()
            .modify_device(|device| {
                device.pn = Some(Jid::pn("447700900456").with_device(1));
            })
            .await;
        assert!(check_linked_number(&client, "447700900456").is_ok());
        let mismatch = check_linked_number(&client, "447700900123").unwrap_err();
        assert_eq!(
            mismatch.to_string(),
            "linked WhatsApp number does not match bot_number (expected 44xxxxxxx123, linked 44xxxxxxx456)"
        );
        client
            .persistence_manager()
            .modify_device(|device| {
                device.pn = Some(Jid::lid("447700900123"));
            })
            .await;
        let wrong_server = check_linked_number(&client, "447700900123").unwrap_err();
        assert_eq!(
            wrong_server.to_string(),
            "linked WhatsApp JID has server lid, expected s.whatsapp.net (masked user 44xxxxxxx123, expected bot_number 44xxxxxxx123)"
        );
    }

    #[test]
    fn masks_one_and_three_digit_codes_and_never_reveals_a_short_number() {
        assert_eq!(mask_number("12025550123"), "1xxxxxxx123");
        assert_eq!(mask_number("9990000456"), "999xxxx456");
        assert_eq!(mask_number("44123"), "xxxxx");
        assert_eq!(mask_number("44🤫123"), "<invalid number>");
    }

    #[test]
    fn pair_creates_private_state_and_refuses_an_existing_db() {
        let _guard = PROCESS_TEST_LOCK.blocking_lock();
        let parent = tempfile::tempdir().unwrap();
        let state = parent.path().join("state");
        let (lock, db) = prepare_pair_db(&state).unwrap();
        assert_eq!(db, state.join("session.db"));
        assert_eq!(
            fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::write(&db, "fake session").unwrap();
        drop(lock);
        let error = prepare_pair_db(&state).unwrap_err();
        assert!(error.to_string().contains("already holds session.db"));
        assert_eq!(fs::read_to_string(db).unwrap(), "fake session");
    }

    #[tokio::test]
    async fn only_the_session_lock_holder_cleans_abandoned_transfers() {
        let _guard = PROCESS_TEST_LOCK.lock().await;
        let parent = tempfile::tempdir().unwrap();
        let file = parent.path().join("config.toml");
        fs::write(
            &file,
            r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "atm"
"#,
        )
        .unwrap();
        let config = Config::load(&file).unwrap();
        let (lock, db) = prepare_pair_db(&config.state_dir).unwrap();
        let stale = attachment::stage_dir(&config.state_dir).unwrap().keep();
        fs::write(stale.join("partial.bin"), "abandoned media").unwrap();
        let other_dir = config.state_dir.join("keep");
        fs::create_dir(&other_dir).unwrap();
        let link = config.state_dir.join("transfer-link");
        std::os::unix::fs::symlink(&other_dir, &link).unwrap();
        let ordinary_file = config.state_dir.join("transfer-notes");
        fs::write(&ordinary_file, "not a staging directory").unwrap();
        for result in [pair(&config).await, run(&config, &file, None).await] {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("session is in use")
            );
        }
        assert!(db.exists());
        assert!(stale.join("partial.bin").exists());
        drop(lock);

        // The bridge reaps abandoned staging before needing any live session.
        fs::remove_file(db).unwrap();
        let error = run(&config, &file, None).await.unwrap_err();
        assert!(error.to_string().contains("no session.db"));
        assert!(!stale.exists());
        assert!(other_dir.is_dir());
        assert!(link.is_symlink());
        assert!(ordinary_file.is_file());
        assert!(lock_state_dir(&config.state_dir).is_ok());
    }

    #[test]
    fn pairing_replaces_revoked_session_but_preserves_delivery_state() {
        let _guard = PROCESS_TEST_LOCK.blocking_lock();
        let parent = tempfile::tempdir().unwrap();
        let state = parent.path().join("state");
        let (lock, db) = prepare_pair_db(&state).unwrap();
        fs::write(&db, "revoked session").unwrap();
        fs::write(state.join("session.db-wal"), "old sidecar").unwrap();
        let marker = state.join(NEEDS_PAIRING_FILE);
        crate::state::write_atomic(&marker, b"").unwrap();
        let history = state.join("history.cursor");
        let recent = state.join("whatsapp-recent.json");
        fs::write(&history, "m200\n").unwrap();
        fs::write(&recent, "[\"m123\"]").unwrap();
        drop(lock);
        let (lock, new_db) = prepare_pair_db(&state).unwrap();
        assert_eq!(new_db, db);
        assert_eq!(fs::metadata(&db).unwrap().len(), 0);
        assert!(!state.join("session.db-wal").exists());
        assert!(marker.exists());
        assert_eq!(fs::read_to_string(history).unwrap(), "m200\n");
        assert_eq!(fs::read_to_string(recent).unwrap(), "[\"m123\"]");

        assert!(finish_pair(&state, false, Err(anyhow::anyhow!("QR expired"))).is_err());
        assert!(marker.exists());
        assert!(!db.exists());
        drop(lock);

        let (lock, _) = prepare_pair_db(&state).unwrap();
        fs::write(&db, "new linked session").unwrap();
        assert!(finish_pair(&state, true, Err(anyhow::anyhow!("login interrupted"))).is_err());
        assert!(marker.exists());
        drop(lock);
        assert!(
            prepare_pair_db(&state)
                .unwrap_err()
                .to_string()
                .contains("already holds session.db")
        );
        assert_eq!(fs::read_to_string(&db).unwrap(), "new linked session");

        let _lock = lock_state_dir(&state).unwrap();
        finish_pair(&state, true, Ok(())).unwrap();
        assert!(!marker.exists());
    }

    #[test]
    fn discards_incomplete_pair_files_and_allows_retry() {
        let _guard = PROCESS_TEST_LOCK.blocking_lock();
        let parent = tempfile::tempdir().unwrap();
        let state = parent.path().join("state");
        let (lock, db) = prepare_pair_db(&state).unwrap();
        for name in ["session.db-wal", "session.db-shm"] {
            fs::write(state.join(name), "fake SQLite sidecar").unwrap();
        }
        let other = state.join("notes");
        fs::write(&other, "not session data").unwrap();
        remove_session_files(&state).unwrap();
        assert!(SESSION_FILES.iter().all(|name| !state.join(name).exists()));
        assert!(other.exists());
        drop(lock);
        assert_eq!(prepare_pair_db(&state).unwrap().1, db);
    }

    #[test]
    fn refuses_existing_sidecars_even_without_session_db() {
        let parent = tempfile::tempdir().unwrap();
        let state = parent.path().join("state");
        DirBuilder::new().mode(0o700).create(&state).unwrap();
        let wal = state.join("session.db-wal");
        fs::write(&wal, "existing SQLite state").unwrap();
        let error = prepare_pair_db(&state).unwrap_err();
        assert!(error.to_string().contains("already holds session.db-wal"));
        assert_eq!(fs::read_to_string(wal).unwrap(), "existing SQLite state");
        assert!(!state.join("session.db").exists());
    }
}
