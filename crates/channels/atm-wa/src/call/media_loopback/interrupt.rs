//! Exercise barge-in across the pinned SDK, including peer playout fed back as a delayed echo.

use std::collections::VecDeque;
use std::future::pending;

use tokio::{
    sync::oneshot,
    time::{MissedTickBehavior, interval, sleep},
};
use whatsapp_rust::voip::audio::{WA_FRAME_SAMPLES, WA_SAMPLE_RATE};

use super::*;
use crate::call::Interaction;

const FIRST: &str = "Read the next page.";
const REPLY: &str = "Read the next page. There is more after this.";
const INPUT: &[u8] = include_bytes!("utterance.pcm");
const ECHO_ONLY_SLOTS: usize = 14; // 840 ms during playback, long enough to expose a false cut.
const ECHO_DELAY_FRAMES: usize = 3; // Add 60 ms at the peer, on top of the two SDK paths.
const FIRST_HZ: f32 = 980.;
const INTRO: &str = "First caller utterance.";
const BARGE: &str = "Synthetic caller interruption.";

fn sample(hz: f32, i: usize) -> f32 {
    (std::f32::consts::TAU * hz * i as f32 / WA_SAMPLE_RATE as f32).sin()
}

fn first_reply() -> Vec<i16> {
    (0..5 * WA_SAMPLE_RATE as usize)
        .map(|i| {
            ((6000. * sample(FIRST_HZ, i) + 1200. * sample(406., i)) * (0.8 + 0.2 * sample(3., i)))
                as i16
        })
        .collect()
}

fn caller_fixture() -> Vec<i16> {
    // A distinctive 60 ms marker proves capture includes the onset, not only later speech.
    (0..WA_FRAME_SAMPLES)
        .map(|i| (6500. * sample(700., i)) as i16)
        .chain(
            INPUT
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(i16::from_le_bytes),
        )
        .collect()
}

fn contains_onset(wav: &[u8]) -> bool {
    wav.get(44..).is_some_and(|pcm| {
        let pcm: Vec<i16> = pcm
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes)
            .collect();
        pcm.as_chunks::<PLAYOUT_SAMPLES>()
            .0
            .iter()
            .take(8)
            .any(|frame| energy_at(frame, 700.) > 1500.)
    })
}

fn energy_at(pcm: &[i16], hz: f32) -> f32 {
    let (x, y) = pcm.iter().enumerate().fold((0., 0.), |(x, y), (i, &s)| {
        let phase = std::f32::consts::TAU * hz * i as f32 / WA_SAMPLE_RATE as f32;
        let (sin, cos) = phase.sin_cos();
        let s = f32::from(s);
        (x + s * sin, y + s * cos)
    });
    x.hypot(y) / PLAYOUT_SAMPLES as f32
}

struct NotifyDrop(mpsc::UnboundedSender<()>);

