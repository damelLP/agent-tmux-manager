//! Scripted caller and playout recorder for the in-process Opus/SRTP loopback.

use std::{
    env,
    future::Future,
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::Result;
use tokio::{
    sync::oneshot,
    time::{MissedTickBehavior, interval, sleep},
};
use whatsapp_rust::voip::audio::{WA_FRAME_SAMPLES, WA_SAMPLE_RATE};

use super::*;
use crate::call::wav;

// Fixture provenance (no microphone or real voice):
// espeak-ng -v en-us -s 145 -w utterance.wav 'Please read the next page.'
// ffmpeg -i utterance.wav -ac 1 -ar 16000 -t 1.8 -f s16le utterance.pcm
// eSpeak NG 1.52.0; 1.80 s trims trailing silence to a whole number of mic frames.
const UTTERANCE: &[u8] = include_bytes!("utterance.pcm");
const WORDS: &str = "please read the next page";
const REPLY: &str = "I'll read the next page. It describes how to plant seeds in spring and explains why giving each seed a little room makes it easier for the new roots to grow.";
const AUDIBLE_PEAK: u16 = 400; // Benchmark detector, not a production VAD or trimming rule.
const STAGES: [&str; 17] = [
    "Whisper request starts (speculative on preview)",
    "VAD confirms speech end",
    "Transcript back (may precede VAD confirmation)",
    "Agent reply received",
    "First speech audio ready",
    "First frame handed to SDK",
    "First audible peer frame",
    "Whisper request to transcript (interval)",
    "Whisper work before VAD confirmation (overlap)",
    "Agent reply to first audio ready (interval)",
    "Agent reply to first audible peer audio (interval)",
    "SDK handoff to audible peer (interval)",
    "Decoded PCM before first nonzero sample (interval)",
    "Decoded PCM below peer detector (interval)",
    "SDK to audible less decoded quiet (estimate)",
    "Agent wait (interval)",
    "First audible peer frame minus agent wait",
];

#[derive(Default)]
struct Run {
    turns: Vec<[Duration; STAGES.len()]>,
    playout: Vec<i16>,
}

impl Run {
    fn print_medians(&self) {
        // Write directly to stdout so `cargo test -- --ignored scripted_call`
        // shows the table without requiring --nocapture (which also prints each log line).
        let mut out = std::io::stdout().lock();
        writeln!(
            out,
            "\nScripted Opus call: {} turns, ms since fixture speech end unless noted",
            self.turns.len()
        )
        .unwrap();
        writeln!(out, "{:<50} {:>10}", "Milestone", "Median ms").unwrap();
        for (i, stage) in STAGES.iter().enumerate() {
            let mut entries = self.turns.iter().map(|row| row[i]).collect::<Vec<_>>();
            entries.sort_unstable();
            let mid = entries.len() / 2;
            let median = (entries[mid] + entries[(entries.len() - 1) / 2]) / 2;
            writeln!(out, "{stage:<50} {:>10.1}", median.as_secs_f64() * 1000.).unwrap();
        }
    }
}

fn pcm_onset(pcm: &[i16], threshold: u16) -> Duration {
    let offset = pcm
        .iter()
        .take_while(|s| s.unsigned_abs() <= threshold)
        .count();
    Duration::from_secs_f64(offset as f64 / f64::from(WA_SAMPLE_RATE))
}

async fn scripted<H, S>(
    count: usize,
    delay: Duration,
    recognize: impl Fn(Vec<u8>) -> H + Send + 'static,
    render: impl Fn(String) -> S + Send + 'static,
) -> Run
where
    H: Future<Output = Result<String>> + Send + 'static,
    S: Future<Output = Result<Vec<i16>>> + Send + 'static,
{
    let fixture = CallFixture::new().await.unwrap();
    let client = fixture.client();
    client.set_relay_transport_provider(Arc::new(RelayPair::new()));
    let backend = WacoreVoipMediaBackend::new(Arc::new(TokioRuntime), Arc::downgrade(client));
    let (bridge, phone) = timeout(Duration::from_secs(20), async {
        tokio::join!(open(&backend, 0, CALL_AUDIO), open(&backend, 1, CALL_AUDIO))
    })
    .await
    .expect("scripted call never connected");

    let route = owner_route();
    let replies = Replies::default();
    let (active, rx) = replies.open(route.clone());
    let (agent, mut agent_rx) = mpsc::unbounded_channel();
    let (samples, mut sample_rx) = mpsc::unbounded_channel();
    let (onset, mut onset_rx) = mpsc::unbounded_channel();
    let next_id = AtomicU64::new(1);
    let media = tokio::spawn(turns::run(
        bridge.mic.clone(),
        bridge.speaker.clone(),
        rx,
        recognize,
        move |transcript| {
            let agent = agent.clone();
            let id =
                MessageId::parse(&format!("m{}", next_id.fetch_add(1, Ordering::Relaxed))).unwrap();
            async move {
                relay_utterance(transcript, async |text| {
                    agent.send((text, id)).unwrap();
                    Ok(id)
                })
                .await
            }
        },
        move |text| {
            let (rendered, onset) = (render(text), onset.clone());
            async move {
                let pcm = rendered.await?;
                onset
                    .send((pcm_onset(&pcm, 0), pcm_onset(&pcm, AUDIBLE_PEAK)))
                    .unwrap();
                Ok(pcm)
            }
        },
        timing::Reporter {
            samples: Some(samples),
        },
    ));

    let pcm: Vec<i16> = UTTERANCE
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(i16::from_le_bytes)
        .collect();
    let (speech, tail) = pcm.as_chunks::<WA_FRAME_SAMPLES>();
    assert!(tail.is_empty());
    let silence = [0; WA_FRAME_SAMPLES];
    let mut run = Run::default();
    for _ in 0..count {
        let (finished, end) = oneshot::channel();
        let feed = async {
            let mut clock = interval(MIC_FRAME);
            clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
            for frame in std::iter::repeat_n(&silence, 5).chain(speech) {
                clock.tick().await;
                phone
                    .mic
                    .try_send(frame.to_vec())
                    .expect("scripted mic dropped a frame");
            }
            // End of the last frame's slot, not the time it entered the mic queue.
            clock.tick().await;
            finished.send(Instant::now()).unwrap();
            loop {
                let _ = phone.mic.try_send(silence.to_vec());
                clock.tick().await;
            }
        };
        let answer = async {
            let (text, id) = timeout(Duration::from_secs(35), agent_rx.recv())
                .await
                .expect("no transcript reached the fake agent")
                .unwrap();
            let delivered = Instant::now();
            let normalized = text
                .strip_prefix("[call] ")
                .unwrap()
                .trim_end_matches(['.', '?', '!'])
                .to_ascii_lowercase();
            assert_eq!(normalized, WORDS, "Whisper did not return the full fixture");
            if !delay.is_zero() {
                sleep_until(delivered + delay).await;
            }
            assert!(
                timeout(
                    Duration::from_secs(180),
                    replies.try_speak(&route, REPLY, [id])
                )
                .await
                .expect("scripted reply never finished"),
                "scripted speech failed"
            );
            // Let the tail pass through the peer's jitter buffer before the next utterance.
            sleep(MIC_FRAME * 5).await;
            delivered
        };
        tokio::pin!(feed, answer);
        let mut frames = Vec::new();
        let delivered = loop {
            tokio::select! {
                _ = &mut feed => unreachable!("mic feeds silence until the turn ends"),
                delivered = &mut answer => break delivered,
                frame = phone.speaker.recv() => {
                    let frame = frame.expect("peer playout closed");
                    assert_eq!(frame.len(), PLAYOUT_SAMPLES);
                    frames.push((Instant::now(), frame));
                }
            }
        };
        let end = end.await.unwrap();
        let sample = sample_rx
            .try_recv()
            .expect("no timing sample for scripted turn");
        let reply = sample
            .reply
            .expect("timing sample did not match scripted reply");
        let played = reply.played.expect("no speech frame handed to SDK");
        // Detect peer speech after the bridge has actually handed off this reply.
        // Ignore sub-audible codec noise instead of accepting any nonzero sample.
        let peer = frames
            .iter()
            .find(|(at, pcm)| *at >= played && pcm.iter().any(|s| s.unsigned_abs() > AUDIBLE_PEAK))
            .expect("scripted reply never reached peer playout")
            .0;
        let wait = reply.received - delivered;
        let handoff_to_peer = peer - played;
        let (digital_silence, decoded_quiet) = onset_rx
            .try_recv()
            .expect("no decoded speech onset for scripted turn");
        while onset_rx.try_recv().is_ok() {} // Ignore later chunks; time the first decoded reply audio only.
        let requested = sample.requested.unwrap();
        let transcript = sample.transcript.unwrap();
        let ready = reply.ready.unwrap();
        run.turns.push([
            requested - end,
            sample.detected - end,
            transcript - end,
            reply.received - end,
            ready - end,
            played - end,
            peer - end,
            transcript - requested,
            sample
                .detected
                .min(transcript)
                .saturating_duration_since(requested),
            ready - reply.received,
            peer - reply.received,
            handoff_to_peer,
            digital_silence,
            decoded_quiet,
            handoff_to_peer.saturating_sub(decoded_quiet),
            wait,
            (peer - end).saturating_sub(wait),
        ]);
        run.playout
            .extend(frames.into_iter().flat_map(|(_, pcm)| pcm));
        assert!(sample_rx.try_recv().is_err(), "duplicate scripted turn");
    }
    drop(active);
    media.abort();
    let _ = media.await;
    drop((bridge, phone));
    fixture.shutdown().await.unwrap();
    run
}

#[tokio::test]
async fn recorded_call_with_fake_services() {
    let delay = Duration::from_millis(40);
    let run = scripted(
        1,
        delay,
        |wav| async move {
            assert_eq!(&wav[..4], b"RIFF");
            assert!(wav.len() > 48000, "did not record the fixture");
            Ok(WORDS.into())
        },
        |text| async move {
            let first = "I'll read the next page.";
            assert!(text == first || text == REPLY.strip_prefix(first).unwrap().trim_start());
            speak::decode_ogg(&speak::test_ogg(1000., 20))
        },
    )
    .await;
    assert_eq!(run.turns.len(), 1);
    let agent_wait = STAGES
        .iter()
        .position(|stage| *stage == "Agent wait (interval)")
        .unwrap();
    assert!(run.turns[0][agent_wait] >= delay);
    assert!(!run.playout.is_empty());
}

#[tokio::test]
#[ignore = "requires the Whisper and speech server URLs; uses no WhatsApp account or ATM config"]
async fn scripted_call() {
    let whisper_url = env::var("ATM_WA_WHISPER_URL").expect("set ATM_WA_WHISPER_URL");
    let speech_url = env::var("ATM_WA_SPEECH_URL").expect("set ATM_WA_SPEECH_URL");
    let delay = Duration::from_millis(env::var("ATM_WA_AGENT_DELAY_MS").map_or(0, |value| {
        value
            .parse()
            .expect("ATM_WA_AGENT_DELAY_MS must be milliseconds")
    }));
    let voice = env::var("ATM_WA_SPEECH_VOICE").unwrap_or_else(|_| "default".into());
    let mut transcribe = toml::Table::from_iter([
        ("url".into(), whisper_url.into()),
        ("language".into(), "en".into()),
    ]);
    if let Ok(model) = env::var("ATM_WA_WHISPER_MODEL") {
        transcribe.insert("model".into(), model.into());
    }
    let speak_table = toml::Table::from_iter([
        ("url".into(), speech_url.into()),
        ("voice".into(), voice.clone().into()),
    ]);
    let settings = toml::Table::from_iter([
        ("transcribe".into(), transcribe.into()),
        ("speak".into(), speak_table.into()),
    ]);
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(toml::to_string(&settings).unwrap().as_bytes())
        .unwrap();
    let transcribe = Arc::new(TranscribeConfig::load(file.path()).unwrap().unwrap());
    let speech = Arc::new(speak::SpeakConfig::load(file.path()).unwrap().unwrap());
    if voice != "default" {
        assert!(
            speak::listed_voices(&speech)
                .await
                .unwrap()
                .contains(&voice),
            "requested voice is not listed by speech server /health"
        );
    }
    let run = scripted(
        10,
        delay,
        move |wav| {
            let transcribe = transcribe.clone();
            async move { transcribe_call(Some(&transcribe), &wav).await }
        },
        move |text: String| {
            let (speech, voice) = (speech.clone(), voice.clone());
            async move { speak::synthesize(&speech, &voice, &text).await }
        },
    )
    .await;
    run.print_medians();
    if let Some(path) = env::var_os("ATM_WA_PLAYOUT_WAV").map(PathBuf::from) {
        fs::write(path, wav(&run.playout)).expect("write scripted playout WAV");
    }
}
