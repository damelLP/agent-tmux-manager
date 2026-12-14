//! Owner-only call lifecycle and reply routing. All media work stays off the message loop.

use std::{
    convert::Infallible,
    future::{Future, pending},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use async_channel::{Receiver, Sender};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{JoinError, JoinSet},
    time::{Instant, interval, sleep, timeout},
};
use whatsapp_rust::{
    Jid, Server,
    client::Client,
    types::{
        call::{CallAction, IncomingCall},
        events::{Event, EventHandler, EventInterest, EventKind},
    },
    voip::{
        CallEvent, CallHandle, CallTermination,
        audio::{WA_FRAME_SAMPLES, WA_SAMPLE_RATE},
    },
    voip_control::MediaCloseReason,
};

use crate::{atm::MessageId, config::Route, wa::mask_number};

mod echo_ref;
mod filler;
pub mod speak;
mod timing;
mod turns;
const MIC_FRAME: Duration = Duration::from_millis(60);
// The pinned PCM backend emits 320-sample playout chunks, independent of the 60 ms mic frames.
const PLAYOUT_FRAME: Duration = Duration::from_millis(20);
const PLAYOUT_SAMPLES: usize = WA_SAMPLE_RATE as usize / 50;
const MEDIA_SETUP: Duration = Duration::from_secs(20);

#[cfg(test)]
mod media_loopback;
#[cfg(test)]
use proof_media::*;
#[cfg(test)]
mod proof_media;

type RouteReplies = (Route, mpsc::Sender<turns::Reply>);

#[derive(Default)]
pub struct Replies {
    active: watch::Sender<Option<RouteReplies>>,
}

struct LiveReplies<'a>(&'a Replies);

impl Drop for LiveReplies<'_> {
    fn drop(&mut self) {
        self.0.active.send_replace(None);
    }
}

impl Replies {
    fn open(&self, route: Route) -> (LiveReplies<'_>, mpsc::Receiver<turns::Reply>) {
        let (tx, rx) = mpsc::channel(1);
        self.active.send_replace(Some((route, tx)));
        (LiveReplies(self), rx)
    }

    pub async fn try_speak(
        &self,
        route: &Route,
        text: &str,
        answers: impl IntoIterator<Item = MessageId>,
    ) -> bool {
        let tx = self
            .active
            .borrow()
            .as_ref()
            .filter(|(active, _)| active == route)
            .map(|(_, tx)| tx.clone());
        let Some(tx) = tx else {
            return false;
        };
        let (spoken, result) = oneshot::channel();
        tx.try_send(turns::Reply::new(text.to_owned(), spoken, answers))
            .is_ok()
            && result.await.is_ok()
    }
}

pub async fn relay_utterance(
    transcript: Result<String>,
    send: impl AsyncFnOnce(String) -> Result<MessageId>,
) -> Result<Option<MessageId>> {
    let transcript = transcript?;
    let text = transcript.trim();
    if text.is_empty() {
        return Ok(None);
    }
    send(format!("[call] {text}")).await.map(Some)
}

pub struct Ended {
    duration: Duration,
    pub result: Result<()>,
}

impl Ended {
    pub fn message(&self) -> String {
        let seconds = self.duration.as_secs();
        format!("[call ended {}:{:02}]", seconds / 60, seconds % 60)
    }
}

struct CallEvents(mpsc::Sender<Arc<Event>>);

impl EventHandler for CallEvents {
    fn handle_event(&self, event: Arc<Event>) {
        let _ = self.0.try_send(event);
    }

    fn interest(&self) -> EventInterest {
        EventInterest::of(&[EventKind::IncomingCall])
    }
}

pub async fn listen<F>(client: Arc<Client>, job: impl Fn(IncomingCall) -> F) -> Result<()>
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    let (tx, rx) = mpsc::channel(8);
    let _subscription = client.subscribe_handler(Arc::new(CallEvents(tx)));
    run_jobs(rx, job).await
}

