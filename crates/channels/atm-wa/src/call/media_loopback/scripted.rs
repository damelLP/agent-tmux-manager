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
use crate::call::{PLAYOUT_FRAME, wav};

// Fixture provenance (no microphone or real voice):
// espeak-ng -v en-us -s 145 -w utterance.wav 'Please read the next page.'
// ffmpeg -i utterance.wav -ac 1 -ar 16000 -t 1.8 -f s16le utterance.pcm
// eSpeak NG 1.52.0; 1.80 s trims trailing silence to a whole number of mic frames.
const UTTERANCE: &[u8] = include_bytes!("utterance.pcm");
const WORDS: &str = "please read the next page";
const REPLY: &str = "I'll read the next page. It explains how to plant seeds in spring and give the roots enough room. Start with a pot that drains well, then water the soil gently. I can repeat those steps if you'd like.";
const AUDIBLE_PEAK: u16 = 400; // Benchmark detector, not a production VAD or trimming rule.
const MIN_PAUSE: Duration = Duration::from_millis(100);
const JOIN_EDGE_SKEW: Duration = Duration::from_millis(40); // Two peer frames.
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
    gaps: Vec<GapStats>,
    playout: Vec<i16>,
}

fn median(mut values: Vec<Duration>) -> f64 {
    values.sort_unstable();
    let len = values.len();
    ((values[len / 2] + values[(len - 1) / 2]) / 2).as_secs_f64() * 1000.
}

fn join_median(values: impl Iterator<Item = Option<Duration>>) -> String {
    let values: Vec<_> = values.flatten().collect();
    let count = values.len();
    if count == 0 {
        "-".into()
    } else {
        format!("{:.1} (n={count})", median(values))
    }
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
            let ms = median(self.turns.iter().map(|row| row[i]).collect());
            writeln!(out, "{stage:<50} {ms:>10.1}").unwrap();
        }
        writeln!(
            out,
            "\nPeer silence in ms (20 ms playout frames, peak > {AUDIBLE_PEAK})"
        )
        .unwrap();
        writeln!(
            out,
            "Turn  First    Last     Wait+joins  Wait+pauses  Join gaps     All pauses >=100 ms"
        )
        .unwrap();
        let ms = |d: Duration| d.as_secs_f64() * 1000.;
        for (i, stats) in self.gaps.iter().enumerate() {
            let [first, last, pauses] = [stats.first, stats.last, stats.with_pauses()].map(ms);
            let joins = stats
                .with_joins()
                .map_or("-".into(), |d| format!("{:.1}", ms(d)));
            let per_join = stats
                .joins
                .iter()
                .map(|gap| gap.map_or("-".into(), |d| d.as_millis().to_string()))
                .collect::<Vec<_>>()
                .join(", ");
            let all_pauses: Vec<_> = stats.pauses.iter().map(Duration::as_millis).collect();
            writeln!(out, "{:>4}  {first:>6.1}  {last:>6.1}  {joins:>13}  {pauses:>11.1}  [{per_join}]  {all_pauses:?}", i + 1).unwrap();
        }
        let med = |get: fn(&GapStats) -> Duration| median(self.gaps.iter().map(get).collect());
        let (first, last, pauses) = (
            med(|s| s.first),
            med(|s| s.last),
            med(GapStats::with_pauses),
        );
        let joins = join_median(self.gaps.iter().map(GapStats::with_joins));
        let per_join = (0..self.gaps[0].joins.len())
            .map(|i| join_median(self.gaps.iter().map(|s| s.joins[i])))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(
            out,
            " med  {first:>6.1}  {last:>6.1}  {joins:>13}  {pauses:>11.1}  [{per_join}]"
        )
        .unwrap();
        writeln!(
            out,
            "A dash means a join could not be distinguished from nearby pauses."
        )
        .unwrap();
    }
}

struct GapStats {
    first: Duration,
    last: Duration,
    joins: Vec<Option<Duration>>,
    pauses: Vec<Duration>,
}

impl GapStats {
    fn with_joins(&self) -> Option<Duration> {
        self.joins
            .iter()
            .copied()
            .sum::<Option<Duration>>()
            .map(|sum| self.first + sum)
    }

