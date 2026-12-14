//! Speech configuration and a bounded Ogg reader for single-stream Opus responses.

use std::{
    collections::VecDeque,
    fmt::Display,
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use opus::{Channels, Decoder};
use serde::Deserialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::OnceCell,
    time::timeout,
};
use whatsapp_rust::voip::audio::WA_SAMPLE_RATE;

use crate::{
    atm,
    config::Route,
    voice::{curl, shared_config_path, validate_service_url},
};

const SPEAK_TIMEOUT: Duration = Duration::from_secs(90);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HEALTH_BYTES: usize = 64 * 1024;
const DEFAULT_VOICE: &str = "default";
const MAX_REPLY_BYTES: usize = 64 * 1024;
// The server rejects >5000 characters and returns only complete files. Use smaller
// requests to bound the wait to the start of playback as well as the decoded audio size.
const CHUNK_CHARS: usize = 1200;
const MIN_FIRST_CHUNK_WORDS: usize = 3;
const FIRST_CHUNK_WORDS: usize = 8;

const MAX_OGG_BYTES: usize = 4 * 1024 * 1024;
const MAX_PCM_SAMPLES: usize = 180 * WA_SAMPLE_RATE as usize;
const MAX_PACKET_BYTES: usize = 64 * 1024;
const MAX_FRAME: usize = (WA_SAMPLE_RATE * 120 / 1000) as usize;
// RFC 7845: regardless of the original sampling rate, granules and pre-skip use 48 kHz.
const GRANULE_STEP: u64 = (48_000 / WA_SAMPLE_RATE) as u64;

#[derive(Clone, Debug, Deserialize)]
pub struct SpeakConfig {
    url: String,
    voice: Option<String>,
    #[serde(rename = "voices")]
    _voices: Option<Vec<String>>, // Seat selections are checked against the server's list.
}

impl SpeakConfig {
    pub fn load_atm() -> Option<Self> {
        let path = shared_config_path();
        let reason = match Self::load(&path) {
            Ok(Some(config)) => return Some(config),
            Ok(None) => "no [speak] table".to_owned(),
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                "ATM config file is missing".to_owned()
            }
            Err(error) => format!("{error:#}"),
        };
        eprintln!(
            "atm-wa: call speech off; replies fall back to text: {} ({path:?})",
            reason.lines().next().unwrap_or_default()
        );
        None
    }

    pub(super) fn load(path: &Path) -> Result<Option<Self>> {
        let text = fs::read_to_string(path).context("read ATM config")?;
        Self::parse(&text)
    }

    fn parse(text: &str) -> Result<Option<Self>> {
        let mut settings: toml::Table = toml::from_str(text).context("invalid ATM TOML config")?;
        let Some(table) = settings.remove("speak") else {
            return Ok(None);
        };
        let config: Self = table.try_into().context("invalid [speak] settings")?;
        validate_service_url("speak", &config.url)?;
        ensure!(
            config.voice.as_deref().is_none_or(|voice| !voice.is_empty()
                && voice.bytes().all(|byte| byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || byte == b'-')),
            "[speak].voice must be nonempty and use only lowercase ASCII letters, digits or hyphens"
        );
        Ok(Some(config))
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.url.trim_end_matches('/'))
    }
}

/// A fresh seat read and voice check for each call, shared by that call's replies only.
pub struct CallSpeech {
    config: Option<Arc<SpeakConfig>>,
    atm: PathBuf,
    agent: String,
    voice: OnceCell<String>,
}

impl CallSpeech {
    pub fn new(config: Option<Arc<SpeakConfig>>, atm: &Path, route: &Route) -> Self {
        Self {
            config,
            atm: atm.to_owned(),
            agent: route.agent.clone(),
            voice: OnceCell::new(),
        }
    }

    async fn checked_voice(&self) -> &str {
        self.voice
            .get_or_init(|| select_voice(self.config.as_deref(), &self.atm, &self.agent))
            .await
    }

    pub async fn prepare(&self) {
        self.checked_voice().await;
    }

