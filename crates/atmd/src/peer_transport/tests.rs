use super::*;
use openssl::asn1::Asn1Time;
use openssl::bn::BigNum;
use openssl::ec::{EcGroup, EcKey};
use openssl::nid::Nid;
use openssl::x509::extension::{BasicConstraints, ExtendedKeyUsage, KeyUsage};
use openssl::x509::X509NameBuilder;
use std::time::Duration;

const GUARD: Duration = Duration::from_secs(30);

struct TestCert {
    cert: X509,
    key: PKey<Private>,
}

impl TestCert {
    fn new(name: &str, serial: u32, issuer: Option<&Self>) -> Self {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        let key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();
        let mut dn = X509NameBuilder::new().unwrap();
        dn.append_entry_by_text("CN", name).unwrap();
        let dn = dn.build();
        let mut cert = X509::builder().unwrap();
        cert.set_version(2).unwrap();
        cert.set_serial_number(&BigNum::from_u32(serial).unwrap().to_asn1_integer().unwrap())
            .unwrap();
        cert.set_subject_name(&dn).unwrap();
        cert.set_issuer_name(issuer.map_or(&dn, |ca| ca.cert.subject_name()))
            .unwrap();
        cert.set_pubkey(&key).unwrap();
        cert.set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        cert.set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        if let Some(ca) = issuer {
            cert.append_extension(
                ExtendedKeyUsage::new()
                    .server_auth()
                    .client_auth()
                    .build()
                    .unwrap(),
            )
            .unwrap();
            cert.sign(&ca.key, MessageDigest::sha256()).unwrap();
        } else {
            cert.append_extension(BasicConstraints::new().critical().ca().build().unwrap())
                .unwrap();
            cert.append_extension(KeyUsage::new().critical().key_cert_sign().build().unwrap())
                .unwrap();
            cert.sign(&key, MessageDigest::sha256()).unwrap();
        }
        Self {
            cert: cert.build(),
            key,
        }
    }

    fn pin(&self) -> [u8; 32] {
        self.cert
            .digest(MessageDigest::sha256())
            .unwrap()
            .as_ref()
            .try_into()
            .unwrap()
    }
}

struct Identities {
    root: TestCert,
    tower: TestCert,
    spark: TestCert,
    other: TestCert,
}

impl Identities {
    fn new() -> Self {
        let root = TestCert::new("test-ca", 1, None);
        let tower = TestCert::new("tower", 2, Some(&root));
        let spark = TestCert::new("spark", 3, Some(&root));
        // Same issuer AND subject as spark; only the exact certificate is allowed.
        let other = TestCert::new("spark", 4, Some(&root));
        Self {
            root,
            tower,
            spark,
            other,
        }
    }

    fn config(
        &self,
        local: &TestCert,
        name: &'static str,
        expected: &TestCert,
    ) -> PairConfig<&'static str> {
        PairConfig {
            cert: local.cert.clone(),
            key: local.key.clone(),
            ca: self.root.cert.clone(),
            expected: (name, expected.pin()),
        }
    }

    fn pair(
        &self,
        local: &TestCert,
        name: &'static str,
        expected: &TestCert,
    ) -> Pair<&'static str> {
        Pair::new(self.config(local, name, expected)).unwrap()
    }
}

fn budget(cancel: &CancellationToken) -> Budget<'_> {
    Budget {
        until: Instant::now() + GUARD,
        cancel,
    }
}

async fn listen(b: Budget<'_>) -> Listener {
    // Only this test module can bypass production tailnet address validation.
    Listener::bind(TailnetAddr("127.0.0.1:0".parse().unwrap()), b)
        .await
        .unwrap()
}

fn destination(listener: &Listener) -> TailnetAddr {
    TailnetAddr(listener.0.local_addr().unwrap())
}

pub(crate) async fn mail_streams(
    b: Budget<'_>,
) -> (PeerStream<atm_core::HostId>, PeerStream<atm_core::HostId>) {
    let root = TestCert::new("mail-test-ca", 1, None);
    let alpha = TestCert::new("alpha", 2, Some(&root));
    let beta = TestCert::new("beta", 3, Some(&root));
    let config = |local: &TestCert, host: &str, expected: &TestCert| PairConfig {
        cert: local.cert.clone(),
        key: local.key.clone(),
        ca: root.cert.clone(),
        expected: (host.parse().unwrap(), expected.pin()),
    };
    let alpha_pair = Pair::new(config(&alpha, "beta", &beta)).unwrap();
    let beta_pair = Pair::new(config(&beta, "alpha", &alpha)).unwrap();
    let listener = listen(b).await;
    let (client, server) = tokio::join!(
        alpha_pair.connect(destination(&listener), b),
        beta_pair.accept(&listener, b)
    );
    (client.unwrap(), server.unwrap())
}

