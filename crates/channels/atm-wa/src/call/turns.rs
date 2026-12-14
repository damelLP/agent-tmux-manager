//! Clocked PCM ports and the half-duplex conversation. HTTP/ATM I/O is polled alongside
//! the media clocks, never awaited in a clock branch.

use std::{collections::VecDeque, future::Future, pin::Pin, time::Duration};

use anyhow::{Result, bail};
use async_channel::{Receiver, Sender, TrySendError};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, MissedTickBehavior, interval_at},
};
use whatsapp_rust::voip::audio::WA_FRAME_SAMPLES;

use super::{MIC_FRAME, PLAYOUT_FRAME, PLAYOUT_SAMPLES, speak, timing, tone_frame, wav};
use crate::atm::MessageId;

// Tune on 16 kHz signed PCM, not on the Opus RTP clock.
const END_PAUSE: Duration = Duration::from_millis(800);
const PREVIEW_PAUSE: Duration = Duration::from_millis(700);
const PAUSE_FRAMES: usize = (END_PAUSE.as_millis() / PLAYOUT_FRAME.as_millis()) as usize;
const PREVIEW_FRAMES: usize = (PREVIEW_PAUSE.as_millis() / PLAYOUT_FRAME.as_millis()) as usize;
const MIN_NOISE_RMS: f64 = 55.;
const START_RATIO: f64 = 2.5;
const CONTINUE_RATIO: f64 = 1.5;
const NOISE_UPDATE: f64 = 0.06; // Idle-only adaptation, never learn sustained speech.
const RELEASE_DECAY: f64 = 0.75; // Capped envelope gives at most ~100 ms of hangover.
const ONSET_FRAMES: usize = 3;
const CONTEXT_FRAMES: usize = 5;
const MAX_UTTERANCE_FRAMES: usize = 1500; // 30 s, even for continuous noise/speech.
const ERROR_FRAMES: usize = 2;

#[derive(Default)]
struct Vad {
    lead: VecDeque<[i16; PLAYOUT_SAMPLES]>,
    pcm: Vec<i16>,
    onset: usize,
    quiet: usize,
    background: f64,
    envelope: f64,
    speech_end: Option<Instant>,
}

struct Utterance {
    pcm: Vec<i16>,
    preview_valid: bool,
    speech_end: Instant,
    detected: Instant,
}

fn rms(pcm: &[i16]) -> f64 {
    let power: u64 = pcm.iter().map(|s| u64::from(s.unsigned_abs()).pow(2)).sum();
    (power as f64 / pcm.len() as f64).sqrt()
}

impl Vad {
    fn floor(&self) -> f64 {
        self.background.max(MIN_NOISE_RMS)
    }

    fn discard_utterance(&mut self) {
        self.lead.clear();
        self.pcm.clear();
        self.onset = 0;
        self.quiet = 0;
        self.envelope = 0.;
        self.speech_end = None;
    }

    fn trimmed_len(&self) -> usize {
        let trailing = self.quiet.saturating_sub(CONTEXT_FRAMES) * PLAYOUT_SAMPLES;
        self.pcm.len().saturating_sub(trailing)
    }

    fn preview(&self) -> Option<&[i16]> {
        (self.quiet >= PREVIEW_FRAMES)
            .then(|| self.pcm.get(..self.trimmed_len()))
            .flatten()
    }