    pub async fn synthesize(&self, text: &str) -> Result<Vec<i16>> {
        let config = self
            .config
            .as_deref()
            .context("no valid [speak] in ATM's config.toml")?;
        synthesize(config, self.checked_voice().await, text).await
    }
}

fn selected(voice: &str, reason: impl Display) -> String {
    eprintln!("atm-wa: call: speech voice {voice:?} ({reason})");
    voice.to_owned()
}

async fn select_voice(config: Option<&SpeakConfig>, atm_path: &Path, agent: &str) -> String {
    let (seat, seat_issue) = match atm::seat_voice(atm_path, agent).await {
        Ok(Some(voice)) => (Some(voice), None),
        Ok(None) => (None, Some("seat voice unset".into())),
        Err(error) => (None, Some(format!("seat voice lookup failed: {error:#}"))),
    };
    let Some(config) = config else {
        return selected(
            DEFAULT_VOICE,
            format_args!(
                "speech disabled; {}",
                seat_issue.as_deref().unwrap_or("seat voice not used")
            ),
        );
    };
    let fallback = config.voice.as_deref().unwrap_or(DEFAULT_VOICE);
    if seat.as_deref() == Some(DEFAULT_VOICE) {
        return selected(
            DEFAULT_VOICE,
            "seat voice; built-in voice needs no /health check",
        );
    }
    if seat.is_none() && fallback == DEFAULT_VOICE {
        return selected(
            DEFAULT_VOICE,
            format_args!(
                "{}; no named [speak] voice",
                seat_issue.as_deref().unwrap_or("no seat voice")
            ),
        );
    }
    // One health snapshot for both candidates. If it fails, neither named voice is verified.
    let voices = match listed_voices(config).await {
        Ok(voices) => voices,
        Err(_) => {
            return selected(
                DEFAULT_VOICE,
                format_args!(
                    "{}; speech /health check failed",
                    seat_issue
                        .as_deref()
                        .unwrap_or("seat voice could not be verified")
                ),
            );
        }
    };
    if let Some(voice) = seat
        .as_deref()
        .filter(|voice| voices.iter().any(|name| name == *voice))
    {
        return selected(voice, "seat voice listed by /health");
    }
    let seat_reason = seat_issue
        .as_deref()
        .unwrap_or("seat voice not listed by /health");
    if fallback != DEFAULT_VOICE && voices.iter().any(|name| name == fallback) {
        return selected(
            fallback,
            format_args!("[speak] voice listed by /health; {seat_reason}"),
        );
    }
    let fallback_reason = if fallback == DEFAULT_VOICE {
        "no named [speak] voice"
    } else {
        "[speak] voice not listed by /health"
    };
    selected(
        DEFAULT_VOICE,
        format_args!("{seat_reason}; {fallback_reason}"),
    )
}

pub(super) async fn listed_voices(config: &SpeakConfig) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Health {
        voices: Vec<String>,
    }

    let mut request = curl();
    request.arg("--").arg(config.endpoint("/health"));
    let body = timeout(
        HEALTH_TIMEOUT,
        read_response(request, b"", MAX_HEALTH_BYTES),
    )
    .await
    .context("speech /health timed out")??;
    let response: Health =
        serde_json::from_slice(&body).context("invalid speech /health voice list")?;
    Ok(response.voices)
}

fn speech_request(config: &SpeakConfig) -> Command {
    let mut command = curl();
    command
        .args([
            "--header",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
            "--",
        ])
        .arg(config.endpoint("/v1/audio/speech"));
    command
}

fn trim_closers(text: &str) -> &str {
    text.trim_end_matches(['"', '\'', '”', '’', '»', ')', ']'])
}

fn ends_sentence(text: &str) -> bool {
    trim_closers(text).ends_with(['.', '!', '?', '…', '。', '！', '？', '।', '॥'])
}

