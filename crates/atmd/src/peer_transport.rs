//! Independent pinned TLS transport. It never parses local IPC. The caller
//! must compare the application Hello to `expected_peer` before any exchange.

use openssl::error::ErrorStack;
use openssl::hash::MessageDigest;
use openssl::pkey::{PKey, Private};
use openssl::ssl::{
    Error as SslError, ErrorCode, Ssl, SslContext, SslContextBuilder, SslMethod,
    SslSessionCacheMode, SslStream, SslVerifyMode, SslVersion,
};
use openssl::x509::X509;
use std::future::Future;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};
use thiserror::Error;
use tokio::io::Interest;
#[cfg(test)]
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::time::{sleep_until, Instant};
use tokio_util::sync::CancellationToken;

// Limit each exact, caller-sized operation; no framing or unbounded read here.
pub(super) const MAX_IO: usize = 64 * 1024;

#[derive(Debug, Error)]
pub(super) enum TransportError {
    #[error("invalid peer TLS configuration: {0}")]
    Config(#[from] ErrorStack),
    #[error("peer TLS failed: {0}")]
    Tls(#[from] SslError),
    #[error("missing peer certificate pin")]
    InvalidPin,
    #[error("peer endpoint needs an explicit tailnet IP and nonzero port")]
    InvalidAddress,
    #[error("peer socket I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("peer operation deadline expired")]
    Deadline,
    #[error("peer operation cancelled")]
    Cancelled,
    #[error("peer connection closed")]
    Closed,
    #[error("peer I/O exceeds {MAX_IO} bytes")]
    TooLarge,
}

#[derive(Clone, Copy)]
pub(super) struct TailnetAddr(pub(super) SocketAddr);

impl TailnetAddr {
    pub(super) fn new(addr: SocketAddr) -> Result<Self, TransportError> {
        // Tailnet ranges: 100.64.0.0/10 and fd7a:115c:a1e0::/48.
        let tailnet = match addr.ip() {
            IpAddr::V4(ip) => ip.to_bits() & 0xffc0_0000 == 0x6440_0000,
            IpAddr::V6(ip) => ip.to_bits() >> 80 == 0xfd7a_115c_a1e0,
        };
        if !tailnet || addr.port() == 0 {
            return Err(TransportError::InvalidAddress);
        }
        Ok(Self(addr))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Budget<'a> {
    pub(super) until: Instant,
    pub(super) cancel: &'a CancellationToken,
}

pub(super) async fn within<T>(
    b: Budget<'_>,
    fut: impl Future<Output = T>,
) -> Result<T, TransportError> {
    tokio::select! {
        biased;
        () = b.cancel.cancelled() => Err(TransportError::Cancelled),
        () = sleep_until(b.until) => Err(TransportError::Deadline),
        result = fut => Ok(result),
    }
}

#[cfg(test)]
struct Listener(TcpListener);

#[cfg(test)]
impl Listener {
    async fn bind(addr: TailnetAddr, b: Budget<'_>) -> Result<Self, TransportError> {
        Ok(Self(within(b, TcpListener::bind(addr.0)).await??))
    }
}

pub(super) struct PairConfig<Id> {
    pub(super) cert: X509,
    pub(super) key: PKey<Private>,
    pub(super) ca: X509,
    pub(super) expected: (Id, [u8; 32]),
}

pub(super) struct Pair<Id> {
    tls: SslContext,
    expected: Id,
}

impl<Id: Clone> Pair<Id> {
    pub(super) fn new(cfg: PairConfig<Id>) -> Result<Self, TransportError> {
        let (expected, pin) = cfg.expected;
        if pin == [0; 32] {
            return Err(TransportError::InvalidPin);
        }
        let mut tls = SslContextBuilder::new(SslMethod::tls())?;
        tls.set_min_proto_version(Some(SslVersion::TLS1_3))?;
        // Require a fresh verified certificate on every connection.
        tls.set_session_cache_mode(SslSessionCacheMode::OFF);
        tls.set_num_tickets(0)?;
        tls.set_certificate(&cfg.cert)?;
        tls.set_private_key(&cfg.key)?;
        tls.check_private_key()?;
        tls.cert_store_mut().add_cert(cfg.ca)?;
        tls.set_verify_callback(
            SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT,
            move |verified, chain| {
                // Never override OpenSSL's chain/purpose checks. Apply the pin
                // only to the leaf, not to a CA or to the cert subject name.
                verified
                    && (chain.error_depth() != 0
                        || chain
                            .current_cert()
                            .and_then(|c| c.digest(MessageDigest::sha256()).ok())
                            .is_some_and(|digest| digest.as_ref() == pin))
            },
        );
        Ok(Self {
            tls: tls.build(),
            expected,
        })
    }

    #[cfg(test)]
    async fn connect(
        &self,
        addr: TailnetAddr,
        b: Budget<'_>,
    ) -> Result<PeerStream<Id>, TransportError> {
        within(b, async {
            let tcp = TcpStream::connect(addr.0).await?;
            self.handshake(tcp, SslStream::connect).await
        })
        .await?
    }

    #[cfg(test)]
    async fn accept(
        &self,
        listener: &Listener,
        b: Budget<'_>,
    ) -> Result<PeerStream<Id>, TransportError> {
        within(b, async {
            let (tcp, _) = listener.0.accept().await?;
            self.handshake(tcp, SslStream::accept).await
        })
        .await?
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn client(
        &self,
        tcp: TcpStream,
        b: Budget<'_>,
    ) -> Result<PeerStream<Id>, TransportError> {
        within(b, self.handshake(tcp, SslStream::connect)).await?
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn server(
        &self,
        tcp: TcpStream,
        b: Budget<'_>,
    ) -> Result<PeerStream<Id>, TransportError> {
        within(b, self.handshake(tcp, SslStream::accept)).await?
    }

    async fn handshake(
        &self,
        tcp: TcpStream,
        method: fn(&mut SslStream<TcpIo>) -> Result<(), SslError>,
    ) -> Result<PeerStream<Id>, TransportError> {
        let mut tls = SslStream::new(Ssl::new(&self.tls)?, TcpIo(tcp))?;
        retry(&mut tls, method).await?;
        Ok(PeerStream {
            tls: Some(tls),
            expected: self.expected.clone(),
            #[cfg(target_os = "linux")]
            pending: Vec::new(),
        })
    }
}

pub(super) struct PeerStream<Id> {
    tls: Option<SslStream<TcpIo>>,
    expected: Id,
    #[cfg(target_os = "linux")]
    pending: Vec<u8>,
}

impl<Id> PeerStream<Id> {
    pub(super) fn expected_peer(&self) -> &Id {
        &self.expected
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn read_line(&mut self, b: Budget<'_>) -> Result<Vec<u8>, TransportError> {
        let mut tls = self.take_stream(0)?;
        let mut line = std::mem::take(&mut self.pending);
        let mut scanned = 0;
        let mut chunk = [0; 4096];
        within(b, async {
            loop {
                if let Some(offset) = line
                    .get(scanned..)
                    .and_then(|tail| tail.iter().position(|&byte| byte == b'\n'))
                {
                    self.pending = line.split_off(scanned + offset + 1);
                    return Ok(());
                }
                scanned = line.len();
                if scanned == MAX_IO {
                    return Err(TransportError::TooLarge);
                }
                let limit = chunk.len().min(MAX_IO - scanned);
                let buf = chunk.get_mut(..limit).ok_or(TransportError::TooLarge)?;
                let n = nonzero(retry(&mut tls, |tls| tls.ssl_read(buf)).await?)?;
                let bytes = buf.get(..n).ok_or(TransportError::TooLarge)?;
                line.extend_from_slice(bytes);
            }
        })
        .await??;
        self.tls = Some(tls);
        Ok(line)
    }

    #[cfg(test)]
    async fn read_exact(
        &mut self,
        mut buf: &mut [u8],
        b: Budget<'_>,
    ) -> Result<(), TransportError> {
        let mut tls = self.take_stream(buf.len())?;
        within(b, async {
            while !buf.is_empty() {
                let n = retry(&mut tls, |tls| tls.ssl_read(buf)).await?;
                buf = buf.get_mut(nonzero(n)?..).ok_or(TransportError::Closed)?;
            }
            Ok::<_, TransportError>(())
        })
        .await??;
        self.tls = Some(tls);
        Ok(())
    }

    pub(super) async fn write_all(
        &mut self,
        mut buf: &[u8],
        b: Budget<'_>,
    ) -> Result<(), TransportError> {
        let mut tls = self.take_stream(buf.len())?;
        within(b, async {
            while !buf.is_empty() {
                let n = retry(&mut tls, |tls| tls.ssl_write(buf)).await?;
                buf = buf.get(nonzero(n)?..).ok_or(TransportError::Closed)?;
            }
            Ok::<_, TransportError>(())
        })
        .await??;
        self.tls = Some(tls);
        Ok(())
    }

    // An interrupted or failed exact transfer might have sent/received a
    // prefix, or OpenSSL might expect the same write buffer on retry. Close
    // rather than leaving a potentially desynchronized stream available.
    fn take_stream(&mut self, len: usize) -> Result<SslStream<TcpIo>, TransportError> {
        if len > MAX_IO {
            return Err(TransportError::TooLarge);
        }
        self.tls.take().ok_or(TransportError::Closed)
    }
}

fn nonzero(n: usize) -> Result<usize, TransportError> {
    (n != 0).then_some(n).ok_or(TransportError::Closed)
}

// OpenSSL's BIO uses std::io traits. Never call blocking socket methods;
// try_read/try_write register WouldBlock with Tokio's readiness tracking.
struct TcpIo(TcpStream);

impl Read for TcpIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.try_read(buf)
    }
}

impl Write for TcpIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.try_write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn retry<T>(
    tls: &mut SslStream<TcpIo>,
    mut op: impl FnMut(&mut SslStream<TcpIo>) -> Result<T, SslError>,
) -> Result<T, TransportError> {
    loop {
        let interest = match op(tls) {
            Ok(result) => return Ok(result),
            Err(err) => match err.code() {
                ErrorCode::WANT_READ => Interest::READABLE,
                ErrorCode::WANT_WRITE => Interest::WRITABLE,
                ErrorCode::ZERO_RETURN => return Err(TransportError::Closed),
                _ => return Err(err.into()),
            },
        };
        tls.get_ref().0.ready(interest).await?;
    }
}

#[cfg(test)]
pub(super) mod tests;