    fn push(&mut self, frame: [i16; PLAYOUT_SAMPLES]) -> Option<Utterance> {
        let level = rms(&frame);
        let floor = self.floor();
        let release_gate = floor * CONTINUE_RATIO;
        if self.pcm.is_empty() {
            if level >= floor * START_RATIO {
                self.onset += 1;
            } else {
                self.onset = 0;
                // Learn while listening, with no calibration delay. Missing playout
                // still counts as quiet but must not drag the measured floor down.
                if level > 0. {
                    self.background = floor + NOISE_UPDATE * (level - floor);
                }
            }
            self.lead.push_back(frame);
            if self.lead.len() > CONTEXT_FRAMES + ONSET_FRAMES {
                self.lead.pop_front();
            }
            if self.onset >= ONSET_FRAMES {
                self.pcm.extend(self.lead.drain(..).flatten());
                self.envelope = level.min(4. * release_gate);
                self.speech_end = Some(Instant::now());
            }
            return None;
        }
        self.pcm.extend(frame);
        // Time the last frame above the raw gate, not the release envelope's hangover.
        if level >= release_gate {
            self.speech_end = Some(Instant::now());
        }
        // Hysteresis keeps quieter words in the utterance. A fast attack and a capped
        // decay bridge short dips; limiting the envelope prevents loud samples from
        // extending the hangover indefinitely. Missing playout still counts as quiet.
        self.envelope = level
            .min(4. * release_gate)
            .max(self.envelope * RELEASE_DECAY);
        self.quiet = if self.envelope >= release_gate {
            0
        } else {
            self.quiet + 1
        };
        let paused = self.quiet >= PAUSE_FRAMES;
        if paused || self.pcm.len() >= MAX_UTTERANCE_FRAMES * PLAYOUT_SAMPLES {
            let detected = Instant::now();
            let speech_end = self.speech_end.unwrap_or(detected);
            let len = self.trimmed_len();
            let mut pcm = std::mem::take(&mut self.pcm);
            pcm.truncate(len);
            let duration_ms = pcm.len() / PLAYOUT_SAMPLES * PLAYOUT_FRAME.as_millis() as usize;
            eprintln!(
                "atm-wa: call: utterance duration_ms={duration_ms} rms={:.1} noise_floor_rms={floor:.1} end={}",
                rms(&pcm),
                if paused { "pause" } else { "limit" }
            );
            // A hard duration limit can coincide with speech resuming. In that case
            // the preview no longer covers the full utterance, even at this boundary.
            let preview_valid = self.quiet >= PREVIEW_FRAMES;
            self.discard_utterance();
            return Some(Utterance {
                pcm,
                preview_valid,
                speech_end,
                detected,
            });
        }
        None
    }
}

pub(super) struct Reply {
    pub text: String,
    // Dropping this (e.g. hangup mid-reply) also requests text fallback.
    pub spoken: oneshot::Sender<()>,
    timing: timing::Reply,
}

impl Reply {
    pub(super) fn new(
        text: String,
        spoken: oneshot::Sender<()>,
        answers: impl IntoIterator<Item = MessageId>,
    ) -> Self {
        Self {
            text,
            spoken,
            timing: timing::Reply::new(answers),
        }
    }
}

struct PendingReply {
    chunks: VecDeque<String>,
    spoken: oneshot::Sender<()>,
    started: bool,
    timing: Option<timing::Reply>,
    prepared: Option<Result<Vec<i16>>>,
}

struct Playback {
    pcm: Vec<i16>,
    offset: usize,
}

impl Playback {
    fn next_frame(&self) -> Vec<i16> {
        let end = self
            .offset
            .saturating_add(WA_FRAME_SAMPLES)
            .min(self.pcm.len());
        let mut frame = self.pcm.get(self.offset..end).unwrap_or_default().to_vec();
        frame.resize(WA_FRAME_SAMPLES, 0);
        frame
    }
}

#[derive(Default)]
struct Output {
    speech: Option<Playback>,
    error_frames: usize,
}

impl Output {
    fn error(&mut self) {
        self.error_frames = ERROR_FRAMES;
    }

    fn speech_failed(&mut self, error: &anyhow::Error) {
        eprintln!("atm-wa: call: speak: {error:#}");
        self.error();
    }

    fn finish_slot(&mut self) {
        // Keep the last frame active for its full 60 ms slot, including padding.
        if self
            .speech
            .as_ref()
            .is_some_and(|speech| speech.offset >= speech.pcm.len())
        {
            self.speech = None;
        }
    }

    // True only when a speech frame was accepted by the SDK's PCM source port.
    fn tick(&mut self, mic: &Sender<Vec<i16>>) -> Result<bool> {
        let frame = if let Some(speech) = &self.speech {
            speech.next_frame()
        } else if self.error_frames != 0 {
            tone_frame(260., 4000., ERROR_FRAMES - self.error_frames, ERROR_FRAMES)
        } else {
            vec![0; WA_FRAME_SAMPLES] // Keep DTX/comfort noise alive without beeps or ticks.
        };
        match mic.try_send(frame) {
            Ok(()) => {
                if let Some(speech) = &mut self.speech {
                    speech.offset = speech.offset.saturating_add(WA_FRAME_SAMPLES);
                    return Ok(true);
                } else if self.error_frames != 0 {
                    self.error_frames -= 1;
                }
            }
            Err(TrySendError::Full(_)) => (), // Retry real audio on the next clock slot.
            Err(TrySendError::Closed(_)) => bail!("media: mic port closed"),
        }
        Ok(false)
    }
}

