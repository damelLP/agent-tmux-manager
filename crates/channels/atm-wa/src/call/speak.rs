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
const OPENING_TRANSITION_START: usize = 8;
const OPENING_WORD_LIMIT: usize = 20;
const OPENING_PUNCTUATION_LOOKAHEAD: usize = 5;
const OPENING_TRANSITIONS: [&str; 8] =
    ["and", "but", "so", "because", "or", "which", "that", "when"];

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

const OPENERS: [char; 7] = ['"', '\'', '“', '‘', '«', '(', '['];
const CLOSERS: [char; 7] = ['"', '\'', '”', '’', '»', ')', ']'];
const INLINE_CLAUSE_ENDS: [char; 5] = ['—', '，', '、', '；', '：'];

fn numbered_list_start(stem: &str, prefix: &str) -> Option<usize> {
    if stem.is_empty() || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // A line may begin with Markdown quote markers before the numbered item.
    let line = prefix
        .rsplit(['\n', '\r', '\u{0085}', '\u{2028}', '\u{2029}'])
        .next()?;
    line.trim_matches(|ch: char| ch == '>' || ch.is_whitespace())
        .is_empty()
        .then_some(prefix.len() - line.len())
}

fn ends_sentence(word: &str, prefix: &str) -> bool {
    let word = word.trim_end_matches(CLOSERS);
    if !word.ends_with(['.', '!', '?', '…', '。', '！', '？', '।', '॥']) {
        return false;
    }
    let Some(stem) = word.strip_suffix('.') else {
        return true;
    };
    let stem = stem.trim_start_matches(OPENERS);
    // A conservative hint, not sentence parsing: skip initials, list numbers and
    // common abbreviations rather than separating them from the next word.
    const ABBREVIATIONS: &[&str] = &[
        "dr", "mr", "mrs", "ms", "prof", "jr", "sr", "st", "vs", "etc", "a.m", "p.m", "e.g", "i.e",
    ];
    !(matches!(stem.as_bytes(), [letter] if letter.is_ascii_alphabetic())
        || numbered_list_start(stem, prefix).is_some()
        || ABBREVIATIONS.contains(&stem.to_ascii_lowercase().as_str()))
}

