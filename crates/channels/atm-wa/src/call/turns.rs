//! Clocked PCM ports and the half-duplex conversation. HTTP/ATM I/O is polled alongside
//! the media clocks, never awaited in a clock branch.

use std::{collections::VecDeque, future::Future, pin::Pin, sync::Arc, time::Duration};

use anyhow::{Result, bail};
use async_channel::{Receiver, Sender, TrySendError};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, MissedTickBehavior, interval_at},
};
use whatsapp_rust::voip::audio::WA_FRAME_SAMPLES;

use super::{
    Interaction, MIC_FRAME, PLAYOUT_FRAME, PLAYOUT_SAMPLES,
    echo_ref::{EchoReference, EchoWords},
    filler::Fillers,
    speak, timing, tone_frame, wav,
};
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
const BARGE_MIN_RMS: f64 = 300.;
const BARGE_NOISE_RATIO: f64 = 5.;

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

#[derive(Debug, Eq, PartialEq)]
pub(super) enum SpeechDisposition {
    Played,
    Interrupted,
}

pub(super) struct Reply {
    pub text: String,
    // An intentional interruption consumes the reply. Dropping this on failure
    // (e.g. hangup mid-reply) instead requests the existing text fallback.
    pub spoken: oneshot::Sender<SpeechDisposition>,
    timing: timing::Reply,
}

impl Reply {
    pub(super) fn new(
        text: String,
        spoken: oneshot::Sender<SpeechDisposition>,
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
    spoken: oneshot::Sender<SpeechDisposition>,
    started: bool,
    timing: Option<timing::Reply>,
    prepared: Option<Result<Playback>>,
}

struct Playback {
    pcm: Arc<[i16]>,
    offset: usize,
    words: Option<String>,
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
    filler: Option<Playback>,
    filler_origin: Option<Instant>,
    reply_words: EchoWords,
    filler_words: EchoWords,
    error_frames: usize,
}

impl Output {
    fn clear_filler(&mut self) {
        self.filler = None;
        self.filler_origin = None;
    }

    fn error(&mut self) {
        self.clear_filler();
        self.error_frames = ERROR_FRAMES;
    }

    fn offer_filler(&mut self, (text, pcm): (&str, Arc<[i16]>), speech_end: Instant) {
        self.filler_words = EchoWords::default();
        self.filler = Some(Playback {
            pcm,
            offset: 0,
            words: Some(text.to_owned()),
        });
        self.filler_origin = Some(speech_end);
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
        if self
            .filler
            .as_ref()
            .is_some_and(|clip| clip.offset >= clip.pcm.len())
        {
            self.clear_filler();
        }
    }