pub(super) async fn run_jobs<F>(
    mut events: mpsc::Receiver<Arc<Event>>,
    job: impl Fn(IncomingCall) -> F,
) -> Result<()>
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    let mut active = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            Some(result) = active.join_next() => log_failure("worker", result),
            event = events.recv() => {
                let event = event.context("offer filter: call event stream ended")?;
                if let Event::IncomingCall(incoming) = &*event {
                    // Never queue an offer behind a call that's already being processed.
                    if active.is_empty() {
                        active.spawn(job((**incoming).clone()));
                    } else {
                        log_offer(incoming, None, "not checked (busy)");
                    }
                }
            }
        }
    }
}

pub async fn monitor(tasks: &mut JoinSet<Result<()>>) -> Infallible {
    if let Some(result) = tasks.join_next().await {
        log_failure("offer listener", result);
    }
    // A dead call listener must not make the main select! return.
    pending().await
}

fn log_failure(task: &str, result: Result<Result<()>, JoinError>) {
    match result {
        Ok(Ok(())) => (),
        Ok(Err(error)) => eprintln!("atm-wa: call: {error:#}"),
        Err(error) if !error.is_cancelled() => eprintln!("atm-wa: call: {task}: {error:#}"),
        Err(_) => (),
    }
}

fn offer_log(call: &IncomingCall, verified_owner: Option<&str>, status: &str) -> Option<String> {
    let CallAction::Offer { call_creator, .. } = &call.action else {
        return None;
    };
    // A LID is not a phone number. Log the verified PN if known, otherwise mask the wire identity.
    let caller = mask_number(verified_owner.unwrap_or(call.from.user.as_str()));
    Some(format!(
        "offer filter: offer from {caller} (address={}, creator device={}): owner filter {status}",
        call.from.server, call_creator.device,
    ))
}

fn log_offer(call: &IncomingCall, verified_owner: Option<&str>, status: &str) {
    if let Some(line) = offer_log(call, verified_owner, status) {
        eprintln!("atm-wa: call: {line}");
    }
}

fn direct_peers(call: &IncomingCall) -> Option<impl Iterator<Item = &Jid>> {
    let CallAction::Offer {
        call_creator,
        is_video: false,
        group_jid: None,
        audio,
        ..
    } = &call.action
    else {
        return None;
    };
    if call.offline || call.group.is_some() || audio.is_empty() {
        return None;
    }
    Some(
        [&call.from, call_creator]
            .into_iter()
            .chain(&call.participant),
    )
}

// An offer's caller_pn is a hint, not authorization. Require every direct peer identity to
// match the owner PN or its independently verified LID (not the digits of an unrelated LID).
async fn owner_audio_offer(
    call: &IncomingCall,
    owner: &Jid,
    verify_lid: impl AsyncFnOnce(&Jid) -> Result<bool>,
) -> Result<bool> {
    let Some(peers) = direct_peers(call) else {
        return Ok(false);
    };
    let mut lid = None;
    for peer in peers {
        let user = peer.user.as_str();
        if peer.integrator != 0 || user.is_empty() {
            return Ok(false);
        }
        match peer.server {
            Server::Pn if user == owner.user.as_str() => (),
            Server::Lid if lid.is_none_or(|prior| prior == user) => lid = Some(user),
            _ => return Ok(false),
        }
    }
    match lid {
        Some(lid) => verify_lid(&Jid::lid(lid)).await,
        None => Ok(true),
    }
}

pub async fn is_owner(client: &Client, call: &IncomingCall, owner: &str) -> Result<bool> {
    let owner = Jid::pn(owner);
    let matched = owner_audio_offer(call, &owner, async |lid| {
        // Use the local mapping to skip unknown callers without querying WhatsApp. The SDK can
        // learn it from the very offer we're filtering, so confirm against the server's PN lookup.
        let mapping = client
            .get_lid_pn_entry(lid)
            .await
            .context("identity check: look up caller's LID mapping")?;
        if !mapping.is_some_and(|entry| entry.phone_number.as_ref() == owner.user.as_str()) {
            return Ok(false);
        }
        let users = timeout(
            Duration::from_secs(5),
            client
                .contacts()
                .get_user_info(std::slice::from_ref(&owner)),
        )
        .await
        .context("identity check: owner lookup timed out")?
        .context("identity check: verify owner's LID")?;
        Ok(users.get(&owner).and_then(|info| info.lid.as_ref()) == Some(lid))
    })
    .await;
    match &matched {
        Ok(true) => log_offer(call, Some(owner.user.as_str()), "passed"),
        Ok(false) => log_offer(call, None, "ignored"),
        Err(_) => log_offer(call, None, "identity check failed"),
    }
    matched
}

