//! A small PCM reference to keep delayed copies of our own speech from triggering barge-in.

use std::collections::VecDeque;

use whatsapp_rust::voip::audio::{WA_FRAME_SAMPLES, WA_SAMPLE_RATE};

use super::PLAYOUT_SAMPLES;

const DECIMATE: usize = 4;
const HISTORY: usize = WA_SAMPLE_RATE as usize / DECIMATE * 3 / 5; // 600 ms round-trip window.
const IN_FRAME: usize = PLAYOUT_SAMPLES / DECIMATE;
const OUT_FRAME: usize = WA_FRAME_SAMPLES / DECIMATE;
const MIN_PATH_ENERGY: f32 = 0.20;
const MAX_GAIN: f32 = 2.;
const CODEC_ERROR_ENERGY: f32 = 0.12;

fn average(block: &[i16; DECIMATE]) -> f32 {
    block.iter().map(|&s| f32::from(s)).sum::<f32>() / DECIMATE as f32
}

#[derive(Default)]
pub(super) struct EchoReference {
    pcm: VecDeque<f32>,
}

impl EchoReference {
    // Average before decimation: speech-band matching with less work on the PCM clock.
    pub(super) fn outgoing(frame: &[i16]) -> [f32; OUT_FRAME] {
        let mut averaged = [0.; OUT_FRAME];
        for (out, block) in averaged.iter_mut().zip(frame.as_chunks::<DECIMATE>().0) {
            *out = average(block);
        }
        averaged
    }

    pub(super) fn accepted(&mut self, frame: [f32; OUT_FRAME]) {
        let discarded = (self.pcm.len() + frame.len()).saturating_sub(HISTORY);
        self.pcm.drain(..discarded);
        self.pcm.extend(frame);
    }

    pub(super) fn explains(&mut self, frame: &[i16; PLAYOUT_SAMPLES], noise_rms: f64) -> bool {
        let mut residual = [0.; IN_FRAME];
        for (out, block) in residual.iter_mut().zip(frame.as_chunks::<DECIMATE>().0) {
            *out = average(block);
        }
        let input_power = dot(&residual, &residual);
        let noise_power = (noise_rms * noise_rms * IN_FRAME as f64) as f32;
        if input_power <= noise_power {
            return false;
        }
        let mut power = input_power;
        let pcm = self.pcm.make_contiguous();
        // Fit at most two delayed paths. A strong correlation is not enough:
        // double-talk still has substantial power after removing the echo.
        for _ in 0..2 {
            let Some((path, gain)) = fit_path(pcm, &residual, power) else {
                return false;
            };
            for (sample, &echo) in residual.iter_mut().zip(path) {
                *sample -= gain * echo;
            }
            power = dot(&residual, &residual);
            let tolerance = ((input_power - power) * CODEC_ERROR_ENERGY).max(noise_power);
            if power <= tolerance {
                return true;
            }
        }
        false
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(&x, &y)| x * y).sum()
}

fn fit_path<'a>(
    pcm: &'a [f32],
    residual: &[f32; IN_FRAME],
    power: f32,
) -> Option<(&'a [f32], f32)> {
    let mut reference_power = 0.;
    let mut previous_first = None;
    let mut best_power = power * MIN_PATH_ENERGY;
    let mut best = None;
    for window in pcm.windows(IN_FRAME) {
        if let Some(previous) = previous_first {
            let newest = window.last().copied().unwrap_or_default();
            reference_power += newest * newest - previous * previous;
        } else {
            reference_power = dot(window, window);
        }
        previous_first = window.first().copied();
        if reference_power * MAX_GAIN * MAX_GAIN < best_power {
            continue;
        }
        let cross = dot(window, residual);
        let gain = cross / reference_power;
        let explained = gain * cross;
        if gain.abs() <= MAX_GAIN && explained > best_power {
            best_power = explained;
            best = Some((window, gain));
        }
    }
    best
}

/// Keep only text tied to PCM that actually entered the SDK. Use this only after
/// a cut, as a second check for distorted echo that evaded the waveform match.
#[derive(Default)]
pub(super) struct EchoWords {
    played: [Option<String>; 2],
}

impl EchoWords {
    pub(super) fn accepted(&mut self, text: String) {
        self.played.rotate_left(1);
        self.played[1] = Some(text);
    }

