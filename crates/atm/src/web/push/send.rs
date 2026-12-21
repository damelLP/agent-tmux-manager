//! Send with curl; the program is injected in tests, never through the process environment.

use super::{crypto, origin, public_key};
use crate::web::{
    pairing::{self, Pairing, PushTarget},
    CALL, STOP,
};
use p256::{elliptic_curve::Generate, SecretKey};
use serde_json::json;
use std::{
    ffi::OsStr,
    io::Write,
    process::{Command, Stdio},
    sync::atomic::Ordering,
};

pub(in crate::web) fn send(pairing: &Pairing, agent: &str, contact: &str, program: &OsStr) {
    match pairing.push_targets() {
        Ok(Some((key, targets))) => {
            for target in &targets {
                if STOP.load(Ordering::Relaxed) {
                    break;
                }
                if let Err(reason) = deliver(pairing, target, &key, agent, contact, program) {
                    eprintln!("atm web: push delivery failed: {reason}");
                }
            }
        }
        Ok(None) => (),
        Err(_) => eprintln!("atm web: could not read push state"),
    }
}

// Return only fixed diagnostics: an endpoint is a capability, and even a curl error or
// a response from the push service can repeat it. These details never reach the log.
fn deliver(
    pairing: &Pairing,
    target: &PushTarget,
    signing: &SecretKey,
    agent: &str,
    contact: &str,
    program: &OsStr,
) -> Result<(), &'static str> {
    let subscription = &target.subscription;
    let audience = origin(&subscription.endpoint).ok_or("push service address is not allowed")?;
    let (receiver, auth) = subscription
        .keys
        .decode()
        .ok_or("invalid subscription keys")?;
    let jwt =
        crypto::token(signing, &audience, contact, pairing::now()).ok_or("could not sign token")?;
    let authorization = format!("Authorization: vapid t={jwt}, k={}", public_key(signing));
    let ephemeral = SecretKey::try_generate().map_err(|_| "could not generate a push key")?;
    let mut salt = [0; 16];
    getrandom::fill(&mut salt).map_err(|_| "could not generate a push salt")?;
    let payload = json!({"agent": agent}).to_string();
    let body = crypto::encrypt(&receiver, &auth, &ephemeral, &salt, payload.as_bytes())
        .ok_or("could not encrypt push message")?;
    let timeout = CALL.as_secs().to_string();
    let mut curl = Command::new(program);
    curl.args([
        "-q", // First: do not load flags from curlrc.
        "--proto",
        "=https",
        "--max-redirs",
        "0",
        "--globoff", // An opaque URL names one subscription, not a list or range.
        "--max-time",
        &timeout,
        "--path-as-is",
        "--noproxy",
        "*",
        "--fail-with-body",
        "--silent",
        "--output",
        "/dev/null",
        "--write-out",
        "%{http_code}",
        "--header",
        "Content-Type: application/octet-stream",
        "--header",
        "Content-Encoding: aes128gcm",
        "--header",
        "TTL: 86400",
        "--header",
        "Urgency: high",
        "--header",
        &authorization,
        "--data-binary",
        "@-",
        "--",
        &subscription.endpoint,
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    let Some(mut child) = pairing
        .start_push(target, || curl.spawn())
        .map_err(|_| "could not start curl")?
    else {
        // Unsubscribed, unpaired or expired while taking this snapshot or preparing the request.
        return Ok(());
    };
    let wrote = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(&body).is_ok());
    let output = child
        .wait_with_output()
        .map_err(|_| "could not wait for curl")?;
    match output.stdout.as_slice() {
        // Curl's HTTP error (22) confirms the response. A timeout (28) can still
        // report a status read before the transfer stalled; that is not a removal.
        b"404" | b"410" if output.status.code() == Some(22) => pairing
            .remove_gone_push(target)
            .map_err(|_| "could not remove gone subscription"),
        [b'2', b'0'..=b'9', b'0'..=b'9'] if wrote && output.status.success() => Ok(()),
        _ if output.status.code() == Some(28) => Err("curl timed out"),
        _ => Err("curl did not deliver the notification"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{pairing::PushChange, push::test_subscription};
    use aes_gcm::{aead::Aead, Aes128Gcm, KeyInit, Nonce};
    use hkdf::Hkdf;
    use p256::{elliptic_curve::sec1::ToSec1Point, PublicKey};
    use serde_json::{json, Value};
    use sha2::Sha256;
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

    const ENDPOINT: &str = "https://fcm.googleapis.com/fcm/send/made-up";
    const CONTACT: &str = "mailto:atm@example.com";

    struct StandIn {
        dir: tempfile::TempDir,
        pairing: Pairing,
        cookie: String,
        program: PathBuf,
    }

    impl StandIn {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let program = dir.path().join("curl");
            fs::write(
                &program,
                br#"#!/bin/sh
set -eu
base=${0%/*}
printf 'called\n' >> "$base/calls"
printf '%s\n' "$@" > "$base/args"
cat > "$base/body"
read -r code result < "$base/reply"
printf '%s' "$code"
printf 'made-up push diagnostics (not for the logs)\n' >&2
exit "$result"
"#,
            )
            .unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
            let pairing = Pairing::open(dir.path().to_owned()).unwrap();
            let code = pairing.issue().unwrap();
            let cookie = pairing.exchange(Some(&code)).unwrap().unwrap();
            Self {
                dir,
                pairing,
                cookie,
                program,
            }
        }

        fn save(&self, subscription: Value) {
            assert!(self
                .pairing
                .update_push(
                    Some(&self.cookie),
                    PushChange::Subscribe(serde_json::from_value(subscription).unwrap())
                )
                .unwrap());
        }

        fn reply(&self, reply: &str) {
            fs::write(self.dir.path().join("reply"), reply).unwrap();
        }
    }

    fn decrypt(receiver: &SecretKey, auth: &[u8; 16], body: &[u8]) -> Vec<u8> {
        // Decode the actual wire bytes rather than reusing the production key derivation.
        let salt = &body[..16];
        let rs = u32::from_be_bytes(body[16..20].try_into().unwrap());
        assert_eq!(body[20], 65);
        let (sender_bytes, encrypted) = body[21..].split_at(usize::from(body[20]));
        assert!(encrypted.len() < rs as usize);
        let sender = PublicKey::from_sec1_bytes(sender_bytes).unwrap();
        let shared = receiver.diffie_hellman(&sender);
        let receiver_point = receiver.public_key().to_sec1_point(false);
        let info = [
            b"WebPush: info\0".as_slice(),
            receiver_point.as_bytes(),
            sender_bytes,
        ]
        .concat();
        let mut ikm = [0; 32];
        Hkdf::<Sha256>::new(Some(auth), shared.raw_secret_bytes())
            .expand(&info, &mut ikm)
            .unwrap();
        let extract = Hkdf::<Sha256>::new(Some(salt), &ikm);
        let mut cek = [0; 16];
        let mut nonce = [0; 12];
        extract
            .expand(b"Content-Encoding: aes128gcm\0", &mut cek)
            .unwrap();
        extract
            .expand(b"Content-Encoding: nonce\0", &mut nonce)
            .unwrap();
        let mut clear = Aes128Gcm::new(&cek.into())
            .decrypt(&Nonce::from(nonce), encrypted)
            .unwrap();
        assert_eq!(clear.pop(), Some(2));
        clear
    }

    #[test]
    fn push_sends_only_the_agent_encrypted_over_https() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        const OPAQUE: &str = "https://fcm.googleapis.com/fcm/send/made-up-[1-2]?opaque=a%2Bb";
        let stand = StandIn::new();
        stand.reply("201 0\n");
        let receiver = SecretKey::from_slice(&[7; 32]).unwrap();
        let auth = [9; 16];
        stand.save(json!({"endpoint": OPAQUE, "keys": {
            "auth": URL_SAFE_NO_PAD.encode(auth),
            "p256dh": super::super::public_key(&receiver),
        }}));
        send(
            &stand.pairing,
            "reviewer",
            CONTACT,
            stand.program.as_os_str(),
        );
        let args = fs::read_to_string(stand.dir.path().join("args")).unwrap();
        let args: Vec<_> = args.lines().collect();
        assert_eq!(args.first(), Some(&"-q"));
        assert_eq!(args.last_chunk(), Some(&["--", OPAQUE]));
        assert_eq!(args.iter().filter(|arg| **arg == OPAQUE).count(), 1);
        for required in [
            ["--proto", "=https"],
            ["--max-redirs", "0"],
            ["--max-time", "10"],
            ["--noproxy", "*"],
            ["--data-binary", "@-"],
            ["--header", "Content-Encoding: aes128gcm"],
            ["--header", "TTL: 86400"],
            ["--header", "Urgency: high"],
        ] {
            assert!(args.windows(2).any(|pair| pair == required), "{required:?}");
        }
        for flag in ["--globoff", "--fail-with-body", "--path-as-is"] {
            assert!(args.contains(&flag), "{flag}");
        }
        assert!(!args.contains(&"--location"));
        assert!(args
            .iter()
            .any(|arg| arg.starts_with("Authorization: vapid t=") && arg.contains(", k=")));
        let body = fs::read(stand.dir.path().join("body")).unwrap();
        assert_eq!(decrypt(&receiver, &auth, &body), br#"{"agent":"reviewer"}"#);
        // The same subscription and payload still use a new salt and ECDH key.
        send(
            &stand.pairing,
            "reviewer",
            CONTACT,
            stand.program.as_os_str(),
        );
        let next = fs::read(stand.dir.path().join("body")).unwrap();
        assert_ne!(body[..16], next[..16]);
        assert_ne!(body[21..86], next[21..86]);
        assert_eq!(decrypt(&receiver, &auth, &next), br#"{"agent":"reviewer"}"#);
    }

    #[test]
    fn push_removes_only_gone_subscriptions_and_never_retries() {
        for (reply, gone) in [
            ("404 22\n", true),
            ("410 22\n", true),
            ("403 22\n", false),
            ("302 0\n", false),
            ("000 7\n", false),
            ("000 28\n", false),
            ("404 28\n", false),
        ] {
            let stand = StandIn::new();
            stand.reply(reply);
            stand.save(test_subscription(ENDPOINT));
            let (key, targets) = stand.pairing.push_targets().unwrap().unwrap();
            let result = deliver(
                &stand.pairing,
                &targets[0],
                &key,
                "reviewer",
                CONTACT,
                stand.program.as_os_str(),
            );
            assert_eq!(result.is_ok(), gone, "{reply}");
            if reply.ends_with(" 28\n") {
                assert_eq!(result, Err("curl timed out"));
            }
            assert_eq!(
                stand.pairing.push_targets().unwrap().is_none(),
                gone,
                "{reply}"
            );
            assert_eq!(
                fs::read_to_string(stand.dir.path().join("calls")).unwrap(),
                "called\n"
            );
        }
    }

    #[test]
    fn push_never_starts_curl_for_an_unlisted_or_revoked_subscription() {
        let stand = StandIn::new();
        // Simulate already persisted data, bypassing admission in the HTTP route.
        stand.save(test_subscription("https://push.example.test/made-up"));
        let (key, refused) = stand.pairing.push_targets().unwrap().unwrap();
        assert!(deliver(
            &stand.pairing,
            &refused[0],
            &key,
            "reviewer",
            CONTACT,
            stand.program.as_os_str()
        )
        .is_err());
        assert!(!stand.dir.path().join("args").exists());
        stand.save(test_subscription(ENDPOINT));
        let (_, targets) = stand.pairing.push_targets().unwrap().unwrap();
        let target = targets
            .iter()
            .find(|target| target.subscription.endpoint == ENDPOINT)
            .unwrap();
        stand.pairing.clear().unwrap();
        deliver(
            &stand.pairing,
            target,
            &key,
            "reviewer",
            CONTACT,
            stand.program.as_os_str(),
        )
        .unwrap();
        assert!(!stand.dir.path().join("args").exists());
    }

    #[test]
    fn push_gone_response_cannot_remove_a_refreshed_subscription() {
        let stand = StandIn::new();
        stand.save(test_subscription(ENDPOINT));
        let (_, targets) = stand.pairing.push_targets().unwrap().unwrap();
        let mut refreshed = test_subscription(ENDPOINT);
        refreshed["keys"]["auth"] = json!("AQEBAQEBAQEBAQEBAQEBAQ");
        stand.save(refreshed);
        stand.pairing.remove_gone_push(&targets[0]).unwrap();
        let (_, saved) = stand.pairing.push_targets().unwrap().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].subscription.keys.decode().unwrap().1, [1; 16]);
    }
}