async fn answer(
    client: &Client,
    incoming: &IncomingCall,
    source: Receiver<Vec<i16>>,
    sink: Sender<Vec<i16>>,
) -> Result<CallHandle> {
    // Standard Opus keeps the SDK's 16 kHz mono PCM ports and avoids MLOW's documented
    // loss of 10 ms frames at the start of talkspurts.
    timeout(
        MEDIA_SETUP,
        client.voip().accept(incoming).audio_opus(source, sink).start(),
    )
    .await
    .context("accept: setup timed out")?
    .with_context(|| {
        let lid = client.lid();
        let pn = client.pn();
        let media = incoming.media();
        format!(
            "accept: could not answer WhatsApp call (own LID={}, usable key by LID={}, explicit PN key={}, relay={})",
            lid.is_some(),
            media.is_some_and(|m| lid.as_ref().is_some_and(|lid| m.enc_for(Some(lid)).is_some())),
            media.is_some_and(|m| pn.as_ref().is_some_and(|pn| m.encs.iter().any(|key| key.to.as_ref() == Some(pn)))),
            media.is_some_and(|m| m.relay.is_some()),
        )
    })
}

#[derive(Clone, Copy, Default)]
pub struct Interaction {
    pub barge_in: bool,
    pub call_filler: bool,
}

pub struct TurnServices<H, D, S> {
    pub interaction: Interaction,
    pub recognize: H,
    pub deliver: D,
    pub render: S,
}

pub async fn run<H, D, S>(
    client: &Client,
    incoming: &IncomingCall,
    replies: &Replies,
    route: Route,
    route_current: impl Fn(&Route) -> bool,
    services: TurnServices<
        impl Fn(Vec<u8>) -> H + Send + 'static,
        impl Fn(Result<String>) -> D + Send + 'static,
        impl Fn(String) -> S + Send + 'static,
    >,
) -> Result<Ended>
where
    H: Future<Output = Result<String>> + Send + 'static,
    D: Future<Output = Result<Option<MessageId>>> + Send + 'static,
    S: Future<Output = Result<Vec<i16>>> + Send + 'static,
{
    let (mic, source) = async_channel::bounded(2);
    let (sink, speaker) = async_channel::bounded(4);
    let handle = answer(client, incoming, source, sink).await?;
    let started = Instant::now();
    let result = async {
        let mut events = handle.take_events().context("media: no lifecycle event stream")?;
        timeout(MEDIA_SETUP, async {
            while !handle.media_connected() {
                tokio::select! {
                    biased;
                    event = events.recv() => {
                        if media_closed(event.context("media: lifecycle stream closed before readiness")?)? {
                            bail!("media: call closed before readiness");
                        }
                    },
                    () = handle.wait_ended() => bail!("media: call ended before readiness"),
                    () = sleep(PLAYOUT_FRAME) => (),
                }
            }
            Ok(())
        })
        .await
        .context("media: readiness timed out")??;
        let (active, rx) = replies.open(route.clone());
        // Supervise the media task so its panic still leads to cleanup and an ended notice.
        let mut media = JoinSet::new();
        media.spawn(turns::run(
            mic, speaker, rx, services.recognize, services.deliver, services.render,
            turns::Options { interaction: services.interaction, reporter: timing::Reporter::default() },
        ));
        let mut check_route = interval(Duration::from_secs(1));
        let result = loop {
            tokio::select! {
                biased;
                event = events.recv() => match event.map(media_closed) {
                    Ok(Ok(false)) => (),
                    Ok(Err(error)) => break Err(error),
                    Ok(Ok(true)) => break Ok(()),
                    Err(error) => {
                        // The SDK may close the event channel before marking the handle ended.
                        // Treat it as terminal even if the final lifecycle event was lost.
                        break Err(anyhow::Error::new(error).context("media: lifecycle stream closed"));
                    },
                },
                () = handle.wait_ended() => break Ok(()),
                result = media.join_next() => break result.context("media: missing PCM task")
                    .and_then(|joined| joined.context("media: PCM task failed"))
                    .and_then(|outcome| outcome),
                _ = check_route.tick() => {
                    if !route_current(&route) {
                        break Err(anyhow::anyhow!("owner route changed during call"));
                    }
                },
            }
        };
        drop(active); // Resume text before tearing down, or sending the ended notice.
        media.shutdown().await;
        result
    }
    .await;
    let duration = started.elapsed();
    // Peer hangup leaves nothing to terminate; on a local fault this notifies the peer.
    match timeout(Duration::from_secs(3), handle.terminate()).await {
        Ok(CallTermination::PeerNotified | CallTermination::AlreadyEnded) => (),
        Ok(CallTermination::LocalOnly(error)) => {
            let error = anyhow::Error::new(error);
            eprintln!("atm-wa: call: terminate: call ended locally; hangup send failed: {error:#}");
        }
        Ok(outcome) => eprintln!("atm-wa: call: terminate: unconfirmed hangup: {outcome:?}"),
        Err(error) => {
            handle.hangup_local().await;
            eprintln!(
                "atm-wa: call: terminate: call ended locally; hangup send timed out: {error:#}"
            );
        }
    }
    Ok(Ended { duration, result })
}