impl Drop for NotifyDrop {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

#[tokio::test]
async fn preserves_echo_only_playout_then_cuts_and_hears_the_caller() {
    interrupt(false).await;
}

#[tokio::test]
async fn cuts_filler_on_double_talk_without_marking_a_real_reply_interrupted() {
    interrupt(true).await;
}

async fn interrupt(filler: bool) {
    let fixture = CallFixture::new().await.unwrap();
    let client = fixture.client();
    client.set_relay_transport_provider(Arc::new(RelayPair::new()));
    let backend = WacoreVoipMediaBackend::new(Arc::new(TokioRuntime), Arc::downgrade(client));
    let (bridge, phone) = timeout(Duration::from_secs(20), async {
        tokio::join!(open(&backend, 0, CALL_AUDIO), open(&backend, 1, CALL_AUDIO))
    })
    .await
    .unwrap();
    let route = owner_route();
    let replies = Replies::default();
    let (active, rx) = replies.open(route.clone());
    let (agent, mut messages) = mpsc::unbounded_channel();
    let (cancelled, mut stopped) = mpsc::unbounded_channel();
    let worker = tokio::spawn(turns::run(
        bridge.mic.clone(),
        bridge.speaker.clone(),
        rx,
        move |wav: Vec<u8>| async move {
            if contains_onset(&wav) {
                Ok(BARGE.into())
            } else {
                assert!(filler, "capture lost the caller's onset");
                Ok(INTRO.into())
            }
        },
        move |heard| {
            let agent = agent.clone();
            async move {
                agent.send(heard.unwrap()).unwrap();
                Ok(Some(MessageId::parse("m2").unwrap()))
            }
        },
        move |text: String| {
            let cancelled = cancelled.clone();
            async move {
                if text == FIRST || text == "Mm" {
                    Ok(first_reply())
                } else if matches!(text.as_str(), "Let me see" | "One sec") {
                    Ok(tone_frame(240., 6000., 0, 1))
                } else {
                    let _cancelled = NotifyDrop(cancelled);
                    pending().await
                }
            }
        },
        turns::Options {
            interaction: Interaction {
                barge_in: true,
                call_filler: filler,
            },
            reporter: timing::Reporter::default(),
        },
    ));

    let mut echo = VecDeque::<i16>::new();
    let fixture_pcm = caller_fixture();
    let reply = async {
        if filler {
            pending().await
        } else {
            replies.try_speak(&route, REPLY, []).await
        }
    };
    tokio::pin!(reply);
    let mut tick = interval(MIC_FRAME);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut sounded = None;
    let mut began = None;
    let mut slots = 0;
    let mut sent = 0;
    let mut consumed = false;
    let mut echo_peak = 0;
    let mut initial_frames = if filler { 8 } else { 0 };
    let mut heard_intro = false;
    let received = timeout(Duration::from_secs(8), async {
        loop {
            tokio::select! {
                result = &mut reply, if !consumed => {
                    assert!(result, "intentional cut must not request text fallback");
                    assert!(began.is_some(), "the bridge interrupted itself on echo alone");
                    consumed = true;
                }
                pcm = phone.speaker.recv() => {
                    let pcm = pcm.unwrap();
                    if energy_at(&pcm, FIRST_HZ) > 1000. {
                        sounded = Some(Instant::now());
                    }
                    echo.extend(pcm.iter().map(|s| s / 3));
                    let overflow = echo.len().saturating_sub(12 * PLAYOUT_SAMPLES);
                    echo.drain(..overflow);
                }
                _ = tick.tick() => {
                    if sounded.is_some() {
                        slots += 1;
                    }
                    let take = echo.len().saturating_sub(ECHO_DELAY_FRAMES * PLAYOUT_SAMPLES).min(WA_FRAME_SAMPLES);
                    let mut frame: Vec<i16> = echo.drain(..take).collect();
                    frame.resize(WA_FRAME_SAMPLES, 0);
                    if initial_frames != 0 {
                        frame = tone_frame(410., 6000., 8 - initial_frames, 8);
                        initial_frames -= 1;
                    } else if slots > ECHO_ONLY_SLOTS && sent < fixture_pcm.len() {
                        if began.is_none() {
                            let now = Instant::now();
                            assert!(sounded.is_some_and(|last| now - last < 2 * MIC_FRAME));
                            began = Some(now);
                        }
                        for (out, voice) in frame.iter_mut().zip(&fixture_pcm[sent..]) {
                            *out = out.saturating_add(*voice);
                        }
                        sent += WA_FRAME_SAMPLES;
                    } else if began.is_none() {
                        echo_peak = echo_peak.max(frame.iter().map(|s| s.unsigned_abs()).max().unwrap());
                    }
                    phone.mic.try_send(frame).expect("scripted mic dropped a frame");
                }
                message = messages.recv() => {
                    let message = message.unwrap();
                    if filler && !heard_intro {
                        assert_eq!(message, INTRO);
                        heard_intro = true;
                    } else {
                        break message;
                    }
                },
            }
        }
    }).await.expect("barge-in did not relay an utterance");
    if filler {
        assert_eq!(received, format!("[Continues call message m2.] {BARGE}"));
    } else {
        assert!(consumed, "cut reply did not get a consumed acknowledgement");
        assert!(
            stopped.try_recv().is_ok(),
            "cut did not cancel next-chunk prefetch"
        );
        assert_eq!(
            received,
            format!("[Caller interrupted the spoken reply.] {BARGE}")
        );
    }
    assert!(
        echo_peak > 1000,
        "did not feed back appreciable speaker audio"
    );
    let stop =
        (sounded.unwrap() + Duration::from_millis(20)).saturating_duration_since(began.unwrap());
    assert!(
        stop <= Duration::from_millis(300),
        "peer played reply for {stop:?} after caller onset"
    );
    println!("SDK loopback audible cutoff after caller onset, filler={filler}: {stop:?}");
    drop(active);
    worker.abort();
    let _ = worker.await;
    drop((bridge, phone));
    fixture.shutdown().await.unwrap();
}

#[tokio::test]
async fn reports_filler_and_real_reply_onsets_separately_at_the_peer() {
    let fixture = CallFixture::new().await.unwrap();
    let client = fixture.client();
    client.set_relay_transport_provider(Arc::new(RelayPair::new()));
    let backend = WacoreVoipMediaBackend::new(Arc::new(TokioRuntime), Arc::downgrade(client));
    let (bridge, phone) = timeout(Duration::from_secs(20), async {
        tokio::join!(open(&backend, 0, CALL_AUDIO), open(&backend, 1, CALL_AUDIO))
    })
    .await
    .unwrap();
    let route = owner_route();
    let replies = Replies::default();
    let (active, rx) = replies.open(route.clone());
    let (agent, mut messages) = mpsc::unbounded_channel();
    let id = MessageId::parse("m1").unwrap();
    let worker = tokio::spawn(turns::run(
        bridge.mic.clone(),
        bridge.speaker.clone(),
        rx,
        |_: Vec<u8>| async {
            sleep(Duration::from_millis(400)).await;
            Ok(INTRO.into())
        },
        move |heard: anyhow::Result<String>| {
            let agent = agent.clone();
            async move {
                assert_eq!(heard.unwrap(), INTRO);
                agent.send(Instant::now()).unwrap();
                Ok(Some(id))
            }
        },
        |text: String| async move {
            let frequency = if matches!(text.as_str(), "Mm" | "Let me see" | "One sec") {
                1200.
            } else {
                sleep(Duration::from_millis(1100)).await;
                500.
            };
            Ok((0..5)
                .flat_map(|i| tone_frame(frequency, 6000., i, 5))
                .collect())
        },
        turns::Options {
            interaction: Interaction {
                barge_in: true,
                call_filler: true,
            },
            reporter: timing::Reporter::default(),
        },
    ));
    let (ended, end) = oneshot::channel();
    let peer_mic = phone.mic.clone();
    let feed = async move {
        let pcm: Vec<_> = INPUT
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes)
            .collect();
        let silence = [0; WA_FRAME_SAMPLES];
        let mut tick = interval(MIC_FRAME);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let (speech, tail) = pcm.as_chunks::<WA_FRAME_SAMPLES>();
        assert!(tail.is_empty());
        for frame in std::iter::repeat_n(&silence, 5).chain(speech) {
            tick.tick().await;
            peer_mic.try_send(frame.to_vec()).unwrap();
        }
        tick.tick().await;
        ended.send(Instant::now()).unwrap();
        loop {
            let _ = peer_mic.try_send(silence.to_vec());
            tick.tick().await;
        }
    };
    let answer = async {
        let delivered = messages.recv().await.unwrap();
        sleep(Duration::from_millis(400)).await;
        let wait = delivered.elapsed();
        assert!(
            replies
                .try_speak(&route, "Synthetic real reply.", [id])
                .await
        );
        sleep(5 * MIC_FRAME).await;
        wait
    };
    tokio::pin!(feed, answer);
    let mut filler = None;
    let mut real = None;
    let wait = timeout(Duration::from_secs(8), async {
        loop {
            tokio::select! {
                _ = &mut feed => unreachable!(),
                wait = &mut answer => break wait,
                frame = phone.speaker.recv() => {
                    let frame = frame.unwrap();
                    if energy_at(&frame, 1200.) > 600. {
                        assert!(real.is_none(), "filler played after real reply began");
                        filler.get_or_insert_with(Instant::now);
                    }
                    if energy_at(&frame, 500.) > 600. {
                        real.get_or_insert_with(Instant::now);
                    }
                }
            }
        }
    })
    .await
    .unwrap();
    let end = end.await.unwrap();
    let filler = filler.expect("no filler at peer") - end;
    let real = real.expect("no real reply at peer") - end;
    assert!(filler < real);
    println!(
        "SDK peer with mocked services: first filler {filler:?}, first real-reply audio {real:?}, excluding fake-agent delay {:?}",
        real - wait
    );
    drop(active);
    worker.abort();
    let _ = worker.await;
    drop((bridge, phone));
    fixture.shutdown().await.unwrap();
}
