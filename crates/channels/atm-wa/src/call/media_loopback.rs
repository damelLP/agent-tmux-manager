//! Two real SDK media endpoints over a synthetic in-process relay. No WhatsApp account or sockets.

mod interrupt;
mod scripted;

use super::{
    CALL_AUDIO, CAPTURE_FRAMES, Capture, MIC_FRAMES, PLAYOUT_SAMPLES, beep_frame, capture, feed_mic,
};
use async_channel::{Receiver, Sender, bounded};
use async_trait::async_trait;
use bytes::Bytes;
use std::{
    fs,
    net::Ipv4Addr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::mpsc,
    time::{Instant, sleep_until, timeout},
};

use super::{MIC_FRAME, Replies, relay_utterance, speak, timing, tone_frame, turns};
use crate::{
    PROCESS_TEST_LOCK,
    atm::MessageId,
    config::{Config, Route},
    voice::{TranscribeConfig, transcribe_call},
};
use whatsapp_rust::{
    TokioRuntime,
    test_support::CallFixture,
    voip::{
        AudioFormat, CallEvent,
        audio::WaOpusEncoder,
        session::{MediaPipeline, MediaPipelineParams},
    },
    voip_control::{
        CallDirection, MediaAudioIo, MediaAudioPorts, MediaAudioSpec, MediaCloseReason,
        MediaOpenContext, MediaSessionKey, MediaSessionSpec, MediaStats, MediaVideoChannels,
        VoipMediaBackend, VoipMediaSession, wacore_backend::WacoreVoipMediaBackend,
    },
    wacore::{
        voip::stun,
        voip_control::{
            control::video_control_channel,
            transport::{
                RelayEndpointParams, RelayResult, RelayTransport, RelayTransportError,
                RelayTransportEvent, RelayTransportFactory, RelayTransportProvider,
            },
        },
    },
};

const FIRST_PORT: u16 = 40000;
const IDS: [&str; 2] = ["100:0@lid", "200:0@lid"];
const TEST_CALL_KEY: [u8; 32] = [42; 32];

struct RelayEnd {
    local: Sender<RelayTransportEvent>,
    peer: Sender<RelayTransportEvent>,
}

fn relay_error(message: &'static str) -> RelayTransportError {
    RelayTransportError::adapter(std::io::Error::other(message))
}

#[async_trait]
impl RelayTransport for RelayEnd {
    async fn send(&self, packet: Bytes) -> RelayResult<()> {
        let stun_type = stun::is_stun_packet(&packet)
            .then(|| stun::stun_message_type(&packet))
            .flatten();
        let (sink, packet) = match stun_type {
            Some(stun::MSG_ALLOCATE_REQUEST) => {
                let id = stun::stun_transaction_id(&packet)
                    .and_then(|id| id.try_into().ok())
                    .ok_or_else(|| relay_error("invalid synthetic allocation transaction ID"))?;
                let response =
                    stun::encode_stun_request(stun::MSG_ALLOCATE_SUCCESS, &id, &[], None, false);
                (&self.local, Bytes::from(response))
            }
            Some(_) => return Ok(()), // Relay-targeted ping; irrelevant to media.
            None => (&self.peer, packet), // SRTP and RTCP cross without any transformation.
        };
        sink.try_send(RelayTransportEvent::PacketReceived(packet))
            .map_err(|_| relay_error("synthetic relay queue unavailable"))
    }

    async fn disconnect(&self) {
        self.local.close();
    }
}

struct EndpointFactory {
    transport: Arc<RelayEnd>,
    events: Receiver<RelayTransportEvent>,
}

#[async_trait]
impl RelayTransportFactory for EndpointFactory {
    async fn connect(
        &self,
    ) -> RelayResult<(Arc<dyn RelayTransport>, Receiver<RelayTransportEvent>)> {
        Ok((self.transport.clone(), self.events.clone()))
    }
}

struct RelayPair([Arc<EndpointFactory>; 2]);

impl RelayPair {
    fn new() -> Self {
        let (first, first_rx) = bounded(64);
        let (second, second_rx) = bounded(64);
        Self([
            Arc::new(EndpointFactory {
                transport: Arc::new(RelayEnd {
                    local: first.clone(),
                    peer: second.clone(),
                }),
                events: first_rx,
            }),
            Arc::new(EndpointFactory {
                transport: Arc::new(RelayEnd {
                    local: second,
                    peer: first,
                }),
                events: second_rx,
            }),
        ])
    }
}