#[tokio::test]
async fn paired_endpoints_exchange_bytes_with_expected_identity() {
    let ids = Identities::new();
    let tower = ids.pair(&ids.tower, "spark", &ids.spark);
    let spark = ids.pair(&ids.spark, "tower", &ids.tower);
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let listener = listen(b).await;
    let (client, server) = tokio::join!(
        tower.connect(destination(&listener), b),
        spark.accept(&listener, b)
    );
    let (mut client, mut server) = (client.unwrap(), server.unwrap());
    assert_eq!(*client.expected_peer(), "spark");
    assert_eq!(*server.expected_peer(), "tower");
    client.write_all(b"ping", b).await.unwrap();
    let mut data = [0; 4];
    server.read_exact(&mut data, b).await.unwrap();
    assert_eq!(&data, b"ping");
    server.write_all(b"pong", b).await.unwrap();
    client.read_exact(&mut data, b).await.unwrap();
    assert_eq!(&data, b"pong");
}

#[tokio::test]
async fn client_rejects_same_ca_same_name_wrong_leaf() {
    let ids = Identities::new();
    let client = ids.pair(&ids.tower, "spark", &ids.spark);
    let server = ids.pair(&ids.other, "tower", &ids.tower);
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let listener = listen(b).await;
    let (client, _) = tokio::join!(
        client.connect(destination(&listener), b),
        server.accept(&listener, b)
    );
    assert!(matches!(client, Err(TransportError::Tls(_))));
}

#[tokio::test]
async fn server_rejects_same_ca_same_name_wrong_leaf() {
    let ids = Identities::new();
    let client = ids.pair(&ids.other, "tower", &ids.tower);
    let server = ids.pair(&ids.tower, "spark", &ids.spark);
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let listener = listen(b).await;
    let (_, server) = tokio::join!(
        client.connect(destination(&listener), b),
        server.accept(&listener, b)
    );
    assert!(matches!(server, Err(TransportError::Tls(_))));
}

#[tokio::test]
async fn client_rejects_correctly_pinned_leaf_with_untrusted_chain() {
    let ids = Identities::new();
    let rogue_ca = TestCert::new("other-ca", 5, None);
    let rogue = TestCert::new("spark", 6, Some(&rogue_ca));
    let client = ids.pair(&ids.tower, "spark", &rogue);
    let server = ids.pair(&rogue, "tower", &ids.tower);
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let listener = listen(b).await;
    let (client, _) = tokio::join!(
        client.connect(destination(&listener), b),
        server.accept(&listener, b)
    );
    assert!(matches!(client, Err(TransportError::Tls(_))));
}

#[tokio::test]
async fn server_requires_client_certificate() {
    let ids = Identities::new();
    let server = ids.pair(&ids.tower, "spark", &ids.spark);
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let listener = listen(b).await;
    let mut ctx = SslContextBuilder::new(SslMethod::tls_client()).unwrap();
    ctx.set_verify(SslVerifyMode::PEER);
    ctx.cert_store_mut()
        .add_cert(ids.root.cert.clone())
        .unwrap();
    let client = async {
        let tcp = TcpStream::connect(destination(&listener).0).await.unwrap();
        let mut tls = SslStream::new(Ssl::new(&ctx.build()).unwrap(), TcpIo(tcp)).unwrap();
        retry(&mut tls, SslStream::connect).await.unwrap();
        // TLS 1.3 clients can finish locally before the server checks client auth.
        // Keep the connection open until the server sends its alert or closes it.
        retry(&mut tls, |tls| tls.ssl_read(&mut [0])).await
    };
    let (_, server) = tokio::time::timeout(GUARD, async {
        tokio::join!(client, server.accept(&listener, b))
    })
    .await
    .unwrap();
    assert!(matches!(server, Err(TransportError::Tls(_))));
}