    fn with_pauses(&self) -> Duration {
        self.first + self.pauses.iter().sum::<Duration>()
    }
}

fn audible(sample: &i16) -> bool {
    sample.unsigned_abs() > AUDIBLE_PEAK
}

fn pcm_time(samples: usize) -> Duration {
    Duration::from_secs_f64(samples as f64 / f64::from(WA_SAMPLE_RATE))
}

fn peer_gaps(frames: &[(Instant, Vec<i16>)], pieces: &[timing::Piece], start: Instant) -> GapStats {
    let active: Vec<_> = frames
        .iter()
        .enumerate()
        .filter(|(_, (at, pcm))| *at >= pieces[0].handed_off && pcm.iter().any(audible))
        .map(|(i, _)| i)
        .collect();
    let first = frames[*active.first().expect("no speech at the peer")].0;
    let last = frames[*active.last().unwrap()].0;
    let edges: Vec<_> = pieces
        .iter()
        .map(|piece| {
            // Align frame starts, not a sample inside one frame to the start of another.
            let voiced = |frame: &[i16]| frame.iter().any(audible);
            let mut chunks = piece.pcm.chunks(PLAYOUT_SAMPLES);
            let head = chunks.clone().position(voiced)?;
            let tail = chunks.rposition(voiced)?;
            let at = |index| piece.handed_off + pcm_time(index * PLAYOUT_SAMPLES);
            Some((at(head), at(tail)))
        })
        .collect();
    // Count silence from peer samples, not the projected edges. Distortion can
    // move the anchor by a frame or two, so check all pairs the projection allows.
    let mut previous = None;
    let gap = |before: usize, after: usize| pcm_time((after - before - 1) * PLAYOUT_SAMPLES);
    let joins = edges
        .windows(2)
        .map(|pair| {
            let (origin, _) = edges[0]?;
            let (_, tail) = pair[0]?;
            let (head, _) = pair[1]?;
            let tail = first + tail.duration_since(origin);
            let head = first + head.duration_since(origin);
            let distance = |seen: Instant, expected: Instant| {
                seen.duration_since(expected)
                    .max(expected.duration_since(seen))
            };
            let compatible = |pair: &[usize]| {
                distance(frames[pair[0]].0, tail) <= JOIN_EDGE_SKEW
                    && distance(frames[pair[1]].0, head) <= JOIN_EDGE_SKEW
            };
            let split =
                active.partition_point(|&i| frames[i].0 < tail + head.duration_since(tail) / 2);
            let center = active.get(split.checked_sub(1)?..=split)?;
            if previous.is_some_and(|i| split <= i) || !compatible(center) {
                return None;
            }
            let length = gap(center[0], center[1]);
            if active
                .windows(2)
                .any(|pair| compatible(pair) && gap(pair[0], pair[1]) != length)
            {
                return None; // Another compatible pair gives a different duration.
            }
            previous = Some(split);
            Some(length)
        })
        .collect();
    let pauses = active
        .windows(2)
        .map(|pair| gap(pair[0], pair[1]))
        .filter(|&d| d >= MIN_PAUSE)
        .collect();
    GapStats {
        first: first - start,
        last: last + PLAYOUT_FRAME - start,
        joins,
        pauses,
    }
}