fn natural_chunk_end(head: &str, next: Option<char>, opening: bool) -> Option<usize> {
    let mut word_start = None;
    let mut word_has_text = false;
    let mut words = 0;
    let mut last_sentence = None;
    let mut last_clause = None;
    let mut last_transition = None;
    let mut opening_fallback = None;
    // Count a final word at the end of the text, or just before whitespace at the limit.
    let boundary = next
        .is_none_or(char::is_whitespace)
        .then_some((head.len(), ' '));
    for (end, ch) in head.char_indices().chain(boundary) {
        if !ch.is_whitespace() {
            let has_text = ch.is_alphanumeric();
            if has_text
                && let Some(fallback) = opening_fallback
                && (last_transition.is_some()
                    || words >= OPENING_WORD_LIMIT + OPENING_PUNCTUATION_LOOKAHEAD)
            {
                return Some(fallback);
            }
            word_start.get_or_insert(end);
            if INLINE_CLAUSE_ENDS.contains(&ch) && (words != 0 || word_has_text) {
                let after = end + ch.len_utf8();
                let next_char = head.get(after..)?.chars().next().or(next);
                // Full-width punctuation also occurs in numeric tokens (12：30,
                // 1，200). Include the overflow character when checking the right side.
                let numeric = next_char.is_some_and(char::is_numeric)
                    && head.get(..end)?.ends_with(char::is_numeric);
                if !numeric && !next_char.is_some_and(|ch| CLOSERS.contains(&ch)) {
                    if opening && words + usize::from(word_has_text) >= MIN_FIRST_CHUNK_WORDS {
                        return Some(after);
                    }
                    last_clause = Some(after);
                }
            }
            word_has_text |= has_text;
        } else if let Some(start) = word_start.take() {
            let word = head.get(start..end)?;
            words += usize::from(word_has_text);
            if words != 0 {
                // Check commas, colons and hyphens at word ends, not inside numbers
                // or words. Ordinary punctuation-only tokens don't count as speech.
                let sentence = word_has_text && ends_sentence(word, head.get(..start)?);
                let trimmed = word.trim_end_matches(CLOSERS);
                let clause = trimmed.ends_with([',', ';', ':'])
                    || trimmed.ends_with(INLINE_CLAUSE_ENDS)
                    || matches!(trimmed, "-" | "–");
                if opening && words >= MIN_FIRST_CHUNK_WORDS && (sentence || clause) {
                    return Some(end);
                }
                if sentence {
                    last_sentence = Some(end);
                } else if clause {
                    last_clause = Some(end);
                }
            }
            if opening && word_has_text {
                if (OPENING_TRANSITION_START..=OPENING_WORD_LIMIT).contains(&words)
                    && OPENING_TRANSITIONS
                        .iter()
                        .any(|transition| word.eq_ignore_ascii_case(transition))
                {
                    last_transition = Some(start);
                }
                // A spaced dash can still make word 20 a natural boundary. Without a
                // transition, give punctuation up to five more words to finish the thought.
                if words == OPENING_WORD_LIMIT {
                    let prefix = head.get(..start)?;
                    let before_list =
                        word.trim_end_matches(CLOSERS)
                            .strip_suffix('.')
                            .and_then(|stem| {
                                numbered_list_start(stem.trim_start_matches(OPENERS), prefix)
                            });
                    opening_fallback = Some(last_transition.or(before_list).unwrap_or(end));
                }
            }
            word_has_text = false;
        }
    }
    // If lookahead reached the end with no punctuation, use the fallback only if
    // there are words beyond the opening window or the hard limit forces a split.
    opening_fallback
        .filter(|_| words > OPENING_WORD_LIMIT)
        .or(next.and(opening_fallback.or(last_sentence).or(last_clause)))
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
        let opening = chunks.is_empty();
        let natural = if opening || overflow.is_some() {
            natural_chunk_end(head, overflow.map(|(_, next)| next), opening)
        } else {
            None
        };
        let end = natural.unwrap_or_else(|| {
            overflow.map_or(remaining.len(), |(limit, next)| {
                // A word break (or a UTF-8-safe cut in an unbroken word) is
                // unavoidable only when no natural break fits the hard limit.
                if next.is_whitespace() {
                    limit
                } else {
                    head.rfind(char::is_whitespace).unwrap_or(limit)
                }
            })
        });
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
    fn starts_at_the_first_clause() {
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
                "One two\tthree four five six seven eight nine,",
                "then ten.",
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
    fn keeps_a_phrase_together_even_past_the_eighth_word() {
        let clause = "I will ask you to help the channels lead";
        for (punctuation, rest) in [
            (",", "then send an update."),
            (":", "she needs a second opinion."),
            (";", "then send an update."),
            (".", "Send an update afterward."),
        ] {
            let first = format!("{clause}{punctuation}");
            let text = format!("{first} {rest}");
            assert_eq!(chunks(&text).unwrap(), [first, rest.to_owned()], "{text}");
        }
        let text = format!("{clause} and report back.");
        assert_eq!(chunks(&text).unwrap(), [text]);
    }

    #[test]
    fn unpunctuated_opening_under_twenty_words_stays_whole() {
        let text = "I will ask the channels lead to confirm the schedule before we send the update";
        assert_eq!(chunks(text).unwrap(), [text]);
    }

    #[test]
    fn long_opening_breaks_before_the_last_transition_in_range() {
        let opening = "One two three four five six seven and nine ten but twelve thirteen fourteen because sixteen seventeen eighteen nineteen";
        let rest = "when another transition comes, then the reply continues.";
        assert_eq!(
            chunks(&format!("{opening} {rest}")).unwrap(),
            [opening, rest]
        );
        // Punctuation on the twentieth word beats all the earlier transitions.
        let opening = format!("{opening} twenty,");
        assert_eq!(
            chunks(&format!("{opening} {rest}")).unwrap(),
            [opening.as_str(), rest]
        );
    }

    #[test]
    fn a_spaced_dash_after_word_twenty_is_still_a_natural_break() {
        let first = "One two three four five six seven and nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty";
        let rest = "now continue the reply.";
        for dash in ["—", "–", "-"] {
            let opening = format!("{first} {dash}");
            let text = format!("{opening} {rest}");
            assert_eq!(chunks(&text).unwrap(), [opening.as_str(), rest]);
        }
        let text = format!("{first} 👍");
        assert_eq!(chunks(&text).unwrap(), [text]);
    }

    #[test]
    fn long_opening_without_a_transition_breaks_at_twenty_words() {
        let first = "One two three four five six and eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty";
        for rest in [
            "finish this reply without punctuation",
            "or check every item on the list, then send it.",
        ] {
            assert_eq!(chunks(&format!("{first} {rest}")).unwrap(), [first, rest]);
        }
    }

    #[test]
    fn the_opening_fallback_keeps_a_numbered_list_label_with_its_item() {
        let intro = "These instructions describe how to prepare the table carefully prior to placing the glass trays in their marked locations";
        for label in ["1.", "> 1.", "> > 1."] {
            let item =
                format!("{label} Lift it gently onto the marked tray before moving it again.");
            let text = format!("{intro}\n{item}");
            assert_eq!(chunks(&text).unwrap(), [intro, item.as_str()]);
        }
        let text = format!("{intro}\n1. Lift it gently.");
        assert_eq!(chunks(&text).unwrap(), [text]);
    }

    #[test]
    fn no_transition_keeps_a_nearby_sentence_tail_with_the_opening() {
        let first = "The team will send a detailed update to each person involved in the project plus everyone else on the list";
        let text = format!("{first} today.");
        assert_eq!(chunks(&text).unwrap(), [text]);

        let opening = format!("{first} for the whole group today.");
        let text = format!("{opening} Now continue.");
        assert_eq!(chunks(&text).unwrap(), [opening.as_str(), "Now continue."]);

        let rest = "for the whole group here today. Now continue.";
        let text = format!("{first} {rest}");
        assert_eq!(chunks(&text).unwrap(), [first, rest]);
    }

    #[test]
    fn does_not_treat_inline_numeric_separators_as_clause_ends() {
        for text in [
            "The gate opens at 12：30 today.",
            "The gate opens at １２：３０ today.",
            "There were at least 1，200 visitors.",
        ] {
            assert_eq!(chunks(text).unwrap(), [text]);
        }
        // The digit after the colon is outside the scanned head, but the time
        // still fits in the next clip without splitting the numeric token.
        let tail = " gate opens at 12：";
        let prefix = "x".repeat(CHUNK_CHARS - tail.chars().count());
        let before_time = format!("{prefix} gate opens at");
        let time = "12：30 today.";
        let text = format!("{before_time} {time}");
        assert_eq!(chunks(&text).unwrap(), [before_time.as_str(), time]);
    }

    #[test]
    fn prefers_a_clause_to_a_word_break_in_later_chunks() {
        let first = "Here is the plan.";
        let clause = format!("Check the new {}report;", "project ".repeat(50));
        let rest = format!("{}then send an update.", "word ".repeat(200));
        let text = format!("{first} {clause} {rest}");
        assert_eq!(chunks(&text).unwrap(), [first, &clause, &rest]);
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
        assert_eq!(chunks(text).unwrap(), [text]);
    }

    #[test]
    fn ends_a_sentence_on_a_number_but_not_on_a_list_marker() {
        for first in [
            "The answer is 42.",
            "A launch is due in 2026.",
            "> The answer is 42.",
        ] {
            let text = format!("{first} More details follow.");
            assert_eq!(chunks(&text).unwrap(), [first, "More details follow."]);
        }
        for marker in [
            "\n1.",
            "\r1.",
            "\r\n1.",
            "\u{2028}1.",
            "\u{2029}1.",
            "\n> 1.",
            "\n > > 1.",
        ] {
            let first = format!("Here are the steps{marker} Open the lid and check inside.");
            let text = format!("{first} Close it.");
            assert_eq!(chunks(&text).unwrap(), [first.as_str(), "Close it."]);
        }
    }

    #[test]
    fn keeps_letterless_trailing_text_with_the_spoken_piece() {
        for text in ["I can read it right now. 👍", "We can do that today.   ..."] {
            assert_eq!(chunks(text).unwrap(), [text]);
        }
        let text = format!("{}...", "word ".repeat(8));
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