fn safe_opening_word_end(word: &str) -> bool {
    let Some(stem) = trim_closers(word).strip_suffix('.') else {
        return true;
    };
    let stem = stem.trim_start_matches(['"', '\'', '“', '‘', '«', '(', '[']);
    // Don't end the opening clip on an initial or a common abbreviation.
    // This is a conservative hint, not sentence parsing.
    const ABBREVIATIONS: &[&str] = &[
        "dr", "mr", "mrs", "ms", "prof", "jr", "sr", "st", "vs", "etc", "a.m", "p.m", "e.g", "i.e",
    ];
    !(matches!(stem.as_bytes(), [letter] if letter.is_ascii_alphabetic())
        || ABBREVIATIONS.contains(&stem.to_ascii_lowercase().as_str()))
}

fn first_chunk_end(head: &str) -> Option<usize> {
    let mut word_start = None;
    let mut word_has_text = false;
    let mut words = 0;
    let mut last_safe_end = None;
    for (end, ch) in head.char_indices() {
        if matches!(ch, '—' | '，' | '、')
            && words + usize::from(word_has_text) >= MIN_FIRST_CHUNK_WORDS
        {
            return Some(end + ch.len_utf8());
        }
        if !ch.is_whitespace() {
            word_start.get_or_insert(end);
            word_has_text |= ch.is_alphanumeric();
        } else if let Some(start) = word_start.take() {
            let word = head.get(start..end)?;
            // Check ordinary commas and dashes at word boundaries, not inside numbers
            // or hyphenated words. Ignore punctuation-only tokens when counting words.
            if word_has_text {
                words += 1;
                if words >= MIN_FIRST_CHUNK_WORDS && safe_opening_word_end(word) {
                    last_safe_end = Some(end);
                    if ends_sentence(word) || trim_closers(word).ends_with(',') {
                        return last_safe_end;
                    }
                }
                if words == FIRST_CHUNK_WORDS {
                    return last_safe_end;
                }
            } else if words >= MIN_FIRST_CHUNK_WORDS && matches!(word, "-" | "–") {
                return Some(end);
            }
            word_has_text = false;
        }
    }
    None
}

fn last_sentence_end(head: &str, next: char) -> Option<usize> {
    // Check word ends so a dot within a decimal, URL or filename is not a break.
    let word_ends = head
        .char_indices()
        .rev()
        .filter_map(|(i, ch)| ch.is_whitespace().then_some(i));
    next.is_whitespace()
        .then_some(head.len())
        .into_iter()
        .chain(word_ends)
        .find(|&end| head.get(..end).is_some_and(ends_sentence))
}

pub(super) fn chunks(text: &str) -> Result<VecDeque<String>> {
    ensure!(
        text.len() <= MAX_REPLY_BYTES,
        "reply exceeds speech size limit"
    );
    let mut remaining = text.trim();
    ensure!(!remaining.is_empty(), "reply has no text to speak");
    let mut chunks = VecDeque::new();
    while !remaining.is_empty() {
        let overflow = remaining.char_indices().nth(CHUNK_CHARS);
        let head = remaining
            .get(..overflow.map_or(remaining.len(), |(limit, _)| limit))
            .context("invalid speech chunk boundary")?;
        let end = if chunks.is_empty()
            && let Some(first) = first_chunk_end(head)
        {
            first // Start speech with a short clause while we synthesize the rest.
        } else if let Some((limit, next)) = overflow {
            // Separate synthesis requests create an audible pause. Prefer a sentence
            // end, then a word break, then the UTF-8-safe limit for an unbroken word.
            last_sentence_end(head, next)
                .or_else(|| next.is_whitespace().then_some(limit))
                .or_else(|| head.rfind(char::is_whitespace))
                .unwrap_or(limit)
        } else {
            remaining.len()
        };
        let (chunk, rest) = remaining
            .split_at_checked(end)
            .filter(|(chunk, _)| !chunk.is_empty())
            .context("invalid speech chunk boundary")?;
        if overflow.is_none() && !rest.chars().any(char::is_alphanumeric) {
            // Keep a trailing emoji or punctuation with speech instead of asking
            // the server to speak it on its own. Never exceed the hard chunk limit.
            chunks.push_back(remaining.to_owned());
            break;
        }
        chunks.push_back(chunk.trim_end().to_owned());
        remaining = rest.trim_start();
    }
    Ok(chunks)
}

