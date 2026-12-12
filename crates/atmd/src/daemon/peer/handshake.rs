//! The peer door's handshake, version 1: the four lines two paired daemons exchange, and the keys they are
//! sealed under. Pure: no socket and no clock. The listener's side is driven by `super::door`, the connector's
//! by `super::dial`.
//!
//! ```text
//! 1. C -> S  {"v":1,"from":"<C>","to":"<S>","nc":"<32 random bytes>"}
//! 2. S -> C  {"ns":"<32 random bytes>"}
//! 3. C -> S  {"box":"<the request, sealed under the request key>"}
//! 4. S -> C  {"box":"<the reply, sealed under the reply key and bound to the request box>"}
//! ```
//!
//! Both keys are HMAC-SHA256 of the pair's key over the version, both names and both nonces, so each side's
//! fresh nonce makes them new for every exchange. That is why the seal's own nonce may be fixed, and it holds
//! only while each derived key seals one message. The types here keep that true by construction:
//!
//! - a derived key is a [`OneKey`], which is not `Clone` and which sealing and opening consume;
//! - the connector's nonce is drawn in [`Calling::new`] and the listener's in [`Hello::answer`], and both
//!   values are consumed when the keys are derived, so neither side derives the same pair twice;
//! - the listener's reply key exists only inside a [`ReplySealer`], which only a request box that opened
//!   gives, and which seals once.
//!
//! No primitive and no comparison is written here: HMAC, SHA-256 and ChaCha20-Poly1305 are RustCrypto's, the
//! random bytes are the operating system's.

use atm_core::registry::valid_id;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hmac::{Hmac, Mac};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The only version there is. A connector never lowers it by itself.
pub const VERSION: u32 = 1;

/// The most bytes the first line may have, and any later line. The reader enforces both while it reads.
pub const FIRST_LINE: usize = 4 * 1024;
pub const LINE: usize = 1024 * 1024;

/// The encoded request must fit before dialing, even if the peer is down. ChaCha20-Poly1305 appends
/// a 16-byte tag; the remaining overhead is padded base64 and the JSON box (not the newline).
pub(super) fn request_fits(plain: usize) -> bool {
    const TAG: usize = 16;
    const ENVELOPE: usize = br#"{"box":""}"#.len();
    plain
        .checked_add(TAG)
        .and_then(|sealed| base64::encoded_len(sealed, true))
        .is_some_and(|encoded| encoded <= LINE - ENVELOPE)
}

const REQUEST_KEY: &str = "atm-peer-v1/request-key";
const REPLY_KEY: &str = "atm-peer-v1/reply-key";
const REQUEST: &str = "atm-peer-v1/request";
const REPLY: &str = "atm-peer-v1/reply";
const SAME_KEY: &str = "atm-peer-v1/same-key";

/// Why a step of the exchange failed. Said in the local log only: none of these carries a byte from the wire.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Failed {
    #[error("a line was not the JSON its step takes")]
    Line,
    #[error("the version was not {VERSION}")]
    Version,
    #[error("a name was not a valid name")]
    Name,
    #[error("the two names were the same")]
    SameName,
    #[error("a nonce was not 32 bytes")]
    Nonce,
    #[error("a box did not open")]
    Box,
    #[error("a message could not be sealed")]
    Seal,
    #[error("the operating system gave no random bytes")]
    Random,
}

/// The key one pair of daemons shares: 32 random bytes. Not `Clone`, not `Debug`, never serialized.
pub struct PairKey([u8; 32]);

impl PairKey {
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// A value that is equal for two keys only when the keys are, for the check that no two peers share one.
    /// It is a MAC under the key, so it says nothing else about it.
    pub fn mark(&self) -> Result<[u8; 32], Failed> {
        mac(self, &enc(SAME_KEY, &[]))
    }
}

/// A derived key. Sealing and opening take it by value, and it cannot be copied: one message each.
struct OneKey([u8; 32]);

impl OneKey {
    fn seal(self, aad: &[u8], plain: &[u8]) -> Result<Vec<u8>, Failed> {
        ChaCha20Poly1305::new(&Key::from(self.0))
            .encrypt(&Nonce::default(), Payload { msg: plain, aad })
            .map_err(|_| Failed::Seal)
    }