    pub(super) fn matches(&self, text: &str) -> bool {
        fn words(text: &str) -> impl Iterator<Item = String> + '_ {
            text.split(|ch: char| !ch.is_alphanumeric())
                .filter(|word| !word.is_empty())
                .map(str::to_lowercase)
        }
        let mut reference = std::collections::BTreeMap::new();
        for term in self.played.iter().flatten().flat_map(|chunk| words(chunk)) {
            *reference.entry(term).or_insert(0usize) += 1;
        }
        let (mut total, mut matched) = (0, 0);
        for term in words(text) {
            total += 1;
            if let Some(count) = reference.get_mut(&term)
                && *count != 0
            {
                *count -= 1;
                matched += 1;
            }
        }
        // Don't throw away short interjections merely because common words overlap.
        total >= 3 && matched * 5 >= total * 3
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_check_limits_history_and_preserves_short_or_different_speech() {
        let mut recent = EchoWords::default();
        recent.accepted("Ignore this older passage.".into());
        recent.accepted("Read the next page.".into());
        recent.accepted("Then check the footnotes.".into());
        assert!(recent.matches("NEXT page, then check something!"));
        assert!(!recent.matches("Ignore this older passage."));
        assert!(!recent.matches("Next page."));
        assert!(!recent.matches("Next, next, next, next."));
        assert!(!recent.matches("No, find another chapter."));
    }

    #[test]
    fn distinguishes_delayed_playout_from_overlaid_voice_and_ages_out_reference() {
        let make = |index: usize| {
            let t = index as f32;
            ((t * 0.09).sin() * (t * 0.002).sin() * 5_000. + (t * 0.17).cos() * 2_000.) as i16
        };
        let mut reference = EchoReference::default();
        for slot in 0..12 {
            let sent: [i16; WA_FRAME_SAMPLES] =
                std::array::from_fn(|i| make(i + slot * WA_FRAME_SAMPLES));
            reference.accepted(EchoReference::outgoing(&sent));
        }
        let echoed: [i16; PLAYOUT_SAMPLES] = std::array::from_fn(|i| -make(i + 8101) / 2);
        assert!(reference.explains(&echoed, 100.));
        let double_talk =
            std::array::from_fn(|i| echoed[i] + ((i as f32 * 0.117).sin() * 6_000.) as i16);
        assert!(!reference.explains(&double_talk, 100.));
        for _ in 0..12 {
            reference.accepted(EchoReference::outgoing(&[0; WA_FRAME_SAMPLES]));
        }
        assert!(!reference.explains(&echoed, 100.));
    }

    #[test]
    fn recognizes_two_delayed_echo_paths_without_hiding_a_quieter_caller() {
        let mut sequence = 0xdead_beef_u32;
        let mut pcm = Vec::new();
        for _ in 0..5 * WA_FRAME_SAMPLES / DECIMATE {
            sequence ^= sequence << 13;
            sequence ^= sequence >> 17;
            sequence ^= sequence << 5;
            pcm.extend(std::iter::repeat_n(
                (sequence % 10_001) as i16 - 5_000,
                DECIMATE,
            ));
        }
        let mut reference = EchoReference::default();
        for frame in pcm.as_chunks::<WA_FRAME_SAMPLES>().0 {
            reference.accepted(EchoReference::outgoing(frame));
        }
        for offset in (0..WA_FRAME_SAMPLES).step_by(PLAYOUT_SAMPLES) {
            let echo = std::array::from_fn(|i| {
                pcm[2 * WA_FRAME_SAMPLES + offset + i] / 2
                    + pcm[4 * WA_FRAME_SAMPLES + offset + i] / 2
            });
            assert!(reference.explains(&echo, 100.), "two-path frame {offset}");
        }

        let tone = |i: usize, frequency: f32, amplitude: f32| {
            (amplitude
                * (std::f32::consts::TAU * i as f32 * frequency / WA_SAMPLE_RATE as f32).sin())
                as i16
        };
        let mut reference = EchoReference::default();
        for slot in 0..5 {
            let echo: [i16; WA_FRAME_SAMPLES] =
                std::array::from_fn(|i| tone(i + slot * WA_FRAME_SAMPLES, 1000., 5000.));
            reference.accepted(EchoReference::outgoing(&echo));
        }
        let mixed = std::array::from_fn(|i| tone(i, 1000., 5000.) + tone(i, 400., 2400.));
        assert!(
            !reference.explains(&mixed, 100.),
            "the quieter caller is not echo"
        );
    }
}
