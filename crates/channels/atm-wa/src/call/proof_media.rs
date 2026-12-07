//! Finite PCM driver retained for the step-0 SDK codec gates, not used in live calls.

use super::*;
use tokio::time::sleep_until;
use whatsapp_rust::voip::AudioFormat;

pub(super) const CALL_AUDIO: AudioFormat = AudioFormat::OPUS_16KHZ_60MS;
pub(super) const CAPTURE: Duration = Duration::from_secs(10);
pub(super) const CAPTURE_SAMPLES: usize = WA_SAMPLE_RATE as usize * CAPTURE.as_secs() as usize;
pub(super) const CAPTURE_FRAMES: usize = CAPTURE_SAMPLES / PLAYOUT_SAMPLES;
pub(super) const MIC_FRAMES: u32 = CAPTURE.as_millis().div_ceil(MIC_FRAME.as_millis()) as u32;

pub(super) async fn feed_mic(mic: Sender<Vec<i16>>) -> u32 {
    let start = Instant::now();
    let mut queued = 0;
    for index in 0..MIC_FRAMES {
        sleep_until(start + MIC_FRAME * index).await;
        let tone = BEEPS.get(index as usize).copied().flatten();
        match mic.try_send(beep_frame(tone)) {
            Ok(()) => queued += 1,
            Err(async_channel::TrySendError::Closed(_)) => break,
            Err(async_channel::TrySendError::Full(_)) => (),
        }
    }
    queued
}

pub(super) struct Capture {
    pub pcm: Vec<i16>,
    pub received: usize,
    pub nonzero: usize,
    pub wrong_size: usize,
}

impl Capture {
    pub fn levels(&self) -> (u16, f64) {
        let peak = self
            .pcm
            .iter()
            .map(|sample| sample.unsigned_abs())
            .max()
            .unwrap_or(0);
        let power: u64 = self
            .pcm
            .iter()
            .map(|s| u64::from(s.unsigned_abs()).pow(2))
            .sum();
        (peak, (power as f64 / self.pcm.len() as f64).sqrt())
    }
}

pub(super) async fn capture(speaker: &Receiver<Vec<i16>>) -> Capture {
    let mut result = Capture {
        pcm: vec![0; CAPTURE_SAMPLES],
        received: 0,
        nonzero: 0,
        wrong_size: 0,
    };
    let start = Instant::now();
    for (index, chunk) in result.pcm.chunks_mut(PLAYOUT_SAMPLES).enumerate() {
        sleep_until(start + PLAYOUT_FRAME * (index as u32 + 1)).await;
        if let Ok(frame) = speaker.try_recv() {
            result.received += 1;
            result.wrong_size += usize::from(frame.len() != chunk.len());
            let count = chunk.len().min(frame.len());
            chunk[..count].copy_from_slice(&frame[..count]);
            result.nonzero += usize::from(chunk[..count].iter().any(|&sample| sample != 0));
        }
    }
    result
}