#[async_trait]
impl RelayTransportProvider for RelayPair {
    async fn factory(
        &self,
        endpoint: &RelayEndpointParams,
    ) -> RelayResult<Arc<dyn RelayTransportFactory>> {
        if !endpoint.addr.ip().is_loopback() {
            return Err(relay_error("test relay only accepts loopback endpoints"));
        }
        match endpoint.addr.port().checked_sub(FIRST_PORT) {
            Some(index @ 0..=1) => Ok(self.0[index as usize].clone()),
            _ => Err(relay_error("unknown synthetic relay endpoint")),
        }
    }
}

fn media_spec(index: usize, format: AudioFormat) -> MediaSessionSpec {
    MediaSessionSpec::builder()
        .key(
            MediaSessionKey::builder()
                .call_id(format!("test-media-{index}"))
                .generation(1)
                .build(),
        )
        // Enter after signaling with both participants' identities and test key already known.
        .direction(CallDirection::Incoming)
        .self_lid(IDS[index].into())
        .peer_lid(IDS[1 - index].into())
        .call_key(TEST_CALL_KEY.to_vec())
        .ssrc(1 + index as u32)
        .audio(
            MediaAudioSpec::builder()
                .format(format)
                .io(MediaAudioIo::Pcm)
                .build(),
        )
        .relay_token(vec![1; 16])
        .auth_token(vec![])
        .relay_ip(Ipv4Addr::LOCALHOST.to_string())
        .relay_port(FIRST_PORT + index as u16)
        .integrity_key(b"in-process-test".to_vec())
        .warp_mi_tag_len(4)
        .enable_media(true)
        .enable_video(false)
        .enable_sframe(true)
        .build()
}

struct Endpoint {
    mic: Sender<Vec<i16>>,
    speaker: Receiver<Vec<i16>>,
    session: Arc<dyn VoipMediaSession>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.session.close(MediaCloseReason::Local);
    }
}

async fn open(backend: &WacoreVoipMediaBackend, index: usize, format: AudioFormat) -> Endpoint {
    let spec = media_spec(index, format);
    let session = backend.reserve(&spec.key, spec.direction);
    let events = session.subscribe();
    let (mic, source) = bounded(2);
    let (sink, speaker) = bounded(4);
    let (control_sender, control) = video_control_channel();
    let ctx = MediaOpenContext::builder()
        .audio(MediaAudioPorts::Pcm {
            source: Arc::new(source),
            sink: Arc::new(sink),
        })
        .video_channels(
            MediaVideoChannels::builder()
                .control_sender(control_sender)
                .control(control)
                .video_in(bounded(1).1)
                .video_out(bounded(1).0)
                .build(),
        )
        .muted(Arc::new(false.into()))
        .peer_video_orientations(Vec::new())
        .build();
    let endpoint = Endpoint {
        mic,
        speaker,
        session,
    };
    backend
        .open(spec, ctx)
        .await
        .expect("open pinned SDK media backend");
    loop {
        match events
            .recv()
            .await
            .expect("media event stream closed before allocation")
        {
            CallEvent::RelayAllocated => break,
            CallEvent::Closed(reason) => panic!("media closed before allocation: {reason:?}"),
            _ => (),
        }
    }
    endpoint
}