enum SpeechRequest<F> {
    Running(Pin<Box<F>>, Instant),
    Ready {
        result: Result<String>,
        requested: Instant,
        returned: Instant,
    },
}

impl<F> SpeechRequest<F> {
    fn start(job: F) -> Self {
        Self::Running(Box::pin(job), Instant::now())
    }

    fn requested(&self) -> Instant {
        match self {
            Self::Running(_, requested) | Self::Ready { requested, .. } => *requested,
        }
    }
}

// An idle job has no completion to select. Keep that branch pending without touching the other clocks.
async fn await_job<F: Future>(job: Option<F>) -> F::Output {
    match job {
        Some(job) => job.await,
        None => std::future::pending().await,
    }
}

pub(super) async fn run<H, D, S>(
    mic: Sender<Vec<i16>>,
    speaker: Receiver<Vec<i16>>,
    mut replies: mpsc::Receiver<Reply>,
    recognize: impl Fn(Vec<u8>) -> H,
    deliver: impl Fn(Result<String>) -> D,
    render: impl Fn(String) -> S,
    reporter: timing::Reporter,
) -> Result<()>
where
    H: Future<Output = Result<String>>,
    D: Future<Output = Result<Option<MessageId>>>,
    S: Future<Output = Result<Vec<i16>>>,
{
    let start = Instant::now();
    let mut input = interval_at(start + PLAYOUT_FRAME, PLAYOUT_FRAME);
    let mut output = interval_at(start, MIC_FRAME);
    input.set_missed_tick_behavior(MissedTickBehavior::Skip);
    output.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut vad = Vad::default();
    let mut audio = Output::default();
    let mut recognizing = None;
    let mut confirmed: Option<timing::Turn> = None;
    let mut delivering: Option<(Pin<Box<D>>, timing::Turn)> = None;
    let mut queued: Option<(Vec<i16>, timing::Turn)> = None; // At most one more completed utterance.
    let mut rendering = None;
    let mut pending: Option<PendingReply> = None;
    let mut timings = timing::Replies::default();
    loop {
        if confirmed.is_some()
            && let Some(SpeechRequest::Ready {
                result, returned, ..
            }) = recognizing.take_if(|request| matches!(request, SpeechRequest::Ready { .. }))
            && let Some(mut turn) = confirmed.take()
        {
            if result.is_ok() {
                turn.transcript(returned);
            }
            delivering = Some((Box::pin(deliver(result)), turn));
        }
        if recognizing.is_none() && delivering.is_none() {
            if let Some((pcm, mut turn)) = queued.take() {
                let request = SpeechRequest::start(recognize(wav(&pcm)));
                turn.requested(request.requested());
                confirmed = Some(turn);
                recognizing = Some(request);
            } else if let Some(pcm) = vad.preview() {
                // Whisper can work during the rest of the pause, but its result (even an
                // error) must not leave this task until VAD confirms the end of the turn.
                recognizing = Some(SpeechRequest::start(recognize(wav(pcm))));
            }
        }
        if rendering.is_none()
            && let Some(reply) = pending.as_mut()
            && reply.prepared.is_none()
        {
            // Prepare the next chunk during playback. Leave it in the reply until the
            // current PCM has played, so request latency and failures can't cut its tail.
            if let Some(chunk) = reply.chunks.pop_front() {
                rendering = Some(Box::pin(render(chunk)));
            } else if audio.speech.is_none()
                && let Some(reply) = pending.take()
            {
                // Mark delivered only after every chunk has played, not when curl returns.
                let _ = reply.spoken.send(());
            }
        }
        let recognition = match recognizing.as_mut() {
            Some(SpeechRequest::Running(job, _)) => Some(job.as_mut()),
            _ => None,
        };
        let delivery = delivering.as_mut().map(|(job, _)| job.as_mut());
        tokio::select! {
            _ = output.tick() => {
                audio.finish_slot();
                if audio.speech.is_none()
                    && let Some(prepared) = pending.as_mut().and_then(|reply| reply.prepared.take())
                {
                    match prepared {
                        Ok(pcm) => audio.speech = Some(Playback { pcm, offset: 0 }),
                        Err(error) => {
                            audio.speech_failed(&error);
                            // Follower sends the original (whole) reply as text.
                            if let Some(timing) = pending.take().and_then(|reply| reply.timing) {
                                timings.finished(timing, false, delivering.is_some());
                            }
                        }
                    }
                }
                if audio.tick(&mic)?
                    && let Some(reply) = pending.as_mut().and_then(|reply| reply.timing.take())
                {
                    timings.finished(reply, true, delivering.is_some());
                }
            },
            _ = input.tick() => {
                // Drain input even while speaking. No part of an interrupted utterance is
                // forwarded after playback ends.
                let frame: Option<[i16; PLAYOUT_SAMPLES]> = speaker.try_recv().ok().and_then(|f| f.try_into().ok());
                if pending.as_ref().is_some_and(|reply| reply.started) {
                    vad.discard_utterance();
                    continue;
                }
                if let Some(utterance) = vad.push(frame.unwrap_or([0; PLAYOUT_SAMPLES])) {
                    let mut turn = reporter.turn(utterance.speech_end, utterance.detected);
                    if confirmed.is_none() && utterance.preview_valid && let Some(request) = &recognizing {
                        turn.requested(request.requested());
                        confirmed = Some(turn); // Same PCM prefix; only trailing silence followed it.
                    } else {
                        if confirmed.is_none() { recognizing = None; }
                        if queued.is_none() {
                            queued = Some((utterance.pcm, turn));
                        } else {
                            eprintln!("atm-wa: call: transcription queue full; dropping utterance");
                            audio.error();
                        }
                    }
                } else if confirmed.is_none() && vad.preview().is_none() {
                    recognizing = None; // Speech resumed; drop the result or kill pending curl.
                }
            }
            result = await_job(recognition) => {
                if let Some(SpeechRequest::Running(_, requested)) = recognizing.take() {
                    recognizing = Some(SpeechRequest::Ready { result, requested, returned: Instant::now() });
                }
            }
            result = await_job(delivery) => {
                let id = match result {
                    Ok(id) => id,
                    Err(error) => {
                        eprintln!("atm-wa: call: hear: {error:#}");
                        audio.error();
                        None
                    }
                };
                if let Some((_, turn)) = delivering.take() {
                    timings.sent(id, turn, pending.as_mut().and_then(|reply| reply.timing.as_mut()));
                }
            }
            reply = replies.recv(), if audio.error_frames == 0 && pending.is_none() => {
                let Some(mut reply) = reply else { bail!("call reply queue closed") };
                timings.received(&mut reply.timing);
                match speak::chunks(&reply.text) {
                    Ok(chunks) => pending = Some(PendingReply {
                        chunks, spoken: reply.spoken, started: false, timing: Some(reply.timing), prepared: None,
                    }),
                    Err(error) => {
                        audio.speech_failed(&error);
                        timings.finished(reply.timing, false, delivering.is_some());
                    }
                }
            }
            result = await_job(rendering.as_mut()) => {
                rendering = None;
                let result = result.and_then(|pcm| {
                    anyhow::ensure!(!pcm.is_empty(), "no decoded speech audio");
                    Ok(pcm)
                });
                let Some(reply) = pending.as_mut() else {
                    bail!("call speech rendered without a pending reply");
                };
                if result.is_ok() && !reply.started {
                    vad.discard_utterance();
                    if confirmed.is_none() { recognizing = None; }
                    reply.started = true;
                    if let Some(timing) = reply.timing.as_mut() { timing.ready(); }
                }
                reply.prepared = Some(result);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{sleep, timeout};

    fn finish_after_pause(vad: &mut Vad, quiet: [i16; PLAYOUT_SAMPLES]) -> Vec<i16> {
        for _ in 1..PAUSE_FRAMES {
            assert!(
                vad.push(quiet).is_none(),
                "split before the configured pause"
            );
        }
        (0..=5)
            .find_map(|_| vad.push(quiet))
            .expect("utterance should end within 100 ms of the configured pause")
            .pcm
    }

    #[test]
    fn vad_separates_utterances_after_the_pause_and_rejects_short_spikes() {
        let mut vad = Vad::default();
        let quiet = [40; PLAYOUT_SAMPLES];
        assert!(vad.push([4000; PLAYOUT_SAMPLES]).is_none());
        for _ in 0..60 {
            assert!(vad.push(quiet).is_none());
        }
        for (amplitude, frames) in [(1400, 12), (-2000, 20)] {
            let speech = [amplitude; PLAYOUT_SAMPLES];
            for _ in 0..frames {
                assert!(vad.push(speech).is_none());
            }
            let pcm = finish_after_pause(&mut vad, quiet);
            assert_eq!(
                pcm.iter().filter(|&&s| s == amplitude).count(),
                frames * PLAYOUT_SAMPLES
            );
            assert!(pcm.len() <= (frames + 2 * CONTEXT_FRAMES + 5) * PLAYOUT_SAMPLES);
        }
    }

    #[test]
    fn adaptive_vad_bridges_dips_and_keeps_quiet_words_in_one_turn() {
        let mut vad = Vad::default();
        for level in [110, 200, 285] {
            for _ in 0..50 {
                assert!(vad.push([level; PLAYOUT_SAMPLES]).is_none());
            }
        }
        assert!(vad.pcm.is_empty());
        assert!((275. ..285.).contains(&vad.floor()));
        let background = vad.floor();
        for _ in 0..60 {
            assert!(vad.push([0; PLAYOUT_SAMPLES]).is_none());
        }
        assert_eq!(
            vad.floor(),
            background,
            "missing playout isn't a background sample"
        );
        let ambient = [285; PLAYOUT_SAMPLES];
        for _ in 0..10 {
            assert!(vad.push([1000; PLAYOUT_SAMPLES]).is_none());
        }
        for _ in 0..3 {
            assert!(vad.push(ambient).is_none());
        }
        assert_eq!(
            vad.quiet, 0,
            "brief dips should stay voiced under the release envelope"
        );
        for _ in 0..36 {
            assert!(vad.push(ambient).is_none());
        } // Over the old 700 ms cutoff.
        for _ in 0..10 {
            assert!(vad.push([435; PLAYOUT_SAMPLES]).is_none());
        }
        let pcm = finish_after_pause(&mut vad, ambient);
        assert_eq!(
            pcm.iter().filter(|&&s| s == 1000).count(),
            10 * PLAYOUT_SAMPLES
        );
        assert_eq!(
            pcm.iter().filter(|&&s| s == 435).count(),
            10 * PLAYOUT_SAMPLES
        );
        vad.discard_utterance();
        assert_eq!(
            vad.floor(),
            background,
            "playback resets the utterance, not room calibration"
        );
    }

    async fn utterance(sink: &Sender<Vec<i16>>, amplitude: i16) {
        for _ in 0..10 {
            sink.send(vec![amplitude; PLAYOUT_SAMPLES]).await.unwrap();
            sleep(PLAYOUT_FRAME).await;
        }
        // No chunks: receive-side padding must still close the utterance.
    }

    #[tokio::test(start_paused = true)]
    async fn speculative_whisper_never_publishes_a_resumed_turn() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct OnCancel(mpsc::UnboundedSender<()>);
        impl Drop for OnCancel {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }

        // Exercise both a cached transcript and a request still waiting for Whisper.
        for fast in [true, false] {
            let (mic, _out) = async_channel::unbounded();
            let (input, speaker) = async_channel::bounded(4);
            let (_tx, rx) = mpsc::channel(1);
            let (started, mut requests) = mpsc::unbounded_channel();
            let (cancel, mut cancelled) = mpsc::unbounded_channel();
            let (deliver, mut delivered) = mpsc::unbounded_channel();
            let attempts = AtomicUsize::new(0);
            let worker = tokio::spawn(run(
                mic,
                speaker,
                rx,
                move |wav| {
                    let attempt = attempts.fetch_add(1, Ordering::Relaxed);
                    let (started, cancel) = (started.clone(), cancel.clone());
                    async move {
                        started.send(wav).unwrap();
                        if attempt == 0 && !fast {
                            let _on_cancel = OnCancel(cancel);
                            std::future::pending::<()>().await;
                        }
                        Ok(format!("attempt {attempt}"))
                    }
                },
                move |text: Result<String>| {
                    deliver.send(text.unwrap()).unwrap();
                    async { Ok(None) }
                },
                |_| async { bail!("unexpected reply") },
                timing::Reporter::default(),
            ));

            utterance(&input, 1400).await;
            let pause = Instant::now();
            let preview = timeout(PREVIEW_PAUSE + Duration::from_millis(150), requests.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(pause.elapsed() >= PREVIEW_PAUSE - PLAYOUT_FRAME);
            assert!(delivered.try_recv().is_err());
            // Let a fast preview finish, then resume before VAD confirms the turn.
            sleep((END_PAUSE - PREVIEW_PAUSE) / 2).await;
            assert!(delivered.try_recv().is_err());

            utterance(&input, 750).await;
            if !fast {
                assert!(
                    cancelled.try_recv().is_ok(),
                    "resumed speech must cancel pending Whisper"
                );
            }
            let pause = Instant::now();
            let retry = timeout(PREVIEW_PAUSE + Duration::from_millis(150), requests.recv())
                .await
                .unwrap()
                .unwrap();
            let contains = |wav: &[u8], sample: i16| {
                wav[44..].as_chunks::<2>().0.contains(&sample.to_le_bytes())
            };
            assert!(!contains(&preview, 750));
            assert!(
                contains(&retry, 1400) && contains(&retry, 750),
                "retry must include both phrases"
            );
            assert!(delivered.try_recv().is_err());
            assert_eq!(
                timeout(END_PAUSE, delivered.recv())
                    .await
                    .unwrap()
                    .as_deref(),
                Some("attempt 1")
            );
            assert!(pause.elapsed() >= END_PAUSE - PLAYOUT_FRAME);
            assert!(delivered.try_recv().is_err());
            worker.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn confirmation_keeps_an_in_flight_whisper_preview() {
        let (mic, _out) = async_channel::unbounded();
        let (input, speaker) = async_channel::bounded(4);
        let (_tx, rx) = mpsc::channel(1);
        let (started, mut requests) = mpsc::unbounded_channel();
        let (deliver, mut delivered) = mpsc::unbounded_channel();
        let worker = tokio::spawn(run(
            mic,
            speaker,
            rx,
            move |_| {
                let (ready, result) = oneshot::channel();
                started.send(ready).unwrap();
                async move { Ok(result.await?) }
            },
            move |text: Result<String>| {
                deliver.send(text.unwrap()).unwrap();
                async { Ok(None) }
            },
            |_| async { bail!("unexpected reply") },
            timing::Reporter::default(),
        ));

        utterance(&input, 1400).await;
        let preview = timeout(PREVIEW_PAUSE + Duration::from_millis(150), requests.recv())
            .await
            .unwrap()
            .unwrap();
        // Keep Whisper pending past confirmation. The original request must survive.
        sleep(END_PAUSE - PREVIEW_PAUSE + 2 * PLAYOUT_FRAME).await;
        assert!(delivered.try_recv().is_err());
        assert!(requests.try_recv().is_err());
        preview.send("original preview".to_owned()).unwrap();
        assert_eq!(
            timeout(PLAYOUT_FRAME, delivered.recv())
                .await
                .unwrap()
                .as_deref(),
            Some("original preview")
        );
        assert!(requests.try_recv().is_err());
        worker.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn listens_immediately_and_plays_only_the_failure_tone() {
        let (mic, out) = async_channel::unbounded();
        let (input, speaker) = async_channel::bounded(4);
        // The first three quiet speech frames are already buffered when media attaches.
        // Losing or muting any of them would prevent the VAD from opening this turn.
        for _ in 0..ONSET_FRAMES {
            input.try_send(vec![210; PLAYOUT_SAMPLES]).unwrap();
        }
        let (_tx, rx) = mpsc::channel(1);
        let (heard, mut heard_rx) = mpsc::unbounded_channel();
        let worker = tokio::spawn(run(
            mic,
            speaker,
            rx,
            move |wav| {
                heard.send(wav).unwrap();
                async { bail!("fake Whisper failed") }
            },
            |text| async move { text.map(|_| None) },
            |_| async { bail!("unexpected speech request") },
            timing::Reporter::default(),
        ));
        for _ in 0..5 {
            assert_eq!(
                out.recv().await.unwrap(),
                [0; WA_FRAME_SAMPLES],
                "no pick-up beep"
            );
        }
        let wav = timeout(END_PAUSE + Duration::from_millis(200), heard_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        for frame in 0..ERROR_FRAMES {
            loop {
                let pcm = out.recv().await.unwrap();
                if pcm.iter().any(|&s| s != 0) {
                    assert_eq!(pcm, tone_frame(260., 4000., frame, ERROR_FRAMES));
                    break;
                }
            }
        }
        worker.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_speech_is_silent_and_synthesis_failure_plays_the_low_tone() {
        let (mic, out) = async_channel::unbounded();
        let (input, speaker) = async_channel::bounded(4);
        let (tx, rx) = mpsc::channel(1);
        let (heard, mut heard_rx) = mpsc::unbounded_channel();
        let worker = tokio::spawn(run(
            mic,
            speaker,
            rx,
            |_| async { Ok("words".into()) },
            move |_| {
                heard.send(Instant::now()).unwrap();
                async { Ok(None) }
            },
            |_| async {
                sleep(Duration::from_millis(4400)).await;
                bail!("fake speech failed")
            },
            timing::Reporter::default(),
        ));
        utterance(&input, 1400).await;
        let started = heard_rx.recv().await.unwrap();
        let (spoken, mut ack) = oneshot::channel();
        tx.send(Reply::new("reply".into(), spoken, []))
            .await
            .unwrap();
        // Beyond both former two-second tick deadlines, while synthesis is still pending.
        let mut frames = 0;
        while started.elapsed() <= Duration::from_millis(4100) {
            assert_eq!(out.recv().await.unwrap(), [0; WA_FRAME_SAMPLES]);
            frames += 1;
        }
        assert!(frames >= 68, "mic fell silent instead of feeding PCM");
        assert!(matches!(
            ack.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(ack.await.is_err());
        timeout(MIC_FRAME * 2, async {
            let low = tone_frame(260., 4000., 0, ERROR_FRAMES);
            while out.recv().await.unwrap() != low {}
        })
        .await
        .unwrap();
        worker.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn prepares_the_next_sentence_during_playout_without_losing_the_first_tail() {
        const FIRST: &str = "Start right here.";
        const SECOND: &str = "Finish there!";
        for fail in [false, true] {
            let (mic, out) = async_channel::unbounded();
            let (_input, speaker) = async_channel::bounded(4);
            let (tx, rx) = mpsc::channel(1);
            let (renders, mut requested) = mpsc::unbounded_channel();
            let worker = tokio::spawn(run(
                mic,
                speaker,
                rx,
                |_| async { Ok(String::new()) },
                |text| async move { text.map(|_| None) },
                move |text: String| {
                    renders.send(text.clone()).unwrap();
                    async move {
                        if text == FIRST {
                            Ok(vec![4321; 2 * WA_FRAME_SAMPLES + 1])
                        } else {
                            sleep(MIC_FRAME / 2).await;
                            if fail {
                                bail!("fake failure preparing the second sentence");
                            }
                            Ok(vec![3456; WA_FRAME_SAMPLES])
                        }
                    }
                },
                timing::Reporter::default(),
            ));
            let (spoken, mut ack) = oneshot::channel();
            tx.send(Reply::new(format!("{FIRST} {SECOND}"), spoken, []))
                .await
                .unwrap();
            assert_eq!(requested.recv().await.as_deref(), Some(FIRST));
            let first = vec![4321; WA_FRAME_SAMPLES];
            while out.recv().await.unwrap() != first {}
            assert_eq!(
                timeout(MIC_FRAME / 2, requested.recv())
                    .await
                    .unwrap()
                    .as_deref(),
                Some(SECOND),
                "the next request must start while the first is still playing"
            );
            assert_eq!(out.recv().await.unwrap(), first);
            let mut tail = vec![0; WA_FRAME_SAMPLES];
            tail[0] = 4321;
            assert_eq!(out.recv().await.unwrap(), tail);
            assert!(matches!(
                ack.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            let next = out.recv().await.unwrap();
            if fail {
                assert_eq!(next, tone_frame(260., 4000., 0, ERROR_FRAMES));
                assert!(ack.await.is_err(), "request original text fallback");
            } else {
                assert_eq!(
                    next,
                    vec![3456; WA_FRAME_SAMPLES],
                    "no inserted silent packet"
                );
                ack.await.unwrap();
            }
            worker.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn leading_ellipsis_does_not_turn_a_spoken_reply_into_text_fallback() {
        let (mic, out) = async_channel::unbounded();
        let (_input, speaker) = async_channel::bounded(4);
        let (tx, rx) = mpsc::channel(1);
        let worker = tokio::spawn(run(
            mic,
            speaker,
            rx,
            |_| async { Ok(String::new()) },
            |text| async move { text.map(|_| None) },
            |text: String| async move {
                // Model a TTS server that cannot speak a punctuation-only chunk.
                Ok(if text.chars().any(char::is_alphanumeric) {
                    vec![4321; WA_FRAME_SAMPLES]
                } else {
                    Vec::new()
                })
            },
            timing::Reporter::default(),
        ));
        let (spoken, ack) = oneshot::channel();
        tx.send(Reply::new("... okay, here is the plan.".into(), spoken, []))
            .await
            .unwrap();
        timeout(MIC_FRAME * 4, async {
            ack.await.expect("unexpected text fallback");
            while out.recv().await.unwrap() != [4321; WA_FRAME_SAMPLES] {}
        })
        .await
        .expect("reply never reached the mic");
        worker.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn plays_all_unicode_reply_chunks_before_the_next_reply() {
        let (mic, out) = async_channel::unbounded();
        let (_input, speaker) = async_channel::bounded(4);
        let (tx, rx) = mpsc::channel(2);
        let (renders, mut requested) = mpsc::unbounded_channel();
        let worker = tokio::spawn(run(
            mic,
            speaker,
            rx,
            |_| async { Ok(String::new()) },
            |text| async move { text.map(|_| None) },
            move |chunk| {
                renders.send(chunk).unwrap();
                async { Ok(vec![4321; WA_FRAME_SAMPLES + 1]) }
            },
            timing::Reporter::default(),
        ));
        let original = "貝".repeat(5002);
        let expected = speak::chunks(&original).unwrap();
        assert!(expected.len() > 1);
        let (spoken, mut first_ack) = oneshot::channel();
        tx.send(Reply::new(original, spoken, [])).await.unwrap();
        let (spoken, second_ack) = oneshot::channel();
        tx.send(Reply::new("next".into(), spoken, []))
            .await
            .unwrap();
        for chunk in expected {
            assert_eq!(requested.recv().await.unwrap(), chunk);
            let mut pcm = out.recv().await.unwrap();
            while pcm[0] == 0 {
                pcm = out.recv().await.unwrap();
            }
            assert_eq!(pcm, vec![4321; WA_FRAME_SAMPLES]);
            assert!(matches!(
                first_ack.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            let padded = out.recv().await.unwrap();
            assert_eq!(padded[0], 4321);
            assert!(padded[1..].iter().all(|&s| s == 0));
        }
        first_ack.await.unwrap();
        assert_eq!(requested.recv().await.as_deref(), Some("next"));
        second_ack.await.unwrap();
        worker.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn audio_heard_during_playback_never_becomes_an_utterance() {
        let (mic, out) = async_channel::unbounded();
        let (input, speaker) = async_channel::bounded(4);
        let (tx, rx) = mpsc::channel(1);
        let (heard, mut heard_rx) = mpsc::unbounded_channel();
        let worker = tokio::spawn(run(
            mic,
            speaker,
            rx,
            move |_| {
                heard.send(()).unwrap();
                async { Ok("words".into()) }
            },
            |text| async move { text.map(|_| None) },
            |_| async { Ok(vec![3000; 10 * WA_FRAME_SAMPLES]) },
            timing::Reporter::default(),
        ));
        let (spoken, played) = oneshot::channel();
        tx.send(Reply::new("reply".into(), spoken, []))
            .await
            .unwrap();
        while out.recv().await.unwrap()[0] != 3000 {}
        utterance(&input, 1400).await;
        played.await.unwrap();
        sleep(END_PAUSE + MIC_FRAME).await;
        assert!(heard_rx.try_recv().is_err());
        utterance(&input, 1400).await;
        timeout(END_PAUSE + Duration::from_millis(200), heard_rx.recv())
            .await
            .unwrap()
            .unwrap();
        worker.abort();
    }
}