pub(super) async fn synthesize(config: &SpeakConfig, voice: &str, text: &str) -> Result<Vec<i16>> {
    let body = serde_json::to_vec(&serde_json::json!({
        "input": text,
        "voice": voice,
        "response_format": "ogg",
    }))?;
    let ogg = timeout(
        SPEAK_TIMEOUT,
        read_response(speech_request(config), &body, MAX_OGG_BYTES),
    )
    .await
    .context("speech request timed out")??;
    // libopus decoding is CPU work. Keep it off the bridge and call clocks.
    tokio::task::spawn_blocking(move || decode_ogg(&ogg))
        .await
        .context("speech decoder task failed")?
}

async fn read_response(mut command: Command, body: &[u8], limit: usize) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("start speech request")?;
    let mut stdin = child.stdin.take().context("missing speech request pipe")?;
    let mut stdout = child
        .stdout
        .take()
        .context("missing speech response pipe")?
        .take(limit as u64 + 1);
    let ((), response, status) = tokio::try_join!(
        async move { stdin.write_all(body).await.context("write speech request") },
        async {
            let mut response = Vec::new();
            stdout
                .read_to_end(&mut response)
                .await
                .context("read speech response")?;
            ensure!(response.len() <= limit, "speech response too large");
            Ok(response)
        },
        async { child.wait().await.context("wait for speech request") },
    )?;
    ensure!(status.success(), "speech request failed ({status})");
    Ok(response)
}

struct OggPage<'a> {
    flags: u8,
    granule: u64,
    serial: u32,
    sequence: u32,
    lacing: &'a [u8],
    data: &'a [u8],
}

impl<'a> OggPage<'a> {
    fn read(input: &mut &'a [u8]) -> Result<Self> {
        let (header, body) = input
            .split_first_chunk::<27>()
            .context("truncated Ogg page header")?;
        let [b'O', b'g', b'g', b'S', 0, flags, fields @ .., segments] = *header else {
            anyhow::bail!("invalid Ogg capture pattern or version");
        };
        ensure!(flags & !7 == 0, "invalid Ogg page flags");
        // Granule, stream serial, page sequence, then four checksum bytes.
        let truncated = "truncated Ogg page header";
        let (granule, fields) = fields.split_first_chunk::<8>().context(truncated)?;
        let (serial, fields) = fields.split_first_chunk::<4>().context(truncated)?;
        let sequence = fields.first_chunk::<4>().context(truncated)?;
        let (lacing, body) = body
            .split_at_checked(usize::from(segments))
            .context("truncated Ogg lacing table")?;
        let size = lacing.iter().map(|&n| usize::from(n)).sum();
        let (data, rest) = body
            .split_at_checked(size)
            .context("truncated Ogg page body")?;
        *input = rest;
        Ok(Self {
            flags,
            granule: u64::from_le_bytes(*granule),
            serial: u32::from_le_bytes(*serial),
            sequence: u32::from_le_bytes(*sequence),
            lacing,
            data,
        })
    }
}