async fn round_trip(format: AudioFormat) {
    tokio::time::timeout(Duration::from_secs(20), async {
        let fixture = CallFixture::new().await.unwrap();
        let client = fixture.client();
        client.set_relay_transport_provider(Arc::new(RelayPair::new()));
        let backend = WacoreVoipMediaBackend::new(Arc::new(TokioRuntime), Arc::downgrade(client));
        let (first, second) = tokio::join!(open(&backend, 0, format), open(&backend, 1, format));
        for endpoint in [&first, &second] {
            // Like the bridge, discard priming frames before starting the ten-second clock.
            for _ in 0..endpoint.speaker.len() {
                let _ = endpoint.speaker.try_recv();
            }
        }
        let (a, b, tx_a, tx_b) = tokio::join!(
            capture(&first.speaker),
            capture(&second.speaker),
            feed_mic(first.mic.clone()),
            feed_mic(second.mic.clone()),
        );
        assert!(
            tx_a > MIC_FRAMES - 8 && tx_b > MIC_FRAMES - 8,
            "mic feed starved"
        );
        for (index, (captured, endpoint)) in [(a, &first), (b, &second)].into_iter().enumerate() {
            let stats = endpoint.session.stats();
            assert!(
                stats.rtp_received > 100,
                "expected sustained protected audio, not just the beeps: {stats:?}"
            );
            if format == CALL_AUDIO {
                assert!(
                    stats.foreign_frames_decoded > 0,
                    "libopus decoded no frames: {stats:?}"
                );
            } else {
                assert!(
                    stats.audio_frames_decoded > 0,
                    "MLOW decoded no frames: {stats:?}"
                );
            }
            assert_eq!(stats.srtp_unprotect_failed, 0);
            assert_eq!(stats.sframe_decrypt_failed, 0);
            assert_eq!(stats.outbound_frames_without_encoder, 0);
            assert_eq!(stats.codec_switches, 0);
            assert_eq!(captured.pcm.len(), CAPTURE_FRAMES * PLAYOUT_SAMPLES);
            assert_eq!(captured.wrong_size, 0);
            // Allow some scheduler jitter but require normally paced sink output.
            assert!(captured.received >= CAPTURE_FRAMES * 9 / 10, "playout starved");
            let (peak, rms) = captured.levels();
            eprintln!("{:?} endpoint {index}: rtp={} decoded={} foreign_decoded={} capture={}/{CAPTURE_FRAMES} peak={peak} rms={rms:.2}",
                format.codec, stats.rtp_received, stats.audio_frames_decoded, stats.foreign_frames_decoded, captured.received);
            assert!(
                captured.nonzero > 0 && peak > 1000 && rms > 10.,
                "no audible capture: peak={peak}, rms={rms}, media={stats:?}"
            );
        }
        drop((first, second));
        fixture.shutdown().await.unwrap();
    })
    .await
    .expect("synthetic media loopback timed out");
}

async fn fake_service(
    listener: &TcpListener,
    handler: impl FnOnce(&str, &[u8]) -> (&'static str, &'static str, Vec<u8>),
) {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut request = Vec::new();
    let header_end = loop {
        let read = socket.read_buf(&mut request).await.unwrap();
        assert!(read > 0 && request.len() < 256 * 1024);
        if let Some(offset) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break offset + 4;
        }
    };
    let header = std::str::from_utf8(&request[..header_end])
        .unwrap()
        .to_owned();
    let content_length: usize = header
        .lines()
        .find_map(|line| line.strip_prefix("Content-Length: "))
        .map_or(0, |length| length.parse().unwrap());
    assert!(content_length < 256 * 1024);
    while request.len() < header_end + content_length {
        assert!(socket.read_buf(&mut request).await.unwrap() > 0);
    }
    let (status, mime, response) =
        handler(&header, &request[header_end..header_end + content_length]);
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.len()
    );
    let mut body = header.into_bytes();
    body.extend_from_slice(&response);
    socket.write_all(&body).await.unwrap();
    socket.shutdown().await.unwrap();
}

fn seat_cli(dir: &Path, script: &str) -> PathBuf {
    let path = dir.join("test atm");
    fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn owner_route() -> Route {
    Route {
        number: "200".into(),
        address: "@owner".into(),
        agent: "helper".into(),
        guest: false,
    }
}

async fn expect_checked_voice(
    server: &TcpListener,
    speech: &speak::CallSpeech,
    health: Option<(&'static str, &'static [u8])>,
    expected: &str,
) {
    let stub = async {
        if let Some((status, response)) = health {
            fake_service(server, |header, body| {
                assert!(header.starts_with("GET /health HTTP/") && body.is_empty());
                (status, "application/json", response.to_vec())
            })
            .await;
        }
        fake_service(server, |header, body| {
            assert!(header.starts_with("POST /v1/audio/speech HTTP/"));
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(body).unwrap()["voice"],
                expected
            );
            ("200 OK", "audio/ogg", speak::test_ogg(1000., 6))
        })
        .await;
    };
    let ((), pcm) = timeout(Duration::from_secs(8), async {
        tokio::join!(stub, async {
            speech.prepare().await;
            speech.synthesize("test reply").await
        })
    })
    .await
    .unwrap();
    assert!(!pcm.unwrap().is_empty());
}

