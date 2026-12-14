//! One pending local code, and the hashes, expiry times and push subscriptions of paired devices.
//! The shell commands and HTTP server share this file, not an API for issuing or revoking codes.

use super::{
    private,
    push::{self, Subscription},
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use p256::SecretKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const CODE_LIFE: u64 = 5 * 60;
const COOKIE_LIFE: u64 = 90 * 24 * 60 * 60;
const MISSES: u8 = 5;
const COOKIE: &str = "__Host-atm-web";
const FILE: &str = "pairing.json";
pub(super) const BAD_CODE: &str = "The code is not right or has run out. Run atm web pair again.";

#[derive(Default, Deserialize, Serialize)]
struct State {
    pending: Option<Code>,
    devices: Vec<Device>,
}

#[derive(Deserialize, Serialize)]
struct Code {
    digits: [u8; 8],
    until: u64,
    misses: u8,
}

#[derive(Deserialize, Serialize)]
struct Device {
    hash: [u8; 32],
    until: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    subscriptions: Vec<Subscription>,
}

pub(super) enum PushChange {
    Subscribe(Subscription),
    Unsubscribe(String),
}

/// A delivery snapshot. Only this pairing and these exact subscription keys can be
/// revoked by the result of sending to it.
pub(super) struct PushTarget {
    hash: [u8; 32],
    pub subscription: Subscription,
}

#[derive(Clone)]
pub(super) struct Pairing {
    root: PathBuf,
}

impl Pairing {
    pub fn open(root: PathBuf) -> io::Result<Self> {
        let pairing = Self { root };
        // Refuse damaged or improperly protected state even before the first web request.
        pairing.lock()?;
        pairing.load()?;
        Ok(pairing)
    }

    pub fn issue(&self) -> io::Result<String> {
        self.issue_at(now())
    }

    fn issue_at(&self, now: u64) -> io::Result<String> {
        let digits = new_code()?;
        let _lock = self.lock()?;
        let mut state = self.load()?;
        state.pending = Some(Code {
            digits,
            until: now + CODE_LIFE,
            misses: 0,
        });
        self.save(&state)?;
        let [a, b, c, d, e, f, g, h] = digits.map(char::from);
        Ok(format!("{a}{b}{c}{d} {e}{f}{g}{h}"))
    }

    pub fn exchange(&self, code: Option<&str>) -> io::Result<Option<String>> {
        self.exchange_at(code, now())
    }

    fn exchange_at(&self, code: Option<&str>, now: u64) -> io::Result<Option<String>> {
        let _lock = self.lock()?;
        let mut state = self.load()?;
        let Some(mut pending) = state.pending.take() else {
            return Ok(None);
        };
        if now >= pending.until || pending.misses >= MISSES {
            self.save(&state)?;
            return Ok(None);
        }
        if !digits(code).is_some_and(|digits| same(&digits, &pending.digits)) {
            pending.misses += 1;
            if pending.misses < MISSES {
                state.pending = Some(pending);
            }
            self.save(&state)?;
            return Ok(None);
        }
        let mut raw = [0; 32];
        fill(&mut raw)?;
        let token = URL_SAFE_NO_PAD.encode(raw);
        state.devices.retain(|d| d.until > now);
        state.devices.push(Device {
            hash: digest(&token),
            until: now + COOKIE_LIFE,
            subscriptions: Vec::new(),
        });
        self.save(&state)?;
        Ok(Some(cookie(&token)))
    }

    pub fn valid(&self, header: Option<&str>) -> bool {
        self.valid_at(header, now())
    }

    fn valid_at(&self, header: Option<&str>, now: u64) -> bool {
        let Some(token) = token(header) else {
            return false;
        };
        let hash = digest(token);
        self.load()
            .is_ok_and(|state| find(&state, &hash, now).is_some())
    }

    pub fn push_key(&self, header: Option<&str>) -> io::Result<Option<SecretKey>> {
        let Some(hash) = token(header).map(digest) else {
            return Ok(None);
        };
        let _lock = self.lock()?;
        if find(&self.load()?, &hash, now()).is_none() {
            return Ok(None);
        }
        push::key(&self.root).map(Some)
    }

    pub fn update_push(&self, header: Option<&str>, change: PushChange) -> io::Result<bool> {
        self.update_push_at(header, change, now)
    }

    fn update_push_at(
        &self,
        header: Option<&str>,
        change: PushChange,
        clock: impl FnOnce() -> u64,
    ) -> io::Result<bool> {
        let Some(hash) = token(header).map(digest) else {
            return Ok(false);
        };
        let _lock = self.lock()?;
        let mut state = self.load()?;
        let now = clock();
        state.devices.retain(|d| d.until > now);
        // Body reads run outside the lock. Reauthorize against this snapshot, not the one
        // from before reading the request, so an in-flight request cannot undo an unpair.
        let Some(index) = find(&state, &hash, now) else {
            return Ok(false);
        };
        if let PushChange::Subscribe(new) = &change {
            // A repeated subscription is a replacement, even from a newly paired browser.
            for device in &mut state.devices {
                device
                    .subscriptions
                    .retain(|old| old.endpoint != new.endpoint);
            }
        }
        let Some(device) = state.devices.get_mut(index) else {
            return Ok(false);
        };
        match change {
            PushChange::Subscribe(new) => device.subscriptions.push(new),
            PushChange::Unsubscribe(endpoint) => {
                device.subscriptions.retain(|old| old.endpoint != endpoint);
            }
        }
        self.save(&state)?;
        Ok(true)
    }

    pub fn push_targets(&self) -> io::Result<Option<(SecretKey, Vec<PushTarget>)>> {
        let _lock = self.lock()?;
        let mut state = self.load()?;
        let now = now();
        let before = state.devices.len();
        state.devices.retain(|d| d.until > now);
        if state.devices.len() != before {
            self.save(&state)?;
        }
        let targets: Vec<_> = state
            .devices
            .into_iter()
            .flat_map(|device| {
                device
                    .subscriptions
                    .into_iter()
                    .map(move |subscription| PushTarget {
                        hash: device.hash,
                        subscription,
                    })
            })
            .collect();
        if targets.is_empty() {
            return Ok(None);
        }
        Ok(Some((push::key(&self.root)?, targets)))
    }

    /// Recheck the exact subscription before starting the send. Only start the child in
    /// this closure; never write its body or wait for it with the pairing lock held.
    pub fn start_push<T>(
        &self,
        target: &PushTarget,
        start: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        let _lock = self.lock()?;
        let now = now();
        if !self.load()?.devices.iter().any(|device| {
            same(&device.hash, &target.hash)
                && device.until > now
                && device.subscriptions.contains(&target.subscription)
        }) {
            return Ok(None);
        }
        start().map(Some)
    }

    pub fn remove_gone_push(&self, target: &PushTarget) -> io::Result<()> {
        let _lock = self.lock()?;
        let mut state = self.load()?;
        let now = now();
        if let Some(device) = state
            .devices
            .iter_mut()
            .find(|d| same(&d.hash, &target.hash) && d.until > now)
        {
            let before = device.subscriptions.len();
            device
                .subscriptions
                .retain(|sub| sub != &target.subscription);
            if device.subscriptions.len() != before {
                self.save(&state)?;
            }
        }
        Ok(())
    }

    pub fn clear(&self) -> io::Result<()> {
        let _lock = self.lock()?;
        self.save(&State::default())
    }

    fn lock(&self) -> io::Result<File> {
        let lock = private::file(&self.root.join("pairing.lock"), true)?;
        lock.lock()?;
        Ok(lock)
    }

    fn load(&self) -> io::Result<State> {
        match private::file(&self.root.join(FILE), false) {
            Ok(mut file) => {
                let mut data = Vec::new();
                file.read_to_end(&mut data)?;
                serde_json::from_slice(&data).map_err(io::Error::other)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e),
        }
    }

    fn save(&self, state: &State) -> io::Result<()> {
        private::replace(&self.root, FILE, |file| {
            serde_json::to_writer(&mut *file, state)?;
            file.write_all(b"\n")
        })
    }
}

pub(super) fn from_dir(dir: &Path) -> Result<Pairing, String> {
    Pairing::open(dir.to_owned()).map_err(|e| format!("web pairing: {e}"))
}

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn fill(bytes: &mut [u8]) -> io::Result<()> {
    getrandom::fill(bytes).map_err(io::Error::other)
}

fn new_code() -> io::Result<[u8; 8]> {
    const VALUES: u32 = 100_000_000;
    const CUT: u32 = u32::MAX - u32::MAX % VALUES;
    loop {
        let mut bytes = [0; 4];
        fill(&mut bytes)?;
        let n = u32::from_le_bytes(bytes);
        if n < CUT {
            let mut code = [b'0'; 8];
            let mut number = n % VALUES;
            for digit in code.iter_mut().rev() {
                *digit += (number % 10) as u8;
                number /= 10;
            }
            return Ok(code);
        }
    }
}

fn digits(code: Option<&str>) -> Option<[u8; 8]> {
    let code = code?.trim().as_bytes();
    let mut out = [0; 8];
    match code {
        [a, b, c, d, b' ', e, f, g, h] => out = [*a, *b, *c, *d, *e, *f, *g, *h],
        eight if eight.len() == 8 => out.copy_from_slice(eight),
        _ => return None,
    }
    out.iter().all(u8::is_ascii_digit).then_some(out)
}

fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn same<const N: usize>(a: &[u8; N], b: &[u8; N]) -> bool {
    // Consume the full difference; do not lower this to a string comparison that can stop early.
    std::hint::black_box(a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y))) == 0
}