    fn open(self, aad: &[u8], sealed: &[u8]) -> Result<Vec<u8>, Failed> {
        ChaCha20Poly1305::new(&Key::from(self.0))
            .decrypt(&Nonce::default(), Payload { msg: sealed, aad })
            .map_err(|_| Failed::Box)
    }
}

/// What both derived keys are bound to.
struct Session {
    from: String,
    to: String,
    nc: [u8; 32],
    ns: [u8; 32],
}

impl Session {
    /// The request key and the reply key of this exchange.
    fn keys(&self, pair: &PairKey) -> Result<(OneKey, OneKey), Failed> {
        let derive = |label| {
            let fields: [&[u8]; 5] = [
                &VERSION.to_be_bytes(),
                self.from.as_bytes(),
                self.to.as_bytes(),
                &self.nc,
                &self.ns,
            ];
            mac(pair, &enc(label, &fields)).map(OneKey)
        };
        Ok((derive(REQUEST_KEY)?, derive(REPLY_KEY)?))
    }
}

fn mac(pair: &PairKey, message: &[u8]) -> Result<[u8; 32], Failed> {
    // HMAC takes a key of any length; the error is for other MACs.
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&pair.0).map_err(|_| Failed::Seal)?;
    mac.update(message);
    Ok(mac.finalize().into_bytes().into())
}

/// The label and then each field: its length in bytes as four big-endian bytes, then its bytes. Every part
/// here is short (a label, four bytes, a name of at most 64, a nonce or a digest of 32).
fn enc(label: &str, fields: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in std::iter::once(label.as_bytes()).chain(fields.iter().copied()) {
        out.extend_from_slice(&u32::try_from(part.len()).unwrap_or(u32::MAX).to_be_bytes());
        out.extend_from_slice(part);
    }
    out
}

/// The reply's associated data: the label and the SHA-256 of the request box as it was sealed, before base64.
fn reply_aad(request_box: &[u8]) -> Vec<u8> {
    enc(REPLY, &[&Sha256::digest(request_box)])
}