fn media_closed(event: CallEvent) -> Result<bool> {
    match event {
        CallEvent::RelayAllocateFailed(code) => {
            bail!("media: relay declined allocation (STUN {code})")
        }
        CallEvent::RelayAllocateTimedOut => bail!("media: relay did not acknowledge allocation"),
        CallEvent::MediaSetupFailed(reason) => bail!("media: setup failed: {reason}"),
        CallEvent::RelayReconnectTimedOut => bail!("media: relay reconnect timed out"),
        CallEvent::Closed(MediaCloseReason::Local) => return Ok(true),
        CallEvent::Closed(reason) => bail!("media: call closed: {reason:?}"),
        CallEvent::AudioSilent { .. }
        | CallEvent::AudioReceptionStalled { .. }
        | CallEvent::AudioCodecSwitched { .. } => eprintln!("atm-wa: call: media: {event:?}"),
        _ => (),
    }
    Ok(false)
}

// Keep the step-0 waveform for the offline codec comparison fixtures only.
#[cfg(test)]
const BEEPS: [Option<(f32, usize)>; 10] = [
    None,
    None,
    None,
    Some((880., 0)),
    Some((880., 1)),
    None,
    None,
    None,
    Some((1100., 0)),
    Some((1100., 1)),
];

#[cfg(test)]
fn beep_frame(tone: Option<(f32, usize)>) -> Vec<i16> {
    let Some((frequency, frame)) = tone else {
        return vec![0; WA_FRAME_SAMPLES];
    };
    tone_frame(frequency, 8000., frame, 2)
}

fn tone_frame(frequency: f32, amplitude: f32, frame: usize, frames: usize) -> Vec<i16> {
    let fade = (WA_SAMPLE_RATE / 200) as usize; // 5 ms, to avoid a click at either end.
    (frame * WA_FRAME_SAMPLES..(frame + 1) * WA_FRAME_SAMPLES)
        .map(|sample| {
            let phase = std::f32::consts::TAU * frequency * sample as f32 / WA_SAMPLE_RATE as f32;
            let envelope =
                sample.min(frames * WA_FRAME_SAMPLES - 1 - sample).min(fade) as f32 / fade as f32;
            (amplitude * envelope * phase.sin()) as i16
        })
        .collect()
}