    // True only when a real reply frame was accepted, never for filler.
    fn tick(&mut self, mic: &Sender<Vec<i16>>, echo: Option<&mut EchoReference>) -> Result<bool> {
        let frame = if let Some(speech) = &self.speech {
            speech.next_frame()
        } else if self.error_frames != 0 {
            tone_frame(260., 4000., ERROR_FRAMES - self.error_frames, ERROR_FRAMES)
        } else if let Some(clip) = &self.filler {
            clip.next_frame()
        } else {
            vec![0; WA_FRAME_SAMPLES] // Keep DTX/comfort noise alive without beeps or ticks.
        };
        let recorded = echo.map(|echo| (echo, EchoReference::outgoing(&frame)));
        match mic.try_send(frame) {
            Ok(()) => {
                if let Some((echo, recorded)) = recorded {
                    echo.accepted(recorded);
                }
                if let Some(speech) = &mut self.speech {
                    if let Some(words) = speech.words.take() {
                        self.reply_words.accepted(words);
                    }
                    speech.offset = speech.offset.saturating_add(WA_FRAME_SAMPLES);
                    return Ok(true);
                } else if self.error_frames != 0 {
                    self.error_frames -= 1;
                } else if let Some(clip) = &mut self.filler {
                    if let Some(words) = clip.words.take() {
                        self.filler_words.accepted(words);
                    }
                    if let Some(end) = self.filler_origin.take() {
                        eprintln!(
                            "atm-wa: call: filler first_frame_ms={}",
                            end.elapsed().as_millis()
                        );
                    }
                    clip.offset = clip.offset.saturating_add(WA_FRAME_SAMPLES);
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

#[derive(Clone, Copy, Default)]
enum FollowUp {
    #[default]
    None,
    AwaitingId(Instant),
    Linked(MessageId),
}

impl FollowUp {
    fn resolve(&mut self, id: Option<MessageId>, played: Option<Instant>) {
        if let Self::AwaitingId(onset) = *self {
            *self = if played.is_none_or(|played| onset < played) {
                id.map_or(Self::None, Self::Linked)
            } else {
                Self::None
            };
        }
    }
}

struct Cut {
    played: EchoWords,
    reply: bool,
}

struct Capture {
    pcm: Vec<i16>,
    turn: timing::Turn,
    follow_up: FollowUp,
    cut: Option<Cut>,
}

struct Delivery<D> {
    job: Pin<Box<D>>,
    turn: timing::Turn,
}

fn follow_up_for<D>(delivering: Option<&Delivery<D>>, unanswered: Option<MessageId>) -> FollowUp {
    if delivering.is_some() {
        FollowUp::AwaitingId(Instant::now())
    } else {
        unanswered.map_or(FollowUp::None, FollowUp::Linked)
    }
}

fn join_unsent<F>(
    vad: &mut Vad,
    confirmed: &mut Option<Capture>,
    queued: &mut Option<Capture>,
    recognizing: &mut Option<SpeechRequest<F>>,
    follow_up: &mut FollowUp,
    cut: &mut Option<Cut>,
) {
    let fits = |previous: &Capture| {
        previous.pcm.len() + vad.pcm.len() < MAX_UTTERANCE_FRAMES * PLAYOUT_SAMPLES
    };
    let previous = if queued.is_some() {
        queued.take_if(|previous| fits(previous))
    } else {
        let previous = confirmed.take_if(|previous| fits(previous));
        if previous.is_some() {
            *recognizing = None; // The speculative result only covered the first half.
        }
        previous
    };
    if let Some(Capture {
        mut pcm,
        turn,
        follow_up: link,
        cut: previous_cut,
    }) = previous
    {
        pcm.append(&mut vad.pcm);
        vad.pcm = pcm;
        turn.discard();
        *follow_up = link;
        if cut.is_none() {
            *cut = previous_cut;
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

pub(super) struct Options {
    pub interaction: Interaction,
    pub reporter: timing::Reporter,
}

impl From<timing::Reporter> for Options {
    fn from(reporter: timing::Reporter) -> Self {
        Self {
            interaction: Interaction::default(),
            reporter,
        }
    }
}

pub(super) async fn run<H, D, S>(
    mic: Sender<Vec<i16>>,
    speaker: Receiver<Vec<i16>>,
    mut replies: mpsc::Receiver<Reply>,
    recognize: impl Fn(Vec<u8>) -> H,
    deliver: impl Fn(Result<String>) -> D,
    render: impl Fn(String) -> S,
    options: impl Into<Options>,
) -> Result<()>
where
    H: Future<Output = Result<String>>,
    D: Future<Output = Result<Option<MessageId>>>,
    S: Future<Output = Result<Vec<i16>>>,
{
    let Options {
        interaction,
        reporter,
    } = options.into();
    let mut echo = interaction.barge_in.then(EchoReference::default);
    let mut fillers = (interaction.barge_in && interaction.call_filler).then(Fillers::default);
    let mut warming: Option<(usize, Pin<Box<S>>)> = None;
    let mut barge_preroll = VecDeque::new();
    let mut barge_frames = 0;
    let mut interrupted = false;
    let mut cut = None;
    let mut suppressed_echoes = 0_u32;
    let start = Instant::now();
    let mut input = interval_at(start + PLAYOUT_FRAME, PLAYOUT_FRAME);
    let mut output = interval_at(start, MIC_FRAME);
    input.set_missed_tick_behavior(MissedTickBehavior::Skip);
    output.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut vad = Vad::default();
    let mut audio = Output::default();
    let mut recognizing = None;
    let mut confirmed: Option<Capture> = None;
    let mut delivering: Option<Delivery<D>> = None;
    let mut queued: Option<Capture> = None; // At most one more completed utterance.
    let mut unanswered = None;
    let mut follow_up = FollowUp::None;
    let mut rendering: Option<(Pin<Box<S>>, Option<String>)> = None;
    let mut pending: Option<PendingReply> = None;
    let mut timings = timing::Replies::default();
    loop {
        if confirmed.is_some()
            && delivering.is_none()
            && (!interaction.barge_in || queued.is_some() || (vad.onset == 0 && barge_frames == 0))
            && let Some(SpeechRequest::Ready {
                result, returned, ..
            }) = recognizing.take_if(|request| matches!(request, SpeechRequest::Ready { .. }))
            && let Some(Capture {
                mut turn,
                follow_up: link,
                cut,
                ..
            }) = confirmed.take()
        {
            if let Some(cut) = cut {
                interrupted |= cut.reply;
                if result.as_ref().is_ok_and(|text| cut.played.matches(text)) {
                    // Lexical overlap can also be a real caller repeating or correcting us.
                    // Ask for a repeat without relaying possible echo as an owner message.
                    suppressed_echoes = suppressed_echoes.saturating_add(1);
                    eprintln!("atm-wa: call: suppressed_echo_transcripts={suppressed_echoes}");
                    audio.error();
                    turn.discard();
                    continue;
                }
            }
            if result.is_ok() {
                turn.transcript(returned);
            }
            let result = result.map(|mut text| {
                if !text.trim().is_empty() {
                    if let FollowUp::Linked(id) = link {
                        text = format!("[Continues call message {id}.] {text}");
                    }
                    if interrupted {
                        text = format!("[Caller interrupted the spoken reply.] {text}");
                    }
                }
                text
            });
            delivering = Some(Delivery {
                job: Box::pin(deliver(result)),
                turn,
            });
        }
        if recognizing.is_none() && delivering.is_none() {
            if let Some(mut capture) = queued.take() {
                let request = SpeechRequest::start(recognize(wav(&capture.pcm)));
                capture.turn.requested(request.requested());
                confirmed = Some(capture);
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
                let words = interaction.barge_in.then(|| chunk.clone());
                rendering = Some((Box::pin(render(chunk)), words));
            } else if audio.speech.is_none()
                && let Some(reply) = pending.take()
            {
                // Mark delivered only after every chunk has played, not when curl returns.
                let _ = reply.spoken.send(SpeechDisposition::Played);
            }
        }
        if pending.is_some() || !replies.is_empty() {
            warming = None; // Give real speech the server even if that cancels a warm-up clip.
        } else if warming.is_none()
            && let Some((index, text)) = fillers.as_mut().and_then(Fillers::next_request)
        {
            warming = Some((index, Box::pin(render(text))));
        }
        let warmup = warming.as_mut().map(|(_, job)| job.as_mut());
        let speech = rendering.as_mut().map(|(job, _)| job.as_mut());
        let recognition = match recognizing.as_mut() {
            Some(SpeechRequest::Running(job, _)) => Some(job.as_mut()),
            _ => None,
        };
        let delivery = delivering.as_mut().map(|delivery| delivery.job.as_mut());
        tokio::select! {
            _ = output.tick() => {
                audio.finish_slot();
                if audio.filler_origin.is_some() && (vad.onset != 0 || !vad.pcm.is_empty()) {
                    audio.clear_filler(); // The caller spoke again before the clip began.
                }
                // This loop is the mic's only producer. Only stage successful
                // PCM when it can go straight to the mic; otherwise retries
                // would bypass the caller-idle check. Errors need no mic slot.
                if audio.speech.is_none()
                    && let Some(reply) = pending.as_mut()
                    && (!interaction.barge_in || reply.started || (vad.pcm.is_empty() && vad.onset == 0 && barge_frames == 0))
                    && (!mic.is_full() || matches!(reply.prepared, Some(Err(_))))
                    && let Some(prepared) = reply.prepared.take()
                {
                    match prepared {
                        Ok(playback) => {
                            audio.clear_filler();
                            audio.speech = Some(playback);
                        },
                        Err(error) => {
                            audio.speech_failed(&error);
                            // Follower sends the original (whole) reply as text.
                            if let Some(timing) = pending.take().and_then(|reply| reply.timing) {
                                timings.finished(timing, false, delivering.is_some());
                            }
                        }
                    }
                }
                if audio.tick(&mic, echo.as_mut())?
                    && let Some(reply) = pending.as_mut()
                {
                    #[cfg(test)]
                    if let Some(tx) = &reporter.pieces
                        && let Some(clip) = &audio.speech
                        && clip.offset == WA_FRAME_SAMPLES
                    {
                        let _ = tx.send(timing::Piece {
                            handed_off: Instant::now(),
                            pcm: clip.pcm.clone(),
                        });
                    }
                    reply.started = true;
                    if let Some(timing) = reply.timing.take() {
                        if unanswered.is_some_and(|id| timing.answers(id)) {
                            unanswered = None;
                        }
                        timings.finished(timing, true, delivering.is_some());
                    }
                }
            },
            _ = input.tick() => {
                let frame: [i16; PLAYOUT_SAMPLES] = speaker.try_recv().ok().and_then(|f| f.try_into().ok())
                    .unwrap_or([0; PLAYOUT_SAMPLES]);
                let playing_reply = pending.as_ref().is_some_and(|reply| reply.started);
                if !interaction.barge_in && playing_reply {
                    // Legacy half-duplex path: drain and discard mic while speaking.
                    vad.discard_utterance();
                    continue;
                }
                let background = vad.floor() * CONTINUE_RATIO;
                let frame = if rms(&frame) >= background
                    && echo.as_mut().is_some_and(|echo| echo.explains(&frame, background))
                {
                    [0; PLAYOUT_SAMPLES]
                } else {
                    frame
                };
                let playing_filler = audio.filler.as_ref().is_some_and(|clip| clip.offset != 0);
                if interaction.barge_in && (playing_reply || playing_filler || audio.error_frames != 0) {
                    let gate = (vad.floor() * BARGE_NOISE_RATIO).max(BARGE_MIN_RMS);
                    if rms(&frame) >= gate {
                        barge_frames += 1;
                    } else {
                        barge_frames = 0;
                    }
                    if barge_preroll.len() == CONTEXT_FRAMES + ONSET_FRAMES {
                        barge_preroll.pop_front();
                    }
                    barge_preroll.push_back(frame);
                    if barge_frames < ONSET_FRAMES {
                        continue;
                    }
                    cut = if playing_reply {
                        Some(Cut { played: std::mem::take(&mut audio.reply_words), reply: true })
                    } else if playing_filler {
                        Some(Cut { played: std::mem::take(&mut audio.filler_words), reply: false })
                    } else {
                        None
                    };
                    audio.speech = None;
                    audio.clear_filler();
                    audio.error_frames = 0;
                    if playing_reply && let Some(reply) = pending.take() {
                        rendering = None;
                        let _ = reply.spoken.send(SpeechDisposition::Interrupted);
                    }
                    // Feed the real onset and its clean pre-roll into the existing VAD.
                    for frame in barge_preroll.drain(..) {
                        let _ = vad.push(frame);
                    }
                    follow_up = follow_up_for(delivering.as_ref(), unanswered);
                    join_unsent(&mut vad, &mut confirmed, &mut queued, &mut recognizing, &mut follow_up, &mut cut);
                    barge_frames = 0;
                    continue;
                }
                let was_talking = !vad.pcm.is_empty();
                if barge_frames != 0 {
                    // A clip can end naturally before enough barge frames accumulate.
                    for frame in barge_preroll.drain(..) {
                        let _ = vad.push(frame);
                    }
                    barge_frames = 0;
                }
                barge_preroll.clear();
                let utterance = vad.push(frame);
                if interaction.barge_in && !was_talking && !vad.pcm.is_empty() {
                    follow_up = follow_up_for(delivering.as_ref(), unanswered);
                    join_unsent(&mut vad, &mut confirmed, &mut queued, &mut recognizing, &mut follow_up, &mut cut);
                }
                if let Some(utterance) = utterance {
                    if cut.is_none() && confirmed.is_none() && queued.is_none()
                        && pending.is_none() && replies.is_empty()
                        && audio.filler.is_none() && audio.error_frames == 0
                        && let Some(clip) = fillers.as_mut().and_then(Fillers::next_clip)
                    {
                        // Confirmed caller turn, before any real reply has arrived.
                        audio.offer_filler(clip, utterance.speech_end);
                    }
                    let mut capture = Capture {
                        pcm: utterance.pcm,
                        turn: reporter.turn(utterance.speech_end, utterance.detected),
                        follow_up: std::mem::take(&mut follow_up),
                        cut: cut.take(),
                    };
                    if confirmed.is_none() && utterance.preview_valid && let Some(request) = &recognizing {
                        capture.turn.requested(request.requested());
                        confirmed = Some(capture); // Same PCM prefix; only trailing silence followed it.
                    } else {
                        if confirmed.is_none() { recognizing = None; }
                        if queued.is_none() {
                            queued = Some(capture);
                        } else {
                            eprintln!("atm-wa: call: transcription queue full; dropping utterance");
                            audio.error();
                        }
                    }
                } else if confirmed.is_none() && vad.preview().is_none() {
                    recognizing = None; // Speech resumed; drop the result or kill pending curl.
                }
            }
            result = await_job(warmup) => {
                if let Some((index, _)) = warming.take()
                    && let Some(cache) = fillers.as_mut()
                    && let Ok(pcm) = result
                {
                    cache.cache(index, pcm);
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
                if let Some(delivery) = delivering.take() {
                    let played = timings.sent(id, delivery.turn, pending.as_mut().and_then(|reply| reply.timing.as_mut()));
                    if interaction.barge_in {
                        follow_up.resolve(id, played);
                        for capture in [confirmed.as_mut(), queued.as_mut()].into_iter().flatten() {
                            capture.follow_up.resolve(id, played);
                        }
                        if let Some(id) = id {
                            interrupted = false; // The caller's interruption reached the agent.
                            unanswered = played.is_none().then_some(id);
                        }
                    }
                }
            }
            reply = replies.recv(), if audio.error_frames == 0 && pending.is_none() => {
                let Some(mut reply) = reply else { bail!("call reply queue closed") };
                audio.reply_words = EchoWords::default();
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
            result = await_job(speech) => {
                let words = rendering.take().and_then(|(_, words)| words);
                let result = result.and_then(|pcm| {
                    anyhow::ensure!(!pcm.is_empty(), "no decoded speech audio");
                    Ok(Playback { pcm: pcm.into(), offset: 0, words })
                });
                let Some(reply) = pending.as_mut() else {
                    bail!("call speech rendered without a pending reply");
                };
                if result.is_ok() && !reply.started {
                    if !interaction.barge_in {
                        vad.discard_utterance();
                        if confirmed.is_none() { recognizing = None; }
                        reply.started = true;
                    }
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

    fn interactive(call_filler: bool) -> Options {
        Options {
            interaction: Interaction {
                barge_in: true,
                call_filler,
            },
            reporter: timing::Reporter::default(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn resumption_joins_unsent_audio_or_marks_the_already_sent_turn() {
        for already_sent in [false, true] {
            let (mic, _out) = async_channel::unbounded();
            let (input, speaker) = async_channel::bounded(4);
            let (_tx, rx) = mpsc::channel(1);
            let (started, mut requests) = mpsc::unbounded_channel();
            let (deliver, mut delivered) = mpsc::unbounded_channel();
            let worker = tokio::spawn(run(
                mic,
                speaker,
                rx,
                move |wav| {
                    let (ready, result) = oneshot::channel();
                    started.send((wav, ready)).unwrap();
                    async move { Ok(result.await?) }
                },
                move |text: Result<String>| {
                    deliver.send(text.unwrap()).unwrap();
                    async { Ok(Some(MessageId::parse("m7").unwrap())) }
                },
                |_| async { bail!("unexpected reply") },
                interactive(false),
            ));
            utterance(&input, 1400).await;
            let (_, first) = requests.recv().await.unwrap();
            // First VAD end already confirmed, regardless of whether ATM has the text.
            sleep(END_PAUSE - PREVIEW_PAUSE + 2 * PLAYOUT_FRAME).await;
            if already_sent {
                first.send("first half".into()).unwrap();
                assert_eq!(delivered.recv().await.as_deref(), Some("first half"));
            } else {
                assert!(delivered.try_recv().is_err());
                assert!(!first.is_closed());
                // Keep the preview result pending until the new utterance is recognized.
                utterance(&input, 750).await;
                assert!(
                    first.is_closed(),
                    "resumption must abandon the short preview"
                );
            }
            if already_sent {
                utterance(&input, 750).await;
            }
            let (wav, second) = timeout(END_PAUSE, requests.recv()).await.unwrap().unwrap();
            let samples = wav[44..].as_chunks::<2>().0;
            assert_eq!(samples.contains(&1400_i16.to_le_bytes()), !already_sent);
            assert!(samples.contains(&750_i16.to_le_bytes()));
            second.send("resumed words".into()).unwrap();
            let expected = if already_sent {
                "[Continues call message m7.] resumed words"
            } else {
                "resumed words"
            };
            assert_eq!(
                timeout(END_PAUSE, delivered.recv())
                    .await
                    .unwrap()
                    .as_deref(),
                Some(expected)
            );
            assert!(delivered.try_recv().is_err());
            worker.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_reply_answering_the_current_message_ends_its_continuation() {
        for (late_id, answers_current) in [(false, false), (true, false), (true, true)] {
            let (mic, _out) = async_channel::unbounded();
            let (input, speaker) = async_channel::bounded(4);
            let (tx, rx) = mpsc::channel(1);
            let (deliver, mut delivered) = mpsc::unbounded_channel();
            let worker = tokio::spawn(run(
                mic,
                speaker,
                rx,
                |_| async { Ok("caller words".into()) },
                move |text: Result<String>| {
                    let (receipt, result) = oneshot::channel();
                    deliver.send((text.unwrap(), receipt)).unwrap();
                    async move { Ok(Some(result.await?)) }
                },
                |_| async {
                    Ok(std::iter::repeat_n([5000, -5000], WA_FRAME_SAMPLES / 2)
                        .flatten()
                        .collect())
                },
                interactive(false),
            ));
            let m1 = MessageId::parse("m1").unwrap();
            let m2 = MessageId::parse("m2").unwrap();
            utterance(&input, 1400).await;
            let (first, receipt) = delivered.recv().await.unwrap();
            assert_eq!(first, "caller words");
            receipt.send(m1).unwrap();
            utterance(&input, 1400).await;
            let (second, receipt) = delivered.recv().await.unwrap();
            assert_eq!(second, "[Continues call message m1.] caller words");
            let mut receipt = Some(receipt);
            if !late_id {
                receipt.take().unwrap().send(m2).unwrap();
            }
            let (spoken, ack) = oneshot::channel();
            let answers = [Some(m1), answers_current.then_some(m2)]
                .into_iter()
                .flatten();
            tx.send(Reply::new("Earlier answer.".into(), spoken, answers))
                .await
                .unwrap();
            assert_eq!(ack.await.unwrap(), SpeechDisposition::Played);
            utterance(&input, 1400).await;
            if let Some(receipt) = receipt {
                // The third half has already resumed before the second send prints its ID.
                sleep(END_PAUSE + Duration::from_millis(100)).await;
                receipt.send(m2).unwrap();
            }
            let (third, _) = timeout(END_PAUSE + Duration::from_millis(200), delivered.recv())
                .await
                .unwrap()
                .unwrap();
            let expected = if answers_current {
                "caller words"
            } else {
                "[Continues call message m2.] caller words"
            };
            assert_eq!(
                third, expected,
                "late_id={late_id} answers_current={answers_current}"
            );
            worker.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ready_reply_preempts_cached_filler_without_waiting_for_its_tail() {
        let (mic, out) = async_channel::unbounded();
        let (input, speaker) = async_channel::bounded(4);
        let (tx, rx) = mpsc::channel(1);
        let (heard, mut delivered) = mpsc::unbounded_channel();
        let worker = tokio::spawn(run(
            mic,
            speaker,
            rx,
            |_| async { Ok("caller words".into()) },
            move |_: Result<String>| {
                heard.send(()).unwrap();
                async { Ok(None) }
            },
            |text: String| async move {
                match text.as_str() {
                    "Mm" | "Let me see" | "One sec" => Ok(vec![1234; 12 * WA_FRAME_SAMPLES]),
                    "Agent reply." => Ok(vec![4321; WA_FRAME_SAMPLES]),
                    _ => bail!("unexpected speech request"),
                }
            },
            interactive(true),
        ));
        utterance(&input, 1400).await;
        delivered.recv().await.unwrap();
        timeout(3 * MIC_FRAME, async {
            while out.recv().await.unwrap() != [1234; WA_FRAME_SAMPLES] {}
        })
        .await
        .unwrap();
        let (spoken, ack) = oneshot::channel();
        tx.send(Reply::new("Agent reply.".into(), spoken, []))
            .await
            .unwrap();
        assert_eq!(out.recv().await.unwrap(), [4321; WA_FRAME_SAMPLES]);
        assert_eq!(ack.await.unwrap(), SpeechDisposition::Played);
        assert_eq!(out.recv().await.unwrap(), [0; WA_FRAME_SAMPLES]);
        worker.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn asks_for_a_repeat_on_possible_echo_but_relays_other_speech() {
        const PUSH: &str = "Shall I push to main?";
        const READ: &str = "Read the next page.";
        for (first, transcript, needs_repeat) in [
            (PUSH, PUSH, true),
            (PUSH, "Don't push to main.", true),
            (READ, "Don't read the next page.", true),
            (READ, "No, find another chapter.", false),
            (READ, "Unplayed phantom voices drift.", false),
        ] {
            let (mic, out) = async_channel::unbounded();
            let (input, speaker) = async_channel::bounded(4);
            let (tx, rx) = mpsc::channel(1);
            let (agent, mut messages) = mpsc::unbounded_channel();
            let worker = tokio::spawn(run(
                mic,
                speaker,
                rx,
                move |_| async move { Ok(transcript.into()) },
                move |text: Result<String>| {
                    agent.send(text.unwrap()).unwrap();
                    async { Ok(Some(MessageId::parse("m1").unwrap())) }
                },
                move |text: String| async move {
                    let pcm = if text == first {
                        vec![5000; 50 * WA_FRAME_SAMPLES]
                    } else {
                        vec![6000; 20 * WA_FRAME_SAMPLES]
                    };
                    Ok(pcm)
                },
                interactive(false),
            ));
            let (spoken, ack) = oneshot::channel();
            tx.send(Reply::new(
                format!("{first} Unplayed phantom voices drift."),
                spoken,
                [],
            ))
            .await
            .unwrap();
            while out.recv().await.unwrap() != [5000; WA_FRAME_SAMPLES] {}
            // Deliberately dissimilar PCM simulates leakage that passed the waveform
            // gate; only the transcribed words can identify this false cut.
            for _ in 0..10 {
                let frame = (0..PLAYOUT_SAMPLES)
                    .map(|i| if i % 2 == 0 { 3000 } else { -3000 })
                    .collect();
                input.send(frame).await.unwrap();
                sleep(PLAYOUT_FRAME).await;
            }
            assert_eq!(ack.await.unwrap(), SpeechDisposition::Interrupted);
            while out.try_recv().is_ok() {}
            assert_eq!(out.recv().await.unwrap(), [0; WA_FRAME_SAMPLES]);
            if needs_repeat {
                timeout(END_PAUSE + 3 * MIC_FRAME, async {
                    for i in 0..ERROR_FRAMES {
                        loop {
                            let frame = out.recv().await.unwrap();
                            if frame != [0; WA_FRAME_SAMPLES] {
                                assert_eq!(frame, tone_frame(260., 4000., i, ERROR_FRAMES));
                                break;
                            }
                        }
                    }
                })
                .await
                .expect("possible echo should cue the caller to repeat");
                assert_eq!(out.recv().await.unwrap(), [0; WA_FRAME_SAMPLES]);
                assert!(
                    messages.try_recv().is_err(),
                    "possible echo must not be relayed"
                );
                utterance(&input, 1400).await; // Whisper returns the same words after the tone.
            }
            assert_eq!(
                timeout(END_PAUSE + Duration::from_millis(200), messages.recv())
                    .await
                    .unwrap()
                    .unwrap(),
                format!("[Caller interrupted the spoken reply.] {transcript}")
            );
            worker.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_mic_does_not_delay_text_fallback_on_synthesis_failure() {
        let (mic, out) = async_channel::bounded(1);
        mic.try_send(vec![0; WA_FRAME_SAMPLES]).unwrap();
        let (_input, speaker) = async_channel::bounded(1);
        let (tx, rx) = mpsc::channel(1);
        let worker = tokio::spawn(run(
            mic,
            speaker,
            rx,
            |_| async { bail!("unexpected recognition") },
            |_| async { bail!("unexpected transcript delivery") },
            |_| async { bail!("fake synthesis failure") },
            interactive(false),
        ));
        let result = timeout(Duration::from_secs(10), async {
            let (spoken, ack) = oneshot::channel();
            tx.send(Reply::new("Use text instead.".into(), spoken, []))
                .await
                .unwrap();
            assert!(
                ack.await.is_err(),
                "failed speech must permit text fallback"
            );
            assert!(
                out.is_full(),
                "fallback must not depend on draining the mic"
            );
            assert_eq!(out.recv().await.unwrap(), [0; WA_FRAME_SAMPLES]);
            for index in 0..ERROR_FRAMES {
                assert_eq!(
                    out.recv().await.unwrap(),
                    tone_frame(260., 4000., index, ERROR_FRAMES)
                );
            }
        })
        .await;
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        result.expect("text fallback stalled behind the full mic");
    }

    #[tokio::test(start_paused = true)]
    async fn backpressure_after_a_cut_does_not_start_replies_over_the_caller() {
        const REPLIES: [&str; 4] = [
            "Initial answer.",
            "Next reply.",
            "Third reply.",
            "Last reply.",
        ];
        let (mic, out) = async_channel::bounded(1);
        let (input, speaker) = async_channel::bounded(1);
        let (tx, rx) = mpsc::channel(1);
        let (transcript, mut transcripts) = mpsc::unbounded_channel();
        let (rendered, mut renders) = mpsc::unbounded_channel();
        let worker = tokio::spawn(run(
            mic,
            speaker,
            rx,
            |_| async { Ok("Please check another detail.".into()) },
            move |text: Result<String>| {
                transcript.send(text.unwrap()).unwrap();
                async { Ok(Some(MessageId::parse("m2").unwrap())) }
            },
            move |text: String| {
                let index = REPLIES.iter().position(|request| *request == text).unwrap();
                rendered.send(index).unwrap();
                // Long enough for the old loop to cut it again if started over speech.
                let frames = if index <= 1 { 20 } else { 2 };
                async move { Ok(vec![1000 * (index as i16 + 1); frames * WA_FRAME_SAMPLES]) }
            },
            interactive(false),
        ));
        let result = timeout(Duration::from_secs(30), async {
            let send = |text: &str| {
                let (spoken, ack) = oneshot::channel();
                tx.try_send(Reply::new(text.to_owned(), spoken, []))
                    .unwrap();
                ack
            };
            let first = send(REPLIES[0]);
            assert_eq!(renders.recv().await, Some(0));
            while out.recv().await.unwrap() != [1000; WA_FRAME_SAMPLES] {}
            // Distinct from the outgoing waveform, and paced by the input channel.
            let voice = [3000, -3000].repeat(PLAYOUT_SAMPLES / 2);
            for _ in 0..10 {
                input.send(voice.clone()).await.unwrap();
            }
            assert_eq!(first.await.unwrap(), SpeechDisposition::Interrupted);
            let mut second = send(REPLIES[1]);
            assert_eq!(renders.recv().await, Some(1));
            // Keep the mic full across the caller's pause. The bounded speaker
            // paces these silence frames through VAD, including several output slots
            // after VAD releases the pending reply.
            for _ in 0..PAUSE_FRAMES + 12 {
                input.send(vec![0; PLAYOUT_SAMPLES]).await.unwrap();
            }
            assert!(out.is_full());
            assert_eq!(
                transcripts.recv().await.as_deref(),
                Some("[Caller interrupted the spoken reply.] Please check another detail.")
            );
            for _ in 0..10 {
                input.send(voice.clone()).await.unwrap();
            }
            // The SDK can accept audio again, but the caller is already speaking.
            let keep_talking = async {
                for _ in 0..20 {
                    input.send(voice.clone()).await.unwrap();
                }
            };
            tokio::pin!(keep_talking);
            let mut started_while_talking = false;
            loop {
                tokio::select! {
                    () = &mut keep_talking => break,
                    frame = out.recv() => {
                        started_while_talking |= frame.unwrap() == [2000; WA_FRAME_SAMPLES];
                    }
                }
            }
            let disposition = second.try_recv();
            assert!(
                matches!(disposition, Err(oneshot::error::TryRecvError::Empty)),
                "reply was consumed while the caller was already speaking: {disposition:?}"
            );
            assert!(!started_while_talking, "reply started over the caller");
            let continuation = transcripts.recv().await.unwrap();
            assert!(!continuation.starts_with("[Caller interrupted"));
            for _ in 0..20 {
                while out.recv().await.unwrap() != [2000; WA_FRAME_SAMPLES] {}
            }
            assert_eq!(second.await.unwrap(), SpeechDisposition::Played);
            for (index, text) in REPLIES.iter().enumerate().skip(2) {
                let ack = send(text);
                assert_eq!(renders.recv().await, Some(index));
                for _ in 0..2 {
                    while out.recv().await.unwrap() != [1000 * (index as i16 + 1); WA_FRAME_SAMPLES]
                    {
                    }
                }
                assert_eq!(ack.await.unwrap(), SpeechDisposition::Played);
            }
        })
        .await;
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        result.expect("replies after a cut did not finish playing");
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
