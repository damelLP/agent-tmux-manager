use std::{net::Ipv4Addr, sync::Arc, time::Duration};

use tokio::{net::UdpSocket, time::timeout};
use whatsapp_rust::{TokioRuntime, voip::transport::connect_relay_media};

#[test]
fn whatsapp_relay_can_generate_its_dtls_certificate() {
    // Same certificate path as whatsapp-rust's native relay, without starting any sockets.
    let provider = rtc_dtls::crypto_provider::default_provider().expect("relay DTLS provider");
    let cert = rtc_dtls::crypto::Certificate::generate_self_signed(
        vec!["wa-voip".to_owned()],
        provider.crypto(),
    )
    .expect("relay DTLS self-signed certificate");
    assert!(!cert.certificate[0].as_ref().is_empty());
}

#[tokio::test]
async fn native_relay_dial_sends_a_dtls_client_hello_on_loopback() {
    // Exercise whatsapp-rust's actual relay dialer up to the first datagram. No real relay,
    // credentials or peer response is needed; cancel the dial when we see the ClientHello.
    let relay = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let connect = connect_relay_media(relay.local_addr().unwrap(), Arc::new(TokioRuntime));
    let mut packet = [0; 2048];
    tokio::select! {
        result = connect => match result {
            Ok(_) => panic!("a silent peer must not complete a relay handshake"),
            Err(error) => panic!("relay dial failed before the ClientHello: {error}"),
        },
        result = timeout(Duration::from_secs(5), relay.recv_from(&mut packet)) => {
            let (len, peer) = result.expect("relay ClientHello timed out").unwrap();
            assert!(peer.ip().is_loopback());
            assert!(len >= 14, "truncated DTLS handshake record");
            assert_eq!(packet[0], 22, "expected a DTLS handshake record");
            assert_eq!(packet[13], 1, "expected a DTLS ClientHello");
        }
    }
}