#[tokio::test]
async fn unlisted_or_unverifiable_voice_falls_back_and_default_needs_no_health_check() {
    let _guard = PROCESS_TEST_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let atm = seat_cli(
        dir.path(),
        r#"[ "$*" = 'seat show helper --json' ]; printf '{}\n'"#,
    );
    for (setting, health) in [
        ("", None),
        ("voice = 'default'", None),
        (
            "voice = 'unlisted-voice'",
            Some(("200 OK", br#"{"voices":["another-voice"]}"#.as_slice())),
        ),
        (
            "voice = 'unverified-voice'",
            Some(("503 Service Unavailable", b"unavailable".as_slice())),
        ),
        (
            "voice = 'malformed-health'",
            Some(("200 OK", b"not json".as_slice())),
        ),
    ] {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let settings = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            settings.path(),
            format!(
                "[speak]\nurl = 'http://{}'\n{setting}\n",
                server.local_addr().unwrap()
            ),
        )
        .unwrap();
        let config = speak::SpeakConfig::load(settings.path()).unwrap().unwrap();
        let speech = speak::CallSpeech::new(Some(Arc::new(config)), &atm, &owner_route());
        expect_checked_voice(&server, &speech, health, "default").await;
    }
}

#[tokio::test]
async fn seat_voice_wins_only_if_verified_and_lookup_errors_use_bridge_voice() {
    let _guard = PROCESS_TEST_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("atm-config.toml");
    let listed = br#"{"voices":["seat-voice","bridge-voice"]}"#.as_slice();
    for (script, health, expected) in [
        (
            r#"printf '%s\n' '{"voice":"seat-voice"}'"#,
            Some(("200 OK", listed)),
            "seat-voice",
        ),
        (
            r#"printf '%s\n' '{"voice":"unlisted-voice"}'"#,
            Some(("200 OK", listed)),
            "bridge-voice",
        ),
        (
            r#"printf '%s\n' '{}'"#,
            Some(("200 OK", listed)),
            "bridge-voice",
        ),
        (
            r#"printf '%s\n' 'not JSON'"#,
            Some(("200 OK", listed)),
            "bridge-voice",
        ),
        ("exit 7", Some(("200 OK", listed)), "bridge-voice"),
        (
            r#"printf '%s\n' '{"voice":"unlisted-voice"}'"#,
            Some(("200 OK", br#"{"voices":[]}"#.as_slice())),
            "default",
        ),
        (r#"printf '%s\n' '{"voice":"default"}'"#, None, "default"),
    ] {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let atm = seat_cli(
            dir.path(),
            &format!("[ \"$*\" = 'seat show helper --json' ]\n{script}"),
        );
        fs::write(
            &settings,
            format!(
                "[speak]\nurl = 'http://{}'\nvoice = 'bridge-voice'\n",
                server.local_addr().unwrap()
            ),
        )
        .unwrap();
        let config = speak::SpeakConfig::load(&settings).unwrap().unwrap();
        let speech = speak::CallSpeech::new(Some(Arc::new(config)), &atm, &owner_route());
        expect_checked_voice(&server, &speech, health, expected).await;
    }
}

#[tokio::test]
async fn guest_route_looks_up_its_own_agent_and_rereads_voice_for_the_next_call() {
    let _guard = PROCESS_TEST_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let route = Config::parse_at(
        &dir.path().join("bridge.toml"),
        r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "atm"
[people]
300 = "friend"
[agents]
friend = "reviewer"
"#,
    )
    .unwrap()
    .route("300")
    .unwrap();
    assert!(route.guest);
    let atm = seat_cli(
        dir.path(),
        r#"
[ "$*" = 'seat show reviewer --json' ]
printf '%s\n' "$*" >> "${0%/*}/seat-reads"
exec /bin/cat "${0%/*}/seat-view"
"#,
    );
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let settings = dir.path().join("atm-config.toml");
    fs::write(
        &settings,
        format!("[speak]\nurl = 'http://{}'\n", server.local_addr().unwrap()),
    )
    .unwrap();
    let config = Arc::new(speak::SpeakConfig::load(&settings).unwrap().unwrap());
    let health = Some(("200 OK", br#"{"voices":["voice-1","voice-2"]}"#.as_slice()));
    for voice in ["voice-1", "voice-2"] {
        fs::write(
            dir.path().join("seat-view"),
            format!("{{\"voice\":\"{voice}\"}}\n"),
        )
        .unwrap();
        let speech = speak::CallSpeech::new(Some(config.clone()), &atm, &route);
        expect_checked_voice(&server, &speech, health, voice).await;
    }
    assert_eq!(
        fs::read_to_string(dir.path().join("seat-reads")).unwrap(),
        "seat show reviewer --json\n".repeat(2)
    );
}

#[tokio::test]
async fn caller_utterance_to_agent_reply_and_spoken_audio_through_the_sdk() {
    let _guard = PROCESS_TEST_LOCK.lock().await;
    timeout(Duration::from_secs(15), async {
        let fixture = CallFixture::new().await.unwrap();
        let client = fixture.client();
        client.set_relay_transport_provider(Arc::new(RelayPair::new()));
        let backend = WacoreVoipMediaBackend::new(Arc::new(TokioRuntime), Arc::downgrade(client));
        let (bridge, phone) =
            tokio::join!(open(&backend, 0, CALL_AUDIO), open(&backend, 1, CALL_AUDIO));

        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let settings = tempfile::NamedTempFile::new().unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        std::fs::write(
            settings.path(),
            format!("[transcribe]\nurl = '{base}'\n[speak]\nurl = '{base}'\nvoice = 'test-voice'\nvoices = ['another-voice']\n"),
        )
        .unwrap();
        let transcribe = Arc::new(TranscribeConfig::load(settings.path()).unwrap().unwrap());
        let config = speak::SpeakConfig::load(settings.path()).unwrap().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let atm = seat_cli(dir.path(), r#"[ "$*" = 'seat show helper --json' ]; printf '{}\n'"#);
        let route = owner_route();
        let speech = Arc::new(speak::CallSpeech::new(Some(Arc::new(config)), &atm, &route));
        let check_voice = speech.clone();
        let stub = async {
            fake_service(&server, |header, body| {
                assert!(header.starts_with("GET /health HTTP/") && body.is_empty());
                ("200 OK", "application/json", br#"{"status":"ok","voices":["test-voice"],"models":{"english":true}}"#.to_vec())
            }).await;
            fake_service(&server, |header, body| {
                assert!(header.starts_with("POST /v1/audio/transcriptions HTTP/"));
                assert!(
                    body.windows(b"filename=\"voice.wav\"".len())
                        .any(|w| w == b"filename=\"voice.wav\"")
                );
                let riff = body.windows(4).position(|w| w == b"RIFF").unwrap();
                let wav = &body[riff..];
                assert_eq!(&wav[24..28], &16_000u32.to_le_bytes());
                let bytes = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
                assert!(
                    (10_000..35_000).contains(&bytes),
                    "unexpected utterance length: {bytes}"
                );
                assert!(
                    wav[44..44 + bytes]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .any(|&s| i16::from_le_bytes(s).unsigned_abs() > 3000)
                );
                ("200 OK", "text/plain", b"  synthetic words\n".to_vec())
            })
            .await;
            fake_service(&server, |header, body| {
                assert!(header.starts_with("POST /v1/audio/speech HTTP/"));
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(body).unwrap(),
                    serde_json::json!({
                        "input": "reply from agent", "voice": "test-voice", "response_format": "ogg",
                    })
                );
                ("200 OK", "audio/ogg", speak::test_ogg(1000., 19))
            })
            .await;
            fake_service(&server, |header, body| {
                assert!(header.starts_with("POST /v1/audio/speech HTTP/"));
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(body).unwrap()["input"],
                    "next reply"
                );
                (
                    "400 Bad Request",
                    "application/json",
                    br#"{"detail":"synthetic error"}"#.to_vec(),
                )
            })
            .await;
        };
        let replies = Replies::default();
        let (active, rx) = replies.open(route.clone());
        let (agent, mut agent_rx) = mpsc::unbounded_channel();
        let id = MessageId::parse("m1").unwrap();
        let (samples, mut sample_rx) = mpsc::unbounded_channel();
        let media = tokio::spawn(turns::run(
            bridge.mic.clone(),
            bridge.speaker.clone(),
            rx,
            move |wav: Vec<u8>| {
                let transcribe = transcribe.clone();
                async move { transcribe_call(Some(&transcribe), &wav).await }
            },
            move |transcript| {
                let agent = agent.clone();
                async move {
                    relay_utterance(transcript, async |text| {
                        agent.send(text).unwrap();
                        Ok(id)
                    })
                    .await
                }
            },
            move |text: String| {
                let speech = speech.clone();
                async move { speech.synthesize(&text).await }
            },
            timing::Reporter {
                samples: Some(samples),
                ..timing::Reporter::default()
            },
        ));
        let caller = async {
            let start = Instant::now();
            for i in 0..70 {
                sleep_until(start + MIC_FRAME * i).await;
                let frame = if (14..22).contains(&i) {
                    tone_frame(410., 6500., (i - 14) as usize, 8)
                } else {
                    beep_frame(None)
                };
                let _ = phone.mic.try_send(frame);
            }
        };
        let reply = async {
            assert_eq!(
                agent_rx.recv().await.as_deref(),
                Some("[call] synthetic words")
            );
            assert!(replies.try_speak(&route, "reply from agent", [id]).await);
            assert!(!replies.try_speak(&route, "next reply", []).await);
            let sample = sample_rx.try_recv().unwrap();
            let speech = sample.reply.unwrap();
            assert!(sample.detected > sample.speech_end);
            let requested = sample.requested.unwrap();
            assert!(requested < sample.detected, "Whisper should start on the preview");
            assert!(requested <= sample.transcript.unwrap());
            assert!(speech.received >= sample.detected.max(sample.transcript.unwrap()));
            assert!(speech.received <= speech.ready.unwrap());
            assert!(speech.ready.unwrap() <= speech.played.unwrap());
            assert!(sample_rx.try_recv().is_err());
        };
        let detect = async {
            let start = Instant::now();
            let mut matched = 0;
            let mut low = 0;
            let energy_at = |pcm: &[i16], hz: f32| {
                let (x, y) = pcm
                    .iter()
                    .enumerate()
                    .fold((0_f32, 0_f32), |(x, y), (i, &s)| {
                        let phi = std::f32::consts::TAU * i as f32 * hz / 16_000.;
                        (x + s as f32 * phi.sin(), y + s as f32 * phi.cos())
                    });
                x.hypot(y) / PLAYOUT_SAMPLES as f32
            };
            let _ = timeout(MIC_FRAME * 70, async {
                while let Ok(pcm) = phone.speaker.recv().await {
                    if start.elapsed() < Duration::from_secs(1) {
                        continue;
                    }
                    // Identify the fake server's frequency in real peer playout, not
                    // merely bytes queued to the bridge's mic.
                    if energy_at(&pcm, 1000.) > 2000. {
                        matched += 1;
                    }
                    if energy_at(&pcm, 260.) > 900. {
                        assert!(
                            matched > 0,
                            "failure tone reached the caller before the first reply"
                        );
                        low += 1;
                    }
                }
            })
            .await;
            assert!(
                matched >= 8,
                "only {matched} detectable reply frames reached the caller"
            );
            assert!(
                low >= 2,
                "only {low} detectable failure-tone frames reached the caller"
            );
        };
        tokio::join!(check_voice.prepare(), stub, caller, reply, detect);
        for endpoint in [&bridge, &phone] {
            let stats = endpoint.session.stats();
            assert!(
                stats.rtp_received > 50 && stats.foreign_frames_decoded > 50,
                "{stats:?}"
            );
            assert_eq!(stats.srtp_unprotect_failed, 0);
            assert_eq!(stats.sframe_decrypt_failed, 0);
        }
        drop(active);
        media.abort();
        let _ = media.await;
        drop((bridge, phone));
        fixture.shutdown().await.unwrap();
    })
    .await
    .expect("turn-based SDK loopback timed out");
}

#[tokio::test]
async fn opus_mic_to_remote_playout_and_capture() {
    round_trip(CALL_AUDIO).await;
}

#[tokio::test]
async fn mlow_mic_to_remote_playout_and_capture() {
    round_trip(AudioFormat::MLOW_16KHZ_60MS).await;
}

const SPARSE_PACKETS: u32 = 83;
const ACTIVE_PACKETS: u32 = 39;

// The pinned SDK encoder cannot emit the phone's 10 ms MLOW operating point. Model it at
// the SRTP seam with the active 10 ms TOC from its decoder regression and its SID marker.
// Compare against real Opus packets on the same sparse clock, not a replay of either live stream.
async fn sparse_peer(format: AudioFormat) -> (Capture, MediaStats) {
    const OFF_POINT: &[u8] = &[0x40, 0xaa, 0xbb, 0xcc];
    const SID: &[u8] = &[0x90];
    const STEP: Duration = Duration::from_millis(120);
    let fixture = CallFixture::new().await.unwrap();
    let client = fixture.client();
    let relay = RelayPair::new();
    let peer = relay.0[1].transport.clone();
    client.set_relay_transport_provider(Arc::new(relay));
    let backend = WacoreVoipMediaBackend::new(Arc::new(TokioRuntime), Arc::downgrade(client));
    let endpoint = open(&backend, 0, format).await;
    let mut srtp = MediaPipeline::new(&MediaPipelineParams {
        call_key: &TEST_CALL_KEY,
        self_lid: IDS[1],
        peer_lid: IDS[0],
        ssrc: 2,
        samples_per_packet: 2 * format.rtp_timestamp_step,
        warp_mi_tag_len: 4,
    })
    .unwrap();
    assert!(srtp.set_audio_payload_type(format.rtp_payload_type));
    let (captured, ()) = tokio::join!(capture(&endpoint.speaker), async {
        let mut opus = WaOpusEncoder::new().unwrap();
        let tone = beep_frame(Some((880., 0)));
        let silence = beep_frame(None);
        let start = tokio::time::Instant::now();
        for i in 0..SPARSE_PACKETS {
            tokio::time::sleep_until(start + STEP * i).await;
            let active = i < ACTIVE_PACKETS;
            let packet = if format == CALL_AUDIO {
                let payload = opus.encode(if active { &tone } else { &silence }).unwrap();
                srtp.protect_audio(&payload)
            } else {
                srtp.protect_audio(if active { OFF_POINT } else { SID })
            };
            peer.send(Bytes::from(packet)).await.unwrap();
        }
    });
    let stats = endpoint.session.stats();
    let (peak, rms) = captured.levels();
    eprintln!(
        "Sparse {:?}: rtp={} decoded={} foreign_decoded={} off_point={} sid={} capture={}/{CAPTURE_FRAMES} peak={peak} rms={rms:.2}",
        format.codec,
        stats.rtp_received,
        stats.audio_frames_decoded,
        stats.foreign_frames_decoded,
        stats.mlow_off_point_dropped,
        stats.mlow_inactive_or_sid,
        captured.received
    );
    assert_eq!(stats.rtp_received, SPARSE_PACKETS);
    assert_eq!(stats.srtp_unprotect_failed, 0);
    assert_eq!(stats.sframe_decrypt_failed, 0);
    assert_eq!(stats.codec_switches, 0);
    assert!(
        captured.received >= CAPTURE_FRAMES * 9 / 10,
        "playout starved"
    );
    assert_eq!(captured.wrong_size, 0);
    drop(endpoint);
    fixture.shutdown().await.unwrap();
    (captured, stats)
}

#[tokio::test]
async fn sparse_off_point_mlow_is_silent_but_opus_reaches_capture() {
    let (mlow, opus) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(
            sparse_peer(AudioFormat::MLOW_16KHZ_60MS),
            sparse_peer(CALL_AUDIO)
        )
    })
    .await
    .expect("synthetic sparse media loopback timed out");
    let (captured, stats) = mlow;
    assert_eq!(stats.mlow_off_point_dropped, ACTIVE_PACKETS);
    assert_eq!(stats.mlow_inactive_or_sid, SPARSE_PACKETS - ACTIVE_PACKETS);
    assert_eq!(stats.audio_frames_decoded, 0);
    assert_eq!(captured.nonzero, 0);
    assert_eq!(captured.levels(), (0, 0.));

    let (captured, stats) = opus;
    assert!(stats.foreign_frames_decoded >= ACTIVE_PACKETS);
    let (peak, rms) = captured.levels();
    assert!(captured.nonzero > 0 && peak > 1000 && rms > 10.);
}