fn random() -> Result<[u8; 32], Failed> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| Failed::Random)?;
    Ok(bytes)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct First {
    v: u32,
    from: String,
    to: String,
    nc: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Second {
    ns: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Boxed {
    #[serde(rename = "box")]
    sealed: String,
}

/// Reads one line strictly: a JSON object with exactly the fields of `T`. A derived decoder would also take
/// an array of the values in order, which is not a line of this exchange.
pub(super) fn strict<T: DeserializeOwned>(line: &[u8]) -> Result<T, Failed> {
    if line.first() != Some(&b'{') {
        return Err(Failed::Line);
    }
    serde_json::from_slice(line).map_err(|_| Failed::Line)
}

fn line(value: &impl Serialize) -> Result<Vec<u8>, Failed> {
    serde_json::to_vec(value).map_err(|_| Failed::Line)
}

fn nonce(text: &str) -> Result<[u8; 32], Failed> {
    let bytes = STANDARD.decode(text).map_err(|_| Failed::Nonce)?;
    bytes.try_into().map_err(|_| Failed::Nonce)
}

fn boxed(sealed: &[u8]) -> Result<Vec<u8>, Failed> {
    line(&Boxed {
        sealed: STANDARD.encode(sealed),
    })
}

fn unboxed(line: &[u8]) -> Result<Vec<u8>, Failed> {
    let Boxed { sealed } = strict(line)?;
    STANDARD.decode(sealed).map_err(|_| Failed::Line)
}

/// A connector that has drawn its nonce and not yet heard the listener's.
pub struct Calling {
    from: String,
    to: String,
    nc: [u8; 32],
}

impl Calling {
    /// Draws the connector's nonce. Gives the first line to send. A daemon never calls its own name.
    pub fn new(from: &str, to: &str) -> Result<(Self, Vec<u8>), Failed> {
        Self::with(from, to, random()?)
    }

    fn with(from: &str, to: &str, nc: [u8; 32]) -> Result<(Self, Vec<u8>), Failed> {
        if from == to {
            return Err(Failed::SameName);
        }
        let first = line(&First {
            v: VERSION,
            from: from.to_owned(),
            to: to.to_owned(),
            nc: STANDARD.encode(nc),
        })?;
        let calling = Self {
            from: from.to_owned(),
            to: to.to_owned(),
            nc,
        };
        Ok((calling, first))
    }

    /// Takes the listener's line (its nonce) and derives this exchange's keys.
    pub fn keys(self, pair: &PairKey, second: &[u8]) -> Result<ConnectorKeys, Failed> {
        let Second { ns } = strict(second)?;
        let session = Session {
            from: self.from,
            to: self.to,
            nc: self.nc,
            ns: nonce(&ns)?,
        };
        let (request, reply) = session.keys(pair)?;
        Ok(ConnectorKeys { request, reply })
    }
}

/// The connector's keys for one exchange: it seals one request and opens one reply.
pub struct ConnectorKeys {
    request: OneKey,
    reply: OneKey,
}

impl ConnectorKeys {
    /// Seals the request. Gives the third line to send, and what opens the reply to exactly this request.
    pub fn seal(self, request: &[u8]) -> Result<(Vec<u8>, ReplyOpener), Failed> {
        let sealed = self.request.seal(&enc(REQUEST, &[]), request)?;
        let opener = ReplyOpener {
            key: self.reply,
            aad: reply_aad(&sealed),
        };
        Ok((boxed(&sealed)?, opener))
    }
}

/// Opens the reply to the one request it was made for.
pub struct ReplyOpener {
    key: OneKey,
    aad: Vec<u8>,
}

impl ReplyOpener {
    /// The reply's bytes, from the fourth line.
    pub fn open(self, fourth: &[u8]) -> Result<Vec<u8>, Failed> {
        self.key.open(&self.aad, &unboxed(fourth)?)
    }
}

/// A first line that parsed: who calls whom, and the caller's nonce. Nothing here is proved yet.
pub struct Hello {
    from: String,
    to: String,
    nc: [u8; 32],
}

impl Hello {
    /// Reads the first line strictly: the version is 1, both names are names, and they differ.
    pub fn read(first: &[u8]) -> Result<Self, Failed> {
        let First { v, from, to, nc } = strict(first)?;
        if v != VERSION {
            return Err(Failed::Version);
        }
        if !valid_id(&from) || !valid_id(&to) {
            return Err(Failed::Name);
        }
        if from == to {
            return Err(Failed::SameName);
        }
        Ok(Self {
            from,
            to,
            nc: nonce(&nc)?,
        })
    }

    /// The name the caller gives itself: a valid name, and so far only a claim.
    pub fn from(&self) -> &str {
        &self.from
    }

    /// The name the caller wants to reach.
    pub fn to(&self) -> &str {
        &self.to
    }

    /// Draws the listener's nonce and derives this exchange's keys under `pair`, the key of the peer the
    /// caller says it is. `from` and `to` are that peer's name and the listener's own as the listener's
    /// settings have them: the keys are bound to those, never to the strings off the wire, which only chose
    /// them. Gives the second line to send, the only thing a listener writes before a request opens.
    pub fn answer(
        self,
        pair: &PairKey,
        from: &str,
        to: &str,
    ) -> Result<(Vec<u8>, ListenerKeys), Failed> {
        let ns = random()?;
        self.answer_with(pair, from, to, ns)
    }

    fn answer_with(
        self,
        pair: &PairKey,
        from: &str,
        to: &str,
        ns: [u8; 32],
    ) -> Result<(Vec<u8>, ListenerKeys), Failed> {
        let second = line(&Second {
            ns: STANDARD.encode(ns),
        })?;
        let session = Session {
            from: from.to_owned(),
            to: to.to_owned(),
            nc: self.nc,
            ns,
        };
        let (request, reply) = session.keys(pair)?;
        Ok((second, ListenerKeys { request, reply }))
    }
}

/// The listener's keys for one exchange: it opens one request, and only then can seal one reply.
pub struct ListenerKeys {
    request: OneKey,
    reply: OneKey,
}

impl ListenerKeys {
    /// Opens the request box of the third line. Gives the request's bytes (the bytes that opened are the bytes
    /// to parse) and the one sealer of its reply.
    pub fn open(self, third: &[u8]) -> Result<(Vec<u8>, ReplySealer), Failed> {
        let sealed = unboxed(third)?;
        let request = self.request.open(&enc(REQUEST, &[]), &sealed)?;
        let sealer = ReplySealer {
            key: self.reply,
            aad: reply_aad(&sealed),
        };
        Ok((request, sealer))
    }
}

/// Seals the reply to the one request that opened. There is no other way to a reply key.
pub struct ReplySealer {
    key: OneKey,
    aad: Vec<u8>,
}

impl ReplySealer {
    /// Seals the reply. Gives the fourth line to send.
    pub fn seal(self, reply: &[u8]) -> Result<Vec<u8>, Failed> {
        boxed(&self.key.seal(&self.aad, reply)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUEST_TEXT: &[u8] = br#"{"method":"list","params":{}}"#;
    const REPLY_TEXT: &[u8] = br#"{"result":{"agents":[]}}"#;

    fn pair() -> PairKey {
        let mut key = [0; 32];
        for (at, byte) in key.iter_mut().enumerate() {
            *byte = at as u8;
        }
        PairKey::new(key)
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// The connector and the listener of one exchange between `north` and `south`, with these nonces.
    fn exchange(nc: u8, ns: u8) -> (ConnectorKeys, ListenerKeys) {
        let (calling, first) = Calling::with("north", "south", [nc; 32]).unwrap();
        let (second, listener) = Hello::read(&first)
            .unwrap()
            .answer_with(&pair(), "north", "south", [ns; 32])
            .unwrap();
        (calling.keys(&pair(), &second).unwrap(), listener)
    }

    fn sealed(line: &[u8]) -> Vec<u8> {
        unboxed(line).unwrap()
    }

    // The vectors below were computed apart from this code, with Python's `hmac` and `hashlib` and the
    // `cryptography` package's ChaCha20Poly1305: key bytes 0..31, from "north", to "south", nc 32 bytes of
    // 0x11, ns 32 bytes of 0x22, and the two texts above.

    #[test]
    fn enc_is_each_part_with_its_length_in_four_big_endian_bytes() {
        let fields: [&[u8]; 5] = [
            &1u32.to_be_bytes(),
            b"north",
            b"south",
            &[0x11; 32],
            &[0x22; 32],
        ];
        assert_eq!(
            hex(&enc(REQUEST_KEY, &fields)),
            "0000001761746d2d706565722d76312f726571756573742d6b65790000000400000001000000056e6f727468\
             00000005736f757468000000201111111111111111111111111111111111111111111111111111111111111111\
             000000202222222222222222222222222222222222222222222222222222222222222222"
        );
        assert_eq!(
            hex(&enc(REQUEST, &[])),
            "0000001361746d2d706565722d76312f72657175657374"
        );
        // The lengths keep fields apart: the same bytes cut elsewhere are another encoding.
        assert_ne!(enc("l", &[b"ab", b"c"]), enc("l", &[b"a", b"bc"]));
        assert_ne!(enc("ab", &[b"c"]), enc("a", &[b"bc"]));
        assert_ne!(enc("l", &[b"abc"]), enc("l", &[b"abc", b""]));
    }

    #[test]
    fn both_derived_keys_match_the_fixed_vectors() {
        let (connector, listener) = exchange(0x11, 0x22);
        for (request, reply) in [
            (connector.request, connector.reply),
            (listener.request, listener.reply),
        ] {
            assert_eq!(hex(&request.0), VECTOR_REQUEST_KEY);
            assert_eq!(hex(&reply.0), VECTOR_REPLY_KEY);
        }
    }

    #[test]
    fn a_sealed_request_and_a_sealed_reply_match_the_fixed_vectors() {
        let (connector, listener) = exchange(0x11, 0x22);
        let (third, opener) = connector.seal(REQUEST_TEXT).unwrap();
        assert_eq!(hex(&sealed(&third)), VECTOR_REQUEST_BOX);
        let (request, sealer) = listener.open(&third).unwrap();
        assert_eq!(request, REQUEST_TEXT);
        let fourth = sealer.seal(REPLY_TEXT).unwrap();
        assert_eq!(hex(&sealed(&fourth)), VECTOR_REPLY_BOX);
        assert_eq!(opener.open(&fourth).unwrap(), REPLY_TEXT);
    }

    const VECTOR_REQUEST_KEY: &str =
        "0ca6f72dd4f7056e5b482123d83ad8756573cde8992e2157e453a2f44c287e68";
    const VECTOR_REPLY_KEY: &str =
        "93bbfc0b8f275606ce05ca5de6c711058893f5ec7bfb797153c744104c8e8331";
    const VECTOR_REQUEST_BOX: &str = "df382500ebe41496288ed2d329e7f0c508fc3cd47621d08820b06f002bf74391ca2ff18fcd966ec7e1ad077b89";
    const VECTOR_REPLY_BOX: &str =
        "f3db3eb0303b33de4569ebaa88fbb9f20cf9b1749286757933a5672eb99d71e4002084cb9f12e544";

    #[test]
    fn the_lines_are_the_handshakes_json() {
        let (calling, first) = Calling::with("north", "south", [0x11; 32]).unwrap();
        assert_eq!(
            String::from_utf8(first.clone()).unwrap(),
            r#"{"v":1,"from":"north","to":"south","nc":"ERERERERERERERERERERERERERERERERERERERERERE="}"#
        );
        let (second, listener) = Hello::read(&first)
            .unwrap()
            .answer_with(&pair(), "north", "south", [0x22; 32])
            .unwrap();
        assert_eq!(
            String::from_utf8(second.clone()).unwrap(),
            r#"{"ns":"IiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiI="}"#
        );
        let (third, _) = calling
            .keys(&pair(), &second)
            .unwrap()
            .seal(REQUEST_TEXT)
            .unwrap();
        let text = String::from_utf8(third.clone()).unwrap();
        assert!(text.starts_with(r#"{"box":""#) && text.ends_with(r#""}"#));
        assert!(listener.open(&third).is_ok());
    }

    #[test]
    fn fresh_nonces_make_every_exchange_its_own() {
        let (calling, first) = Calling::new("north", "south").unwrap();
        let (again, first_again) = Calling::new("north", "south").unwrap();
        assert_ne!(first, first_again);
        let (second, listener) = Hello::read(&first)
            .unwrap()
            .answer(&pair(), "north", "south")
            .unwrap();
        let (second_again, _) = Hello::read(&first)
            .unwrap()
            .answer(&pair(), "north", "south")
            .unwrap();
        assert_ne!(second, second_again);
        let (third, opener) = calling
            .keys(&pair(), &second)
            .unwrap()
            .seal(REQUEST_TEXT)
            .unwrap();
        let (request, sealer) = listener.open(&third).unwrap();
        assert_eq!(request, REQUEST_TEXT);
        assert_eq!(
            opener.open(&sealer.seal(REPLY_TEXT).unwrap()).unwrap(),
            REPLY_TEXT
        );
        drop(again);
    }

    #[test]
    fn a_request_box_recorded_on_one_connection_does_not_open_on_the_next() {
        let (connector, _) = exchange(0x11, 0x22);
        let (recorded, _) = connector.seal(REQUEST_TEXT).unwrap();
        // The next connection: the listener draws another nonce, whatever the caller sends again.
        let (_, next) = exchange(0x11, 0x23);
        assert_eq!(next.open(&recorded).err(), Some(Failed::Box));
        // And one where the caller's nonce differs.
        let (_, next) = exchange(0x12, 0x22);
        assert_eq!(next.open(&recorded).err(), Some(Failed::Box));
    }

    #[test]
    fn a_box_changed_by_one_byte_does_not_open() {
        let (connector, _) = exchange(0x11, 0x22);
        let (third, _) = connector.seal(REQUEST_TEXT).unwrap();
        let request_box = sealed(&third);
        for at in 0..request_box.len() {
            let mut changed = request_box.clone();
            changed[at] ^= 1;
            let (_, listener) = exchange(0x11, 0x22);
            assert_eq!(
                listener.open(&boxed(&changed).unwrap()).err(),
                Some(Failed::Box),
                "byte {at}"
            );
        }
        let (connector, listener) = exchange(0x11, 0x22);
        let (third, _) = connector.seal(REQUEST_TEXT).unwrap();
        let (_, sealer) = listener.open(&third).unwrap();
        let reply_box = sealed(&sealer.seal(REPLY_TEXT).unwrap());
        for at in 0..reply_box.len() {
            let mut changed = reply_box.clone();
            changed[at] ^= 1;
            let (connector, _) = exchange(0x11, 0x22);
            let (_, opener) = connector.seal(REQUEST_TEXT).unwrap();
            assert_eq!(
                opener.open(&boxed(&changed).unwrap()).err(),
                Some(Failed::Box),
                "byte {at}"
            );
        }
    }

    #[test]
    fn a_reply_sealed_for_another_request_does_not_open() {
        // Two exchanges with the same nonces have the same keys: only the request differs.
        let (connector, _) = exchange(0x11, 0x22);
        let (_, opener) = connector.seal(REQUEST_TEXT).unwrap();
        let (other, listener) = exchange(0x11, 0x22);
        let (third, _) = other
            .seal(br#"{"method":"list","params":{"x":1}}"#)
            .unwrap();
        let (_, sealer) = listener.open(&third).unwrap();
        let reply = sealer.seal(REPLY_TEXT).unwrap();
        assert_eq!(opener.open(&reply).err(), Some(Failed::Box));
    }

    #[test]
    fn a_request_box_offered_as_a_reply_does_not_open_and_neither_the_reverse() {
        let (connector, listener) = exchange(0x11, 0x22);
        let (third, opener) = connector.seal(REQUEST_TEXT).unwrap();
        assert_eq!(opener.open(&third).err(), Some(Failed::Box));
        let (_, sealer) = listener.open(&third).unwrap();
        let fourth = sealer.seal(REPLY_TEXT).unwrap();
        let (_, listener) = exchange(0x11, 0x22);
        assert_eq!(listener.open(&fourth).err(), Some(Failed::Box));
    }

    #[test]
    fn a_box_opens_only_under_the_pairs_key_and_for_these_names() {
        let (calling, first) = Calling::with("north", "south", [0x11; 32]).unwrap();
        let other = PairKey::new([7; 32]);
        let (second, wrong_key) = Hello::read(&first)
            .unwrap()
            .answer_with(&other, "north", "south", [0x22; 32])
            .unwrap();
        let (third, _) = calling
            .keys(&pair(), &second)
            .unwrap()
            .seal(REQUEST_TEXT)
            .unwrap();
        assert_eq!(wrong_key.open(&third).err(), Some(Failed::Box));
        // The same key and nonces with the names the other way round: the other direction of the pair.
        let (_, first) = Calling::with("south", "north", [0x11; 32]).unwrap();
        let (_, reversed) = Hello::read(&first)
            .unwrap()
            .answer_with(&pair(), "south", "north", [0x22; 32])
            .unwrap();
        assert_eq!(reversed.open(&third).err(), Some(Failed::Box));
        // The listener's keys are bound to the names its settings have, whatever the first line said: a
        // first line with other names that reaches the same settings changes nothing, and settings with
        // another name for the peer open nothing.
        let (_, first) = Calling::with("east", "west", [0x11; 32]).unwrap();
        let (_, same) = Hello::read(&first)
            .unwrap()
            .answer_with(&pair(), "north", "south", [0x22; 32])
            .unwrap();
        assert!(same.open(&third).is_ok());
        let (_, first) = Calling::with("north", "south", [0x11; 32]).unwrap();
        let (_, renamed) = Hello::read(&first)
            .unwrap()
            .answer_with(&pair(), "nord", "south", [0x22; 32])
            .unwrap();
        assert_eq!(renamed.open(&third).err(), Some(Failed::Box));
    }

    fn first(text: &str) -> Result<Hello, Failed> {
        Hello::read(text.as_bytes())
    }

    #[test]
    fn the_first_line_is_read_strictly() {
        let nc = STANDARD.encode([0x11; 32]);
        let good = format!(r#"{{"v":1,"from":"north","to":"south","nc":"{nc}"}}"#);
        let hello = first(&good).unwrap();
        assert_eq!((hello.from(), hello.to()), ("north", "south"));
        let short = STANDARD.encode([0x11; 31]);
        let long = STANDARD.encode([0x11; 33]);
        for (line, why) in [
            (
                format!(r#"{{"v":1,"from":"north","to":"south","nc":"{nc}","x":1}}"#),
                Failed::Line,
            ),
            (
                format!(r#"{{"v":1,"from":"north","nc":"{nc}"}}"#),
                Failed::Line,
            ),
            (
                format!(r#"{{"v":1,"from":"north","from":"north","to":"south","nc":"{nc}"}}"#),
                Failed::Line,
            ),
            (format!("{good} {good}"), Failed::Line),
            (format!(" {good}"), Failed::Line),
            (format!(r#"[1,"north","south","{nc}"]"#), Failed::Line),
            (
                format!(r#"{{"v":"1","from":"north","to":"south","nc":"{nc}"}}"#),
                Failed::Line,
            ),
            (
                format!(r#"{{"v":2,"from":"north","to":"south","nc":"{nc}"}}"#),
                Failed::Version,
            ),
            (
                format!(r#"{{"v":0,"from":"north","to":"south","nc":"{nc}"}}"#),
                Failed::Version,
            ),
            (
                format!(r#"{{"v":1,"from":"no rth","to":"south","nc":"{nc}"}}"#),
                Failed::Name,
            ),
            (
                format!(r#"{{"v":1,"from":"north","to":"","nc":"{nc}"}}"#),
                Failed::Name,
            ),
            (
                format!(r#"{{"v":1,"from":"south","to":"south","nc":"{nc}"}}"#),
                Failed::SameName,
            ),
            (
                format!(r#"{{"v":1,"from":"north","to":"south","nc":"{short}"}}"#),
                Failed::Nonce,
            ),
            (
                format!(r#"{{"v":1,"from":"north","to":"south","nc":"{long}"}}"#),
                Failed::Nonce,
            ),
            (
                r#"{"v":1,"from":"north","to":"south","nc":"not base64"}"#.to_owned(),
                Failed::Nonce,
            ),
        ] {
            assert_eq!(first(&line).err(), Some(why), "{line}");
        }
    }

    #[test]
    fn the_other_lines_are_read_strictly() {
        let calling = || Calling::with("north", "south", [0x11; 32]).unwrap().0;
        let ns = STANDARD.encode([0x22; 32]);
        assert!(calling()
            .keys(&pair(), format!(r#"{{"ns":"{ns}"}}"#).as_bytes())
            .is_ok());
        let short = STANDARD.encode([0x22; 16]);
        for (line, why) in [
            (format!(r#"{{"ns":"{ns}","x":1}}"#), Failed::Line),
            ("{}".to_owned(), Failed::Line),
            (format!(r#"["{ns}"]"#), Failed::Line),
            (format!(r#"{{"ns":"{short}"}}"#), Failed::Nonce),
        ] {
            assert_eq!(
                calling().keys(&pair(), line.as_bytes()).err(),
                Some(why),
                "{line}"
            );
        }
        for line in [
            r#"{"box":"AAAA","x":1}"#,
            "{}",
            r#"["AAAA"]"#,
            r#"{"box":"not base64"}"#,
        ] {
            let (_, listener) = exchange(0x11, 0x22);
            assert_eq!(listener.open(line.as_bytes()).err(), Some(Failed::Line));
        }
    }

    #[test]
    fn a_daemon_never_calls_its_own_name() {
        assert_eq!(Calling::new("north", "north").err(), Some(Failed::SameName));
    }

    #[test]
    fn the_mark_of_a_key_is_equal_only_for_equal_keys() {
        assert_eq!(pair().mark().unwrap(), pair().mark().unwrap());
        assert_ne!(
            pair().mark().unwrap(),
            PairKey::new([7; 32]).mark().unwrap()
        );
        // Not the key, and not a key of any exchange.
        assert_ne!(pair().mark().unwrap(), pair().0);
    }
}