pub(super) fn decode_ogg(mut input: &[u8]) -> Result<Vec<i16>> {
    ensure!(
        input.len() <= MAX_OGG_BYTES,
        "Ogg speech response too large"
    );
    let header = OggPage::read(&mut input)?;
    ensure!(
        header.flags == 2 && header.granule == 0 && header.sequence == 0,
        "missing Ogg Opus start page"
    );
    let ([_], Some([1, 1 | 2, skip_lo, skip_hi, _, _, _, _, gain_lo, gain_hi, 0])) =
        (header.lacing, header.data.strip_prefix(b"OpusHead"))
    else {
        anyhow::bail!("unsupported Ogg Opus header (expected mono or stereo mapping family 0)");
    };
    let skip =
        usize::from(u16::from_le_bytes([*skip_lo, *skip_hi])).div_ceil(GRANULE_STEP as usize);
    let gain = i16::from_le_bytes([*gain_lo, *gain_hi]);
    let mut decoder =
        Decoder::new(WA_SAMPLE_RATE, Channels::Mono).context("create Opus decoder")?;
    decoder
        .set_gain(i32::from(gain))
        .context("set Opus output gain")?;
    let mut pcm = Vec::new();
    let mut packet = Vec::new();
    let mut samples = [0; MAX_FRAME];
    let mut sequence = 1u32;
    let mut tagged = false;
    let mut continued = false;
    let mut ended = false;
    while !input.is_empty() {
        let page = OggPage::read(&mut input)?;
        ensure!(
            !ended && page.serial == header.serial && page.sequence == sequence,
            "expected contiguous pages from one Ogg stream"
        );
        ensure!(
            page.flags & 2 == 0 && (page.flags & 1 != 0) == continued,
            "invalid Ogg packet continuation"
        );
        sequence = sequence.wrapping_add(1);
        let before = pcm.len();
        let mut data = page.data;
        for &length in page.lacing {
            let (part, rest) = data
                .split_at_checked(usize::from(length))
                .context("truncated Ogg page body")?;
            data = rest;
            ensure!(
                packet.len() + part.len() <= MAX_PACKET_BYTES,
                "oversize Ogg packet"
            );
            packet.extend_from_slice(part);
            continued = length == 255;
            if continued {
                continue;
            }
            if !tagged {
                ensure!(
                    packet.len() >= 16 && packet.starts_with(b"OpusTags"),
                    "missing OpusTags"
                );
                tagged = true;
            } else {
                ensure!(!packet.is_empty(), "empty Opus packet");
                let decoded = decoder
                    .decode(&packet, &mut samples, false)
                    .context("decode Opus speech packet")?;
                ensure!(
                    pcm.len() + decoded <= MAX_PCM_SAMPLES,
                    "speech chunk exceeds three minutes"
                );
                pcm.extend_from_slice(
                    samples
                        .get(..decoded)
                        .context("invalid decoded Opus sample count")?,
                );
            }
            packet.clear();
        }
        if page.flags & 4 != 0 {
            let end = usize::try_from(page.granule.div_ceil(GRANULE_STEP))
                .context("invalid Ogg end granule")?;
            ensure!(
                !continued && before < pcm.len() && before <= end && end <= pcm.len() && skip < end,
                "invalid final Ogg Opus length"
            );
            pcm.truncate(end);
            ended = true;
        }
    }
    ensure!(ended, "Ogg Opus response ended without a final audio page");
    pcm.drain(..skip);
    Ok(pcm)
}