fn wav(pcm: &[i16]) -> Vec<u8> {
    let data_len = (pcm.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0"); // PCM, mono
    wav.extend_from_slice(&WA_SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(WA_SAMPLE_RATE * 2).to_le_bytes());
    wav.extend_from_slice(b"\x02\0\x10\0data"); // 2 bytes per sample, 16 bits
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend(pcm.iter().flat_map(|sample| sample.to_le_bytes()));
    wav
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::{
        types::call::CallAudioCodec,
        voip::{
            audio::{WaOpusDecoder, WaOpusEncoder},
            session::{MediaPipeline, MediaPipelineParams},
        },
    };

    #[tokio::test]
    async fn route_speaks_only_the_current_owner_thread_and_falls_back_on_end() {
        let router = Replies::default();
        let route = Route {
            number: "200".into(),
            address: "@owner".into(),
            agent: "helper".into(),
            guest: false,
        };
        let other_route = Route {
            agent: "other".into(),
            ..route.clone()
        };
        let (active, mut rx) = router.open(route.clone());
        assert!(!router.try_speak(&other_route, "different thread", []).await);
        assert!(rx.try_recv().is_err());
        let (spoken, ()) = tokio::join!(router.try_speak(&route, "speak this", []), async {
            let reply = rx.recv().await.unwrap();
            assert_eq!(reply.text, "speak this");
            reply.spoken.send(turns::SpeechDisposition::Played).unwrap();
        });
        assert!(spoken);
        let (spoken, ()) = tokio::join!(router.try_speak(&route, "interrupted", []), async {
            let reply = rx.recv().await.unwrap();
            drop(active);
            drop(reply); // E.g. fault or hangup during playback.
        });
        assert!(!spoken);
        assert!(!router.try_speak(&route, "after call", []).await);
    }

    #[tokio::test]
    async fn live_speech_does_not_use_the_whatsapp_text_echo_filter() {
        use crate::{
            atm::{MessageId, Reply},
            echo::EchoBook,
        };

        let dir = tempfile::tempdir().unwrap();
        let book = EchoBook::new(dir.path().to_path_buf());
        let replies = Replies::default();
        let route = Route {
            number: "200".into(),
            address: "@owner".into(),
            agent: "helper".into(),
            guest: false,
        };
        let echo = book.thread(&route);
        let chat_id = MessageId::parse("m1").unwrap();
        let (active, mut rx) = replies.open(route.clone());
        for reply_to in [None, Some(chat_id)] {
            let (delivery, ()) = tokio::join!(
                echo.deliver(
                    &replies,
                    &route,
                    Reply::new(MessageId::parse("m2").unwrap(), reply_to, "speech"),
                    async |_| panic!("unexpected WhatsApp text")
                ),
                async {
                    let reply = rx.recv().await.unwrap();
                    assert_eq!(reply.text, "speech");
                    reply.spoken.send(turns::SpeechDisposition::Played).unwrap();
                },
            );
            delivery.unwrap();
        }
        drop(active);
        echo.deliver(
            &replies,
            &route,
            Reply::new(MessageId::parse("m3").unwrap(), Some(chat_id), "local only"),
            async |_| panic!("ATM-only reply escaped after hangup"),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn active_call_strips_directives_but_still_delivers_echo_eligible_files_and_polls() {
        use crate::{
            atm::{MessageId, Reply},
            attachment::outbound::Item,
            echo::EchoBook,
            poll::Definition,
        };

        let dir = tempfile::tempdir().unwrap();
        let id = |n: u8| MessageId::parse(&format!("m{n}")).unwrap();
        let route = Route {
            number: "200".into(),
            address: "@owner".into(),
            agent: "helper".into(),
            guest: false,
        };
        let echo = EchoBook::new(dir.path().to_path_buf()).thread(&route);
        echo.record_send(std::future::ready(Ok(id(1))))
            .await
            .unwrap();
        let router = Replies::default();
        let (_active, mut rx) = router.open(route.clone());
        for (played, parent, tag) in [
            (true, Some(id(1)), ""),
            (false, Some(id(1)), ""),
            (true, None, "[whatsapp]\n"),
            (false, None, "[whatsapp]\n"),
        ] {
            let (delivered, ()) = tokio::join!(
                echo.deliver(
                    &router,
                    &route,
                    Reply::new(id(3), parent, format!(
                        "{tag}hello\n[file] ~/folder/private.pdf\n[poll] Pick one\n- A\n- B\nfinish"
                    )),
                    async |reply| {
                        assert_eq!(
                            reply.items,
                            [
                                Item::File("~/folder/private.pdf".into()),
                                Item::Poll(
                                    Definition::from_lines(
                                        "Pick one",
                                        vec!["A".into(), "B".into()]
                                    )
                                    .unwrap()
                                ),
                            ]
                        );
                        assert_eq!(reply.text, if played { "" } else { "hello\nfinish" });
                        Ok(())
                    }
                ),
                async {
                    let speaking = timeout(Duration::from_secs(1), rx.recv())
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(speaking.text, "hello\nfinish");
                    if played {
                        speaking.spoken.send(turns::SpeechDisposition::Played).unwrap();
                    } // Otherwise drop the acknowledgement, simulating speech failure.
                }
            );
            delivered.unwrap();
        }
        timeout(
            Duration::from_secs(1),
            echo.deliver(
                &router,
                &route,
                Reply::new(id(4), Some(id(1)), "[file] ~/only.pdf"),
                async |reply| {
                    assert_eq!(reply.items, [Item::File("~/only.pdf".into())]);
                    assert!(reply.text.is_empty());
                    Ok(())
                },
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(rx.try_recv().is_err(), "file-only reply queued speech");
        echo.deliver(
            &router,
            &route,
            Reply::new(id(5), Some(id(2)), "[poll] Not for chat\n- A\n- B"),
            async |_| panic!("ATM-only poll passed the WhatsApp echo gate"),
        )
        .await
        .unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn call_messages_drop_blank_transcripts_and_format_elapsed_time() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let id = MessageId::parse("m1").unwrap();
        let send = async |text| {
            tx.send(text).unwrap();
            Ok(id)
        };
        assert_eq!(
            relay_utterance(Ok("  \n ".into()), send).await.unwrap(),
            None
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(
            relay_utterance(Ok("  spoken words \n".into()), send)
                .await
                .unwrap(),
            Some(id)
        );
        assert_eq!(rx.try_recv().unwrap(), "[call] spoken words");
        assert_eq!(
            Ended {
                duration: Duration::from_millis(65_999),
                result: Ok(())
            }
            .message(),
            "[call ended 1:05]"
        );
    }

    fn offer(from: Jid, is_video: bool, group_jid: Option<Jid>) -> IncomingCall {
        IncomingCall::builder()
            .from(from.clone())
            .stanza_id("stanza".into())
            .offline(false)
            .action(CallAction::Offer {
                call_id: "call".into(),
                call_creator: from,
                caller_pn: Some(Jid::pn("200")), // Deliberately useless as proof of identity.
                caller_country_code: None,
                device_class: None,
                joinable: false,
                is_video,
                audio: vec![CallAudioCodec {
                    enc: "opus".into(),
                    rate: WA_SAMPLE_RATE,
                }],
                group_jid,
            })
            .build()
    }

    #[tokio::test]
    async fn accepts_owner_only_and_never_trusts_the_offer_pn_hint() {
        let owner = Jid::pn("200");
        let verified = async |lid: &Jid| Ok(lid.user == "500");
        for (peer, video, group, expected) in [
            (owner.clone().with_device(3), false, None, true),
            (Jid::lid("500"), false, None, true),
            (Jid::pn("300"), false, None, false),  // Guest.
            (Jid::pn("400"), false, None, false),  // Unknown.
            (Jid::lid("200"), false, None, false), // LID matching owner's PN digits.
            (owner.clone(), true, None, false),
            (
                owner.clone(),
                false,
                Some(Jid::new("99", Server::Group)),
                false,
            ),
        ] {
            assert_eq!(
                owner_audio_offer(&offer(peer, video, group), &owner, verified)
                    .await
                    .unwrap(),
                expected
            );
        }
        let mut conflicting = offer(owner.clone(), false, None);
        conflicting.participant = Some(Jid::pn("300"));
        assert!(
            !owner_audio_offer(&conflicting, &owner, verified)
                .await
                .unwrap()
        );
        conflicting.participant = None;
        conflicting.offline = true;
        assert!(
            !owner_audio_offer(&conflicting, &owner, verified)
                .await
                .unwrap()
        );
    }

    #[test]
    fn offer_log_masks_wire_identity_and_uses_verified_owner_only_when_known() {
        let incoming = offer(Jid::lid("100000000123").with_device(2), false, None);
        let passed = offer_log(&incoming, Some("447700900123"), "passed").unwrap();
        let ignored = offer_log(&incoming, None, "ignored").unwrap();
        assert!(
            passed.contains("44xxxxxxx123 (address=lid, creator device=2): owner filter passed")
        );
        assert!(
            ignored.contains("1xxxxxxxx123 (address=lid, creator device=2): owner filter ignored")
        );
        for line in [passed, ignored] {
            assert!(!line.contains("100000000123"));
            assert!(!line.contains("447700900123"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn sends_two_short_beeps_then_keeps_feeding_silence_during_capture() {
        let (mic, source) = async_channel::bounded(2);
        let producer = tokio::spawn(feed_mic(mic));
        let start = Instant::now();
        let mut heard = Vec::new();
        while let Ok(frame) = source.recv().await {
            assert_eq!(frame.len(), 960);
            assert_eq!(Instant::now() - start, MIC_FRAME * heard.len() as u32);
            heard.push(frame.iter().any(|&sample| sample != 0));
        }
        assert_eq!(producer.await.unwrap(), 167);
        assert_eq!(heard.len(), 167);
        assert_eq!(
            &heard[..BEEPS.len()],
            &[
                false, false, false, true, true, false, false, false, true, true
            ]
        );
        assert!(heard[BEEPS.len()..].iter().all(|&audible| !audible));
    }

    #[tokio::test(start_paused = true)]
    async fn ten_second_capture_inserts_silence_between_chunks_and_after_close() {
        let start = Instant::now();
        let (sink, speaker) = async_channel::bounded(4);
        sink.try_send(vec![5; PLAYOUT_SAMPLES]).unwrap();
        let (capture, ()) = tokio::join!(capture(&speaker), async {
            sleep(PLAYOUT_FRAME * 2 + Duration::from_millis(1)).await;
            sink.try_send(vec![7; PLAYOUT_SAMPLES]).unwrap();
            sleep(PLAYOUT_FRAME).await;
            sink.try_send(vec![0; 100]).unwrap();
            sink.close();
        });
        assert_eq!(Instant::now() - start, CAPTURE);
        assert_eq!(capture.pcm.len(), 160_000);
        assert_eq!(capture.received, 3);
        assert_eq!(CAPTURE_FRAMES - capture.received, 497);
        assert_eq!(capture.nonzero, 2);
        assert_eq!(capture.wrong_size, 1);
        let (peak, rms) = capture.levels();
        assert_eq!(peak, 7);
        assert!((rms - (74.0_f64 / 500.0).sqrt()).abs() < 1e-12);
        let (chunks, rest) = capture.pcm.as_chunks::<PLAYOUT_SAMPLES>();
        assert!(rest.is_empty());
        assert_eq!(chunks[0], [5; PLAYOUT_SAMPLES]);
        assert_eq!(chunks[1], [0; PLAYOUT_SAMPLES]);
        assert_eq!(chunks[2], [7; PLAYOUT_SAMPLES]);
        assert!(chunks[3..].as_flattened().iter().all(|&sample| sample == 0));
    }

    #[test]
    fn wav_has_mono_16khz_signed_pcm_and_correct_lengths() {
        let mut pcm = vec![0; CAPTURE_SAMPLES];
        pcm[..2].copy_from_slice(&[-4, 256]);
        let wav = wav(&pcm);
        assert_eq!(wav.len(), 320_044);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[4..8], &320_036u32.to_le_bytes());
        assert_eq!(&wav[8..24], b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        assert_eq!(&wav[24..28], &16_000u32.to_le_bytes());
        assert_eq!(&wav[28..32], &32_000u32.to_le_bytes());
        assert_eq!(&wav[32..40], b"\x02\0\x10\0data");
        assert_eq!(&wav[40..44], &320_000u32.to_le_bytes());
        assert_eq!(&wav[44..48], &[0xfc, 0xff, 0x00, 0x01]);
    }

    #[tokio::test]
    async fn call_test_builder_preaccepts_with_the_standard_opus_capability() {
        use whatsapp_rust::{NodeBuilder, test_support::CallFixture, wacore_binary::NodeContent};

        // The SDK's in-process server has no network access. The dummy ciphertext is never
        // decryptable, but the actual answer builder sends preaccept before attempting decrypt.
        let fixture = CallFixture::new().await.unwrap();
        let peer = fixture.peer().clone().with_device(2);
        fixture
            .inject(
                NodeBuilder::new("call")
                    .attr("from", peer.clone())
                    .attr("id", "stanza")
                    .attr("t", "1700000000")
                    .children([NodeBuilder::new("offer")
                        .attr("call-id", "test-audio")
                        .attr("call-creator", peer)
                        .children([
                            NodeBuilder::new("audio")
                                .attr("enc", "opus")
                                .attr("rate", "16000")
                                .build(),
                            NodeBuilder::new("enc")
                                .attr("type", "msg")
                                .bytes(vec![1])
                                .build(),
                        ])
                        .build()])
                    .build(),
            )
            .await
            .unwrap();
        let events = fixture.events().unwrap();
        let incoming = events
            .iter()
            .find_map(|event| match &**event {
                Event::IncomingCall(incoming)
                    if matches!(incoming.action, CallAction::Offer { .. }) =>
                {
                    Some(incoming)
                }
                _ => None,
            })
            .expect("synthetic incoming offer");
        let (_mic, source) = async_channel::bounded(2);
        let (sink, _speaker) = async_channel::bounded(4);
        let error = answer(fixture.client(), incoming, source, sink)
            .await
            .err()
            .expect("dummy call key must fail");
        assert!(format!("{error:#}").contains("callKey decrypt failed"));
        let sent = fixture.outgoing_stanzas().unwrap();
        let capability = sent
            .iter()
            .filter_map(|node| node.get_optional_child("preaccept"))
            .find_map(|node| node.get_optional_child("capability"))
            .expect("the real builder must send a preaccept capability");
        let Some(NodeContent::Bytes(bytes)) = &capability.content else {
            panic!("preaccept capability must be bytes");
        };
        assert_eq!(
            bytes.as_slice(),
            &whatsapp_rust::wacore::stanza::call::CAPABILITY_STANDARD_OPUS_PREACCEPT
        );
        fixture.shutdown().await.unwrap();
    }

    #[test]
    fn headless_opus_srtp_loopback() {
        // The voip-cli loopback with synthetic PCM in the same format as the answer builder.
        assert_eq!(CALL_AUDIO.sample_rate, WA_SAMPLE_RATE);
        assert_eq!(CALL_AUDIO.channels, 1);
        assert_eq!(CALL_AUDIO.samples_per_frame as usize, WA_FRAME_SAMPLES);
        let params = MediaPipelineParams {
            call_key: &[42; 32],
            self_lid: "500:0@lid",
            peer_lid: "500:0@lid",
            ssrc: 1,
            samples_per_packet: CALL_AUDIO.rtp_timestamp_step,
            warp_mi_tag_len: 4,
        };
        let mut sender = MediaPipeline::new(&params).unwrap();
        let mut receiver = MediaPipeline::new(&params).unwrap();
        let mut encoder = WaOpusEncoder::new().unwrap();
        let mut decoder = WaOpusDecoder::new().unwrap();
        let mut nonzero = 0;
        for tone in BEEPS {
            let encoded = encoder.encode(&beep_frame(tone)).unwrap();
            let protected = sender.protect_audio(&encoded);
            let (_, payload) = receiver.unprotect_audio(&protected).unwrap();
            let decoded = decoder.decode(&payload).unwrap();
            assert_eq!(decoded.len(), WA_FRAME_SAMPLES);
            if tone.is_some() {
                nonzero += decoded
                    .iter()
                    .filter(|sample| sample.unsigned_abs() > 100)
                    .count();
            }
        }
        assert!(nonzero > WA_FRAME_SAMPLES);
    }
}
