//! The browser's subscription and the HTTPS origin that may receive a push.

mod crypto;
pub(super) mod follow;
mod send;

use super::private;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use p256::{
    elliptic_curve::{sec1::ToSec1Point, zeroize::Zeroizing, Generate},
    FieldBytes, PublicKey, SecretKey,
};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    path::Path,
};

const KEY_FILE: &str = "push-key";
pub(super) const ADDRESS_REFUSED: &str = "push service address is not allowed";

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Subscription {
    pub endpoint: String,
    pub keys: Keys,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Keys {
    p256dh: String,
    auth: String,
}

impl Keys {
    pub fn decode(&self) -> Option<(PublicKey, [u8; 16])> {
        let point = URL_SAFE_NO_PAD.decode(&self.p256dh).ok()?;
        if point.len() != 65 || point.first() != Some(&4) {
            return None;
        }
        let key = PublicKey::from_sec1_bytes(&point).ok()?;
        Some((
            key,
            URL_SAFE_NO_PAD.decode(&self.auth).ok()?.try_into().ok()?,
        ))
    }
}

/// Parse a narrow URL form understood the same way by the allow-list and by curl:
/// HTTPS, a literal DNS authority, optional :443, no escaping in the authority.
/// Keep the opaque path/query as received, not decoded or rebuilt.
pub(super) fn origin(endpoint: &str) -> Option<String> {
    if !endpoint
        .bytes()
        .all(|b| b.is_ascii_graphic() && b != b'\\' && b != b'#')
    {
        return None;
    }
    let (scheme, rest) = endpoint.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.split(['/', '?']).next()?;
    let host = authority
        .strip_suffix(":443")
        .unwrap_or(authority)
        .to_ascii_lowercase();
    if host.split('.').any(|label| {
        label.is_empty()
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }) {
        return None;
    }
    (matches!(
        host.as_str(),
        "fcm.googleapis.com" | "updates.push.services.mozilla.com" | "web.push.apple.com"
    ) || host.ends_with(".notify.windows.com"))
    .then(|| format!("https://{host}"))
}

/// Only call with the pairing lock held. A damaged or less private key must not be replaced silently.
pub(super) fn key(root: &Path) -> io::Result<SecretKey> {
    match private::file(&root.join(KEY_FILE), false) {
        Ok(mut file) => {
            let bad_key = || io::Error::new(io::ErrorKind::InvalidData, "invalid web push key");
            let mut bytes = Zeroizing::new(FieldBytes::default());
            file.read_exact(bytes.as_mut_slice())?;
            if file.read(&mut [0])? != 0 {
                return Err(bad_key());
            }
            SecretKey::from_bytes(&bytes).map_err(|_| bad_key())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let key = SecretKey::try_generate().map_err(io::Error::other)?;
            let bytes = Zeroizing::new(key.to_bytes());
            private::replace(root, KEY_FILE, |file| file.write_all(bytes.as_slice()))?;
            Ok(key)
        }
        Err(error) => Err(error),
    }
}

pub(super) fn public_key(key: &SecretKey) -> String {
    URL_SAFE_NO_PAD.encode(key.public_key().to_sec1_point(false).as_bytes())
}

#[cfg(test)]
pub(super) fn test_subscription(endpoint: &str) -> serde_json::Value {
    // P-256 generator and a made-up 16-byte authentication secret.
    serde_json::json!({"endpoint": endpoint, "expirationTime": null, "keys": {
        "p256dh": "BGsX0fLhLEJH-Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT-NC4v4af5uO5-tKfA-eFivOM1drMV7Oy7ZAaDe_UfU",
        "auth": "AAAAAAAAAAAAAAAAAAAAAA",
    }})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::pairing::Pairing;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn push_key_is_private_and_survives_unpair_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pair = |pairing: &Pairing| {
            let code = pairing.issue().unwrap();
            pairing.exchange(Some(&code)).unwrap().unwrap()
        };
        let pairing = Pairing::open(root.to_owned()).unwrap();
        let cookie = pair(&pairing);
        let created = public_key(&pairing.push_key(Some(&cookie)).unwrap().unwrap());
        let path = root.join(KEY_FILE);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::metadata(&path).unwrap().len(), 32);
        pairing.clear().unwrap();
        let reopened = Pairing::open(root.to_owned()).unwrap();
        assert!(reopened.push_key(Some(&cookie)).unwrap().is_none());
        let cookie = pair(&reopened);
        assert_eq!(
            created,
            public_key(&reopened.push_key(Some(&cookie)).unwrap().unwrap())
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(reopened.push_key(Some(&cookie)).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, [0; 32]).unwrap();
        assert!(reopened.push_key(Some(&cookie)).is_err());
        assert_eq!(fs::read(path).unwrap(), [0; 32]);
    }

    #[test]
    fn only_https_push_authorities_are_allowed() {
        for (address, host) in [
            (
                "https://fcm.googleapis.com/fcm/send/made-up",
                "fcm.googleapis.com",
            ),
            (
                "https://updates.push.services.mozilla.com:443/made-up",
                "updates.push.services.mozilla.com",
            ),
            (
                "HTTPS://WEB.PUSH.APPLE.COM/made-up?k=a%2Bb",
                "web.push.apple.com",
            ),
            (
                "https://one.two.notify.windows.com/made-up",
                "one.two.notify.windows.com",
            ),
        ] {
            assert_eq!(
                origin(address),
                Some(format!("https://{host}")),
                "{address}"
            );
        }
        for address in [
            "fcm.googleapis.com/made-up",
            "http://fcm.googleapis.com/made-up",
            "https:///fcm.googleapis.com/made-up",
            "https://fcm.googleapis.com:8443/made-up",
            "https://fcm.googleapis.com:/made-up",
            "https://fcm.googleapis.com:443:443/made-up",
            "https://fcm.googleapis.com.other.example.test/made-up",
            "https://notfcm.googleapis.com/made-up",
            "https://fcm.googleapis.com@other.example.test/made-up",
            "https://@fcm.googleapis.com/made-up",
            "https://someone:password@fcm.googleapis.com/made-up",
            "https://127.0.0.1/made-up",
            "https://[::1]/made-up",
            "https://%66cm.googleapis.com/made-up",
            "https://fcm.googleapis.com\\@other.example.test/made-up",
            "https://fcm.googleapis.com/made-up\n",
            "https://fcm.googleapis.com/made-up#anchor",
            "https://notify.windows.com/made-up",
            "https://notnotify.windows.com/made-up",
            "https://.notify.windows.com/made-up",
            "https://a..notify.windows.com/made-up",
            "https://-a.notify.windows.com/made-up",
        ] {
            assert_eq!(origin(address), None, "{address}");
        }
    }
}