// Ogg test data uses FFmpeg's usual layout (OpusHead, OpusTags, then audio pages), a
// 24 kHz source encoded into ordinary 20 ms Opus packets, and genuine packet lacing/CRC.
#[cfg(test)]
pub(super) fn test_ogg(frequency: f32, frames: u32) -> Vec<u8> {
    fn page(ogg: &mut Vec<u8>, flags: u8, granule: u64, seq: u32, packets: &[&[u8]]) {
        let start = ogg.len();
        let mut lacing = Vec::new();
        for packet in packets {
            lacing.extend(std::iter::repeat_n(255u8, packet.len() / 255));
            lacing.push((packet.len() % 255) as u8);
        }
        ogg.extend_from_slice(b"OggS\0");
        ogg.push(flags);
        ogg.extend_from_slice(&granule.to_le_bytes());
        ogg.extend_from_slice(&42u32.to_le_bytes());
        ogg.extend_from_slice(&seq.to_le_bytes());
        ogg.extend_from_slice(&[0; 4]);
        ogg.push(lacing.len().try_into().unwrap());
        ogg.extend_from_slice(&lacing);
        for packet in packets {
            ogg.extend_from_slice(packet);
        }
        let mut crc = 0u32;
        for &byte in &ogg[start..] {
            crc ^= u32::from(byte) << 24;
            for _ in 0..8 {
                crc = (crc << 1)
                    ^ if (crc & 0x8000_0000) != 0 {
                        0x04c1_1db7
                    } else {
                        0
                    };
            }
        }
        ogg[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
    }

    let mut ogg = Vec::new();
    let mut encoder = opus::Encoder::new(24_000, Channels::Mono, opus::Application::Audio).unwrap();
    let skip = (encoder.get_lookahead().unwrap() * 2) as u16;
    let mut head = b"OpusHead\x01\x01".to_vec();
    head.extend_from_slice(&skip.to_le_bytes());
    head.extend_from_slice(&24_000u32.to_le_bytes());
    head.extend_from_slice(&[0; 3]);
    page(&mut ogg, 2, 0, 0, &[&head]);
    page(&mut ogg, 0, 0, 1, &[b"OpusTags\x04\0\0\0test\0\0\0\0"]);
    for (sequence, first) in (0..frames).step_by(50).enumerate() {
        let end = (first + 50).min(frames);
        let packets: Vec<_> = (first..end)
            .map(|frame| {
                let pcm: Vec<i16> = (frame * 480..(frame + 1) * 480)
                    .map(|s| {
                        (12_000. * (std::f32::consts::TAU * frequency * s as f32 / 24_000.).sin())
                            as i16
                    })
                    .collect();
                encoder.encode_vec(&pcm, 4000).unwrap()
            })
            .collect();
        let last = end == frames;
        let granule = u64::from(end) * 960 - if last { 123 } else { 0 };
        page(
            &mut ogg,
            if last { 4 } else { 0 },
            granule,
            sequence as u32 + 2,
            &packets.iter().map(Vec::as_slice).collect::<Vec<_>>(),
        );
    }
    ogg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_speak_table_config_and_shared_url_rules() {
        assert!(
            SpeakConfig::parse("[transcribe]\nurl = 'http://whisper.example'")
                .unwrap()
                .is_none()
        );
        let config = SpeakConfig::parse(
            "[speak]\nurl = 'https://speech.example/path/'\nvoices = ['ignored']\nfuture_key = true",
        )
        .unwrap()
        .unwrap();
        assert_eq!(config.url, "https://speech.example/path/");
        for invalid in [
            "speak = 42",
            "[speak]",
            "[speak]\nurl = 'file:///speech'",
            "[speak]\nurl = 'https://name@speech.example'",
            "[speak]\nurl = 'https://speech.example#bad'",
            "[speak]\nurl = 'https://speech.example'\nvoices = 3",
        ] {
            assert!(SpeakConfig::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn accepts_only_lowercase_ascii_voice_names() {
        let base = "[speak]\nurl = 'https://speech.example'";
        assert!(SpeakConfig::parse(base).unwrap().unwrap().voice.is_none());
        for name in ["default", "voice-2"] {
            let config = SpeakConfig::parse(&format!("{base}\nvoice = '{name}'"))
                .unwrap()
                .unwrap();
            assert_eq!(config.voice.as_deref(), Some(name));
        }
        for name in ["", "CAPS", "voice_2", "voice/2", "two voices", "voicé"] {
            let error = SpeakConfig::parse(&format!("{base}\nvoice = '{name}'")).unwrap_err();
            assert!(format!("{error:#}").contains("[speak].voice"), "{name}");
        }
        assert!(SpeakConfig::parse(&format!("{base}\nvoice = 2")).is_err());
    }

    #[test]
    fn splits_long_replies_at_word_or_unicode_boundaries() {
        let text = "word ".repeat(1301);
        let chunks = chunks(&text).unwrap();
        assert_eq!(
            chunks.iter().cloned().collect::<Vec<_>>().join(" "),
            text.trim()
        );
        assert!(
            chunks
                .iter()
                .all(|s| s.ends_with("word") && s.chars().count() <= CHUNK_CHARS)
        );
        let text = "貝".repeat(5002);
        let chunks = super::chunks(&text).unwrap();
        assert_eq!(chunks.iter().cloned().collect::<String>(), text);
        assert!(
            chunks
                .iter()
                .all(|s| !s.is_empty() && s.chars().count() <= CHUNK_CHARS)
        );
        assert!(super::chunks(" \n\t").is_err());
    }

    #[test]
    fn starts_at_the_first_clause_or_eighth_word() {
        for (text, first, rest) in [
            ("If it helps, read on.", "If it helps,", "read on."),
            (
                "Read this first—then go on.",
                "Read this first—",
                "then go on.",
            ),
            (
                "Read this first - then go on.",
                "Read this first -",
                "then go on.",
            ),
            (
                "- Count 1,200 blue-green seeds, then go on.",
                "- Count 1,200 blue-green seeds,",
                "then go on.",
            ),
            (
                "One two\tthree four five six seven eight nine, then ten.",
                "One two\tthree four five six seven eight",
                "nine, then ten.",
            ),
        ] {
            assert_eq!(chunks(text).unwrap(), [first, rest], "{text}");
        }
        assert_eq!(
            chunks("I'll read the next page.").unwrap(),
            ["I'll read the next page."]
        );
    }

    #[test]
    fn opening_boundary_skips_abbreviations_list_numbers_and_bare_punctuation() {
        for first in [
            "Dr. Smith will call…",
            "1. Open the file now.",
            "Call me at 3 p.m. tomorrow.",
            "? I did not see it.",
            "— Read the next page.",
        ] {
            let text = format!("{first} Next sentence.");
            assert_eq!(chunks(&text).unwrap(), [first, "Next sentence."], "{text}");
        }
        for text in [
            "... okay then. Next sentence.",
            "? ! ... ? ! ... ? ! Read on.",
            "Yes, I can help.",
        ] {
            assert_eq!(chunks(text).unwrap(), [text]);
        }
        let text = "One two three four five six seven Dr. Smith continues.";
        assert_eq!(
            chunks(text).unwrap(),
            ["One two three four five six seven", "Dr. Smith continues."]
        );
    }

    #[test]
    fn keeps_letterless_trailing_text_with_the_spoken_piece() {
        for text in ["I can read it right now. 👍", "We can do that today.   ..."] {
            assert_eq!(chunks(text).unwrap(), [text]);
        }
        let text = format!("{}...", "word ".repeat(FIRST_CHUNK_WORDS));
        assert_eq!(chunks(&text).unwrap(), [text]);
    }

    #[test]
    fn starts_at_a_short_first_sentence_and_keeps_later_sentence_boundaries() {
        let first = "Use 3.14 and config.toml.";
        let second = "She said “That is enough!”";
        let continuation = " 3.14 and config.toml are not sentence breaks".repeat(40);
        let text = format!("{first} {second}{continuation}");
        let parts = chunks(&text).unwrap();
        assert_eq!(parts[0], first);
        assert_eq!(parts[1], second);
        assert_eq!(parts.into_iter().collect::<Vec<_>>().join(" "), text);

        let exact = format!("{}।", "क".repeat(CHUNK_CHARS - 1));
        let parts = chunks(&format!("{exact} Next sentence.")).unwrap();
        assert_eq!(parts, [exact, "Next sentence.".into()]);
    }

    #[test]
    fn decodes_24khz_origin_opus_at_16khz_with_preskip_and_end_trim() {
        let ogg = test_ogg(1000., 60);
        let pcm = decode_ogg(&ogg).unwrap();
        let skip = (u16::from_le_bytes(ogg[38..40].try_into().unwrap()) as usize).div_ceil(3);
        assert_eq!(pcm.len(), 60 * 320 - 41 - skip);
        let signal = &pcm[640..];
        assert!(signal.iter().any(|s| s.unsigned_abs() > 8000));
        let crossings = signal
            .windows(2)
            .filter(|pair| pair[0] < 0 && pair[1] >= 0)
            .count();
        assert!((crossings as f32 - signal.len() as f32 / 16.).abs() < 2.);
        for prefix in [0, 1, 27, 48, ogg.len() - 1] {
            assert!(decode_ogg(&ogg[..prefix]).is_err());
        }
        let mut trailing = ogg;
        trailing.extend_from_slice(b"unexpected trailing bytes");
        assert!(decode_ogg(&trailing).is_err());
    }
}
