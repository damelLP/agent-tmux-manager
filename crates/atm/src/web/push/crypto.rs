//! RFC 8291 encrypted content and RFC 8292 VAPID authentication.

use aes_gcm::{
    aead::{Aead, Key, KeyInit},
    Aes128Gcm, Nonce,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use hkdf::Hkdf;
use p256::{
    ecdsa::{signature::Signer, Signature, SigningKey},
    elliptic_curve::{sec1::ToSec1Point, zeroize::Zeroizing},
    PublicKey, SecretKey,
};
use serde::Serialize;
use sha2::Sha256;

/// Encrypt a single `aes128gcm` record. The sender supplies a fresh key (not the signing
/// key) and salt for every encryption; tests can supply the published fixed inputs.
pub(super) fn encrypt(
    receiver: &PublicKey,
    auth: &[u8; 16],
    ephemeral: &SecretKey,
    salt: &[u8; 16],
    plaintext: &[u8],
) -> Option<Vec<u8>> {
    let receiver_point = receiver.to_sec1_point(false);
    let sender_point = ephemeral.public_key().to_sec1_point(false);
    let shared = ephemeral.diffie_hellman(receiver);
    let mut ikm = Zeroizing::new([0; 32]);
    Hkdf::<Sha256>::new(Some(auth), shared.raw_secret_bytes())
        .expand_multi_info(
            &[
                b"WebPush: info\0",
                receiver_point.as_bytes(),
                sender_point.as_bytes(),
            ],
            &mut *ikm,
        )
        .ok()?;

    let content = Hkdf::<Sha256>::new(Some(salt), ikm.as_ref());
    let mut cek = Zeroizing::new(Key::<Aes128Gcm>::default());
    let mut nonce = Nonce::default();
    content
        .expand(b"Content-Encoding: aes128gcm\0", cek.as_mut_slice())
        .ok()?;
    content
        .expand(b"Content-Encoding: nonce\0", nonce.as_mut_slice())
        .ok()?;

    // RFC 8291 §4: rs must exceed the length including the final delimiter and 16-byte tag.
    // The only record has sequence number zero, so the derived nonce is used unchanged.
    let rs = 4096u32.max(
        u32::try_from(plaintext.len())
            .ok()?
            .checked_add(1 + 16 + 1)?,
    );
    let mut record = plaintext.to_vec();
    record.push(0x02);
    let encrypted = Aes128Gcm::new(&cek)
        .encrypt(&nonce, record.as_slice())
        .ok()?;
    let mut body = Vec::new();
    body.extend_from_slice(salt);
    body.extend_from_slice(&rs.to_be_bytes());
    body.push(u8::try_from(sender_point.as_bytes().len()).ok()?);
    body.extend_from_slice(sender_point.as_bytes());
    body.extend_from_slice(&encrypted);
    Some(body)
}

pub(super) fn token(key: &SecretKey, origin: &str, contact: &str, now: u64) -> Option<String> {
    #[derive(Serialize)]
    struct Claims<'a> {
        aud: &'a str,
        exp: u64,
        sub: &'a str,
    }
    let claims = serde_json::to_vec(&Claims {
        aud: origin,
        exp: now.checked_add(12 * 60 * 60)?,
        sub: contact,
    })
    .ok()?;
    let mut jwt = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
    jwt.push('.');
    URL_SAFE_NO_PAD.encode_string(claims, &mut jwt);
    // JWS uses the fixed 64-byte r || s signature, not DER.
    let signature: Signature = SigningKey::from(key).try_sign(jwt.as_bytes()).ok()?;
    jwt.push('.');
    URL_SAFE_NO_PAD.encode_string(signature.to_bytes(), &mut jwt);
    Some(jwt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::{signature::Verifier, VerifyingKey};
    use serde_json::{json, Value};

    const RECEIVER: &str = concat!(
        "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcx",
        "aOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4"
    );

    fn unbase64(value: &str) -> Vec<u8> {
        URL_SAFE_NO_PAD.decode(value).unwrap()
    }

    #[test]
    fn rfc8291_appendix_a_body_matches_byte_for_byte() {
        let receiver = PublicKey::from_sec1_bytes(&unbase64(RECEIVER)).unwrap();
        let ephemeral =
            SecretKey::from_slice(&unbase64("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw"))
                .unwrap();
        let salt = unbase64("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap();
        let auth = unbase64("BTBZMqHH6r4Tts7J_aSIgg").try_into().unwrap();
        let plaintext = b"When I grow up, I want to be a watermelon";
        let body = encrypt(&receiver, &auth, &ephemeral, &salt, plaintext).unwrap();
        assert_eq!(
            body,
            unbase64(concat!(
                "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml",
                "mlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPT",
                "pK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
            ))
        );
    }

    #[test]
    fn rfc8292_token_has_es256_claims_and_a_valid_raw_signature() {
        // Use a published P-256 key pair to verify against a known SEC1 point.
        let key = SecretKey::from_slice(&unbase64("q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94"))
            .unwrap();
        let origin = "https://push.example.net";
        let contact = "mailto:atm@example.com";
        let jwt = token(&key, origin, contact, 1_453_480_568).unwrap();
        let (message, signature) = jwt.rsplit_once('.').unwrap();
        let (header, claims) = message.split_once('.').unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&unbase64(header)).unwrap(),
            json!({"typ": "JWT", "alg": "ES256"})
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&unbase64(claims)).unwrap(),
            json!({"aud": origin, "exp": 1_453_523_768u64, "sub": contact})
        );
        let signature = Signature::from_slice(&unbase64(signature)).unwrap();
        VerifyingKey::from_sec1_bytes(&unbase64(RECEIVER))
            .unwrap()
            .verify(message.as_bytes(), &signature)
            .unwrap();
    }
}