#[tokio::test]
async fn stalled_tls_handshake_honors_deadline() {
    let ids = Identities::new();
    let server = ids.pair(&ids.tower, "spark", &ids.spark);
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let listener = listen(b).await;
    let plain = within(b, TcpStream::connect(destination(&listener).0))
        .await
        .unwrap()
        .unwrap();
    // The TCP peer sends no TLS data. Pausing after TCP connect avoids a race
    // between the paused timer auto-advance and real socket setup.
    tokio::time::pause();
    let b = Budget {
        until: Instant::now() + Duration::from_secs(1),
        cancel: &cancel,
    };
    assert!(matches!(
        server.accept(&listener, b).await,
        Err(TransportError::Deadline)
    ));
    drop(plain);
}

#[tokio::test]
async fn stalled_accept_honors_cancellation() {
    let ids = Identities::new();
    let server = ids.pair(&ids.tower, "spark", &ids.spark);
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let listener = listen(b).await;
    let accept = server.accept(&listener, b);
    tokio::pin!(accept);
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(accept.as_mut().poll(cx).is_pending()))
            .await
    );
    cancel.cancel();
    assert!(matches!(accept.await, Err(TransportError::Cancelled)));
}

#[tokio::test]
async fn stalled_authenticated_read_is_cancelled_and_discards_stream() {
    let ids = Identities::new();
    let client = ids.pair(&ids.tower, "spark", &ids.spark);
    let server = ids.pair(&ids.spark, "tower", &ids.tower);
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let listener = listen(b).await;
    let (client, server) = tokio::join!(
        client.connect(destination(&listener), b),
        server.accept(&listener, b)
    );
    let (mut client, server) = (client.unwrap(), server.unwrap());
    let mut bytes = [0; 1];
    {
        let read = client.read_exact(&mut bytes, b);
        tokio::pin!(read);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(read.as_mut().poll(cx).is_pending()))
                .await
        );
        cancel.cancel();
        assert!(matches!(read.await, Err(TransportError::Cancelled)));
    }
    let fresh = CancellationToken::new();
    assert!(matches!(
        client.read_exact(&mut bytes, budget(&fresh)).await,
        Err(TransportError::Closed)
    ));
    drop(server);
}

#[tokio::test]
async fn oversized_io_refused_without_touching_connection() {
    let ids = Identities::new();
    let client = ids.pair(&ids.tower, "spark", &ids.spark);
    let server = ids.pair(&ids.spark, "tower", &ids.tower);
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let listener = listen(b).await;
    let (client, server) = tokio::join!(
        client.connect(destination(&listener), b),
        server.accept(&listener, b)
    );
    let (mut client, mut server) = (client.unwrap(), server.unwrap());
    let mut huge = vec![0; 65_537];
    assert!(matches!(
        client.write_all(&huge, b).await,
        Err(TransportError::TooLarge)
    ));
    assert!(matches!(
        server.read_exact(&mut huge, b).await,
        Err(TransportError::TooLarge)
    ));
    client.write_all(b"a", b).await.unwrap();
    server.read_exact(&mut huge[..1], b).await.unwrap();
    assert_eq!(huge[0], b'a');
}

#[test]
fn rejects_invalid_pair_credentials_before_bind() {
    let ids = Identities::new();
    let mut config = ids.config(&ids.tower, "spark", &ids.spark);
    config.key = ids.other.key.clone();
    assert!(matches!(Pair::new(config), Err(TransportError::Config(_))));
    let mut config = ids.config(&ids.tower, "spark", &ids.spark);
    config.expected.1 = [0; 32];
    assert!(matches!(Pair::new(config), Err(TransportError::InvalidPin)));
}

#[test]
fn production_address_policy_requires_explicit_tailnet_address_and_port() {
    for (addr, allowed) in [
        ("100.64.0.1:42", true),
        ("100.127.255.254:42", true),
        ("[fd7a:115c:a1e0::1]:42", true),
        ("100.64.0.1:0", false),
        ("100.63.255.255:42", false),
        ("100.128.0.1:42", false),
        ("192.168.0.3:42", false),
        ("127.0.0.1:42", false),
        ("0.0.0.0:42", false),
        ("[::]:42", false),
        ("[::1]:42", false),
        ("[fd7a:115c:a1e1::1]:42", false),
        ("[::ffff:100.64.0.1]:42", false),
    ] {
        assert_eq!(
            TailnetAddr::new(addr.parse().unwrap()).is_ok(),
            allowed,
            "{addr}"
        );
    }
}