fn find(state: &State, hash: &[u8; 32], now: u64) -> Option<usize> {
    state
        .devices
        .iter()
        .position(|d| same(&d.hash, hash) && d.until > now)
}

fn token(header: Option<&str>) -> Option<&str> {
    let mut cookies = header?
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .filter_map(|(key, value)| (key == COOKIE).then_some(value));
    let value = cookies.next()?;
    (cookies.next().is_none()
        && value.len() == 43
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(value)
}

fn cookie(token: &str) -> String {
    format!("{COOKIE}={token}; Path=/; Max-Age={COOKIE_LIFE}; Secure; HttpOnly; SameSite=Strict")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    const ENDPOINT: &str = "https://fcm.googleapis.com/fcm/send/made-up";

    fn paired_at(pairing: &Pairing, at: u64) -> String {
        let code = pairing.issue_at(at).unwrap();
        let cookie = pairing.exchange_at(Some(&code), at).unwrap().unwrap();
        cookie.split(';').next().unwrap().to_owned()
    }

    fn subscribe(endpoint: &str) -> PushChange {
        PushChange::Subscribe(serde_json::from_value(push::test_subscription(endpoint)).unwrap())
    }

    #[test]
    fn push_subscriptions_follow_the_pairing_that_saved_them() {
        let dir = tempfile::tempdir().unwrap();
        let pairing = Pairing::open(dir.path().to_owned()).unwrap();
        let first = paired_at(&pairing, 100);
        let second = paired_at(&pairing, 101);
        let update = |cookie: &str, change| {
            assert!(pairing
                .update_push_at(Some(cookie), change, || 101)
                .unwrap());
        };
        let disk = dir.path().join(FILE);
        // A pairing created before push has no subscriptions field.
        assert!(!fs::read_to_string(&disk).unwrap().contains("subscriptions"));
        update(&first, subscribe(ENDPOINT));
        update(&first, subscribe(ENDPOINT));
        assert_eq!(pairing.load().unwrap().devices[0].subscriptions.len(), 1);
        update(&second, subscribe(ENDPOINT));
        update(&first, PushChange::Unsubscribe(ENDPOINT.into()));
        let state = pairing.load().unwrap();
        assert!(state.devices[0].subscriptions.is_empty());
        assert!(same(
            &state.devices[1].hash,
            &digest(token(Some(&second)).unwrap())
        ));
        assert_eq!(state.devices[1].subscriptions.len(), 1);
        assert_eq!(state.devices[1].subscriptions[0].endpoint, ENDPOINT);
        let data = fs::read_to_string(&disk).unwrap();
        assert!(!data.contains(token(Some(&second)).unwrap()));
        assert_eq!(
            fs::metadata(&disk).unwrap().permissions().mode() & 0o777,
            0o600
        );
        update(&second, PushChange::Unsubscribe(ENDPOINT.into()));
        assert!(pairing.load().unwrap().devices[1].subscriptions.is_empty());
        update(&first, subscribe(ENDPOINT));
        update(
            &second,
            subscribe("https://fcm.googleapis.com/fcm/send/second"),
        );
        let expired = 100 + COOKIE_LIFE;
        assert!(!pairing
            .update_push_at(Some(&first), subscribe(ENDPOINT), || expired)
            .unwrap());
        paired_at(&pairing, expired);
        let state = pairing.load().unwrap();
        assert_eq!(state.devices.len(), 2);
        assert_eq!(state.devices[0].subscriptions.len(), 1);
        assert!(state.devices[1].subscriptions.is_empty());
        assert!(!fs::read_to_string(&disk).unwrap().contains(ENDPOINT));
        pairing.clear().unwrap();
        assert!(pairing.load().unwrap().devices.is_empty());
    }

    #[test]
    fn gone_push_does_not_change_an_expired_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let pairing = Pairing::open(dir.path().to_owned()).unwrap();
        let cookie = paired_at(&pairing, now());
        assert!(pairing
            .update_push(Some(&cookie), subscribe(ENDPOINT))
            .unwrap());
        let (_, targets) = pairing.push_targets().unwrap().unwrap();
        let target = targets.first().unwrap();
        {
            let _lock = pairing.lock().unwrap();
            let mut state = pairing.load().unwrap();
            state.devices[0].until = 0;
            pairing.save(&state).unwrap();
        }
        let file = dir.path().join(FILE);
        let before = fs::read(&file).unwrap();
        pairing.remove_gone_push(target).unwrap();
        assert_eq!(fs::read(file).unwrap(), before);
    }

    #[test]
    fn one_time_code_expiry_and_attempt_budget() {
        let dir = tempfile::tempdir().unwrap();
        let pairing = Pairing::open(dir.path().to_owned()).unwrap();
        let at = 100;
        assert!(pairing.exchange_at(None, at).unwrap().is_none());
        let code = pairing.issue_at(at).unwrap();
        assert!(pairing
            .exchange_at(Some(&code), at + CODE_LIFE)
            .unwrap()
            .is_none());
        let code = pairing.issue_at(at).unwrap();
        for _ in 0..MISSES {
            assert!(pairing.exchange_at(None, at).unwrap().is_none());
        }
        assert!(pairing.exchange_at(Some(&code), at).unwrap().is_none());
        let code = pairing.issue_at(at).unwrap();
        let cookie = pairing.exchange_at(Some(&code), at).unwrap().unwrap();
        let raw = cookie.split(';').next().unwrap();
        assert!(pairing.exchange_at(Some(&code), at).unwrap().is_none());
        assert_eq!(
            URL_SAFE_NO_PAD
                .decode(token(Some(raw)).unwrap())
                .unwrap()
                .len(),
            32
        );
        let disk = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
        assert!(!disk.contains(token(Some(raw)).unwrap()));
        assert!(cookie.contains("Max-Age=7776000"));
        assert!(pairing.valid_at(Some(raw), at + COOKIE_LIFE - 1));
        assert!(!pairing.valid_at(Some(raw), at + COOKIE_LIFE));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(FILE)).unwrap(),
            disk
        );
        pairing.clear().unwrap();
        assert!(!pairing.valid_at(Some(raw), at));
    }
}