fn pcm_onset(pcm: &[i16], threshold: u16) -> Duration {
    let offset = pcm
        .iter()
        .take_while(|s| s.unsigned_abs() <= threshold)
        .count();
    pcm_time(offset)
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
    let (pieces, mut piece_rx) = mpsc::unbounded_channel();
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
        render,
        timing::Reporter {
            samples: Some(samples),
            pieces: Some(pieces),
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
        let pieces: Vec<_> = std::iter::from_fn(|| piece_rx.try_recv().ok()).collect();
        let first_pcm = &pieces
            .first()
            .expect("no playback reference for scripted turn")
            .pcm;
        let stats = peer_gaps(&frames, &pieces, end);
        let peer = end + stats.first;
        let wait = reply.received - delivered;
        let handoff_to_peer = peer - played;
        let digital_silence = pcm_onset(first_pcm, 0);
        let decoded_quiet = pcm_onset(first_pcm, AUDIBLE_PEAK);
        run.gaps.push(stats);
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

#[test]
fn gap_totals_include_internal_pauses_but_not_the_trailing_recording() {
    let start = Instant::now();
    let voice = |frame| matches!(frame, 0 | 1 | 8 | 9 | 14 | 15);
    let pcm = |frame| vec![if voice(frame) { 1000 } else { 0 }; PLAYOUT_SAMPLES];
    let frames: Vec<_> = (0..20)
        .map(|i| (start + PLAYOUT_FRAME * (i + 4), pcm(i)))
        .collect();
    let piece = |from, to| timing::Piece {
        handed_off: start + PLAYOUT_FRAME * from,
        pcm: (from..to).flat_map(pcm).collect(),
    };
    let stats = peer_gaps(&frames, &[piece(0, 10), piece(10, 16)], start);
    assert_eq!(stats.joins, [Some(Duration::from_millis(80))]);
    assert_eq!(stats.pauses, [Duration::from_millis(120)]);
    assert_eq!(stats.with_joins(), Some(Duration::from_millis(160)));
    assert_eq!(stats.with_pauses(), Duration::from_millis(200));
    assert_eq!(stats.last, Duration::from_millis(400));
}

#[test]
fn tight_join_after_internal_pause_uses_frame_starts() {
    let start = Instant::now();
    let mut opening = vec![0; PLAYOUT_SAMPLES * 9];
    opening[240..320].fill(1000); // 15–20 ms, near the end of the first frame.
    opening[2560..2640].fill(1000); // 160–165 ms, in the last frame of the piece.
    let pieces = [
        timing::Piece {
            handed_off: start,
            pcm: opening.into(),
        },
        timing::Piece {
            handed_off: start + PLAYOUT_FRAME * 9,
            pcm: vec![1000; PLAYOUT_SAMPLES * 3].into(),
        },
    ];
    let mut frames: Vec<_> = pieces
        .iter()
        .flat_map(|piece| piece.pcm.chunks(PLAYOUT_SAMPLES))
        .enumerate()
        .map(|(i, pcm)| (start + PLAYOUT_FRAME * (i as u32 + 4), pcm.to_vec()))
        .collect();
    let stats = peer_gaps(&frames, &pieces, start);
    assert_eq!(stats.joins, [Some(Duration::ZERO)]);
    assert_eq!(stats.pauses, [Duration::from_millis(140)]);
    assert_eq!(stats.with_pauses(), Duration::from_millis(220));
    assert_eq!(stats.last, Duration::from_millis(320));

    // If the decoded tail is not audible at the peer, a projected split must
    // not label the long quiet run as a join. Total silence still counts it.
    frames[8].1.fill(0);
    let stats = peer_gaps(&frames, &pieces, start);
    assert_eq!(stats.joins, [None]);
    assert_eq!(stats.with_joins(), None);
    assert_eq!(stats.with_pauses(), Duration::from_millis(240));
}

#[test]
fn two_compatible_joins_with_different_gaps_are_unknown() {
    let start = Instant::now();
    let pcm = |i| {
        vec![
            match i {
                0 | 1 => 401,
                2 | 8 | 9 | 13 | 14 => 1000,
                _ => 0,
            };
            PLAYOUT_SAMPLES
        ]
    };
    let piece = |from, to| timing::Piece {
        handed_off: start + PLAYOUT_FRAME * from,
        pcm: (from..to).flat_map(pcm).collect(),
    };
    let frames: Vec<_> = (0..15)
        .map(|i| {
            (
                start + PLAYOUT_FRAME * (i + 4),
                if i < 2 {
                    vec![400; PLAYOUT_SAMPLES]
                } else {
                    pcm(i)
                },
            )
        })
        .collect();
    // Losing the first two peaks shifts the projection 40 ms. Both the actual
    // gapless join and a 60 ms internal pause now fit the projected edges.
    let stats = peer_gaps(&frames, &[piece(0, 9), piece(9, 15)], start);
    assert_eq!(stats.joins, [None]);
    assert_eq!(stats.with_pauses(), Duration::from_millis(220));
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
    assert_eq!(run.gaps[0].joins.len(), 1);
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
    // The benchmark already has an explicit voice. Make only the normal speech
    // requests; do not check or change the service configuration here.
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
