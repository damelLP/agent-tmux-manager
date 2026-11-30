use super::{device::Device, Error, HostId, Pair, PairConfig, TailnetAddr, MAX_IO};
use openssl::{hash::MessageDigest, pkey::PKey, x509::X509};
use serde::Deserialize;
use std::{
    fs::File,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use tokio::net::TcpSocket;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    host: HostId,
    peer_host: HostId,
    bind: std::net::SocketAddr,
    peer: std::net::SocketAddr,
    certificate: PathBuf,
    private_key: PathBuf,
    ca: PathBuf,
    peer_sha256: String,
}

pub(super) struct Config {
    pub(super) host: HostId,
    pub(super) peer_host: HostId,
    pub(super) bind: TailnetAddr,
    pub(super) peer: TailnetAddr,
    pub(super) tls: Pair<HostId>,
}

impl Config {
    pub(super) fn load(path: &Path) -> Result<Self, Error> {
        let bytes = read_file(path)?;
        let cfg: FileConfig = std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| toml::from_str(text).ok())
            .ok_or(Error::Config("invalid peer TOML"))?;
        let bind = TailnetAddr::new(cfg.bind)?;
        let peer = TailnetAddr::new(cfg.peer)?;
        if cfg.host == cfg.peer_host
            || cfg.bind.ip() == cfg.peer.ip()
            || cfg.bind.is_ipv4() != cfg.peer.is_ipv4()
        {
            return Err(Error::Config(
                "expected distinct hosts and addresses of the same family",
            ));
        }
        let pin =
            parse_pin(&cfg.peer_sha256).ok_or(Error::Config("expected a 64-digit SHA-256 pin"))?;
        let cert = X509::from_pem(&read_file(&cfg.certificate)?)?;
        let key = PKey::private_key_from_pem(&read_file(&cfg.private_key)?)?;
        let ca = X509::from_pem(&read_file(&cfg.ca)?)?;
        if cert.digest(MessageDigest::sha256())?.as_ref() == pin {
            return Err(Error::Config(
                "peer pin must not match the local certificate",
            ));
        }
        let tls = Pair::new(PairConfig {
            cert,
            key,
            ca,
            expected: (cfg.peer_host.clone(), pin),
        })?;
        Ok(Self {
            host: cfg.host,
            peer_host: cfg.peer_host,
            bind,
            peer,
            tls,
        })
    }

    pub(super) fn socket(&self, device: Device) -> Result<TcpSocket, Error> {
        let socket = if self.bind.0.is_ipv4() {
            TcpSocket::new_v4()?
        } else {
            TcpSocket::new_v6()?
        };
        // Bind both sides to this device, not merely a source address: Linux
        // otherwise accepts traffic for a local IP on a different interface.
        device.bind(&socket)?;
        Ok(socket)
    }
}

fn read_file(path: &Path) -> Result<Vec<u8>, Error> {
    if !path.is_absolute() {
        return Err(Error::Config(
            "peer configuration and credentials need absolute paths",
        ));
    }
    // Even regular files can hang on a stuck mount. The whole config read
    // runs once on a detached thread, never on the daemon's runtime.
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::Config(
            "peer configuration and credentials must be regular files",
        ));
    }
    let mut data = Vec::new();
    file.take(MAX_IO as u64 + 1).read_to_end(&mut data)?;
    if data.len() > MAX_IO {
        return Err(Error::Config(
            "peer configuration or credential exceeds 64 KiB",
        ));
    }
    Ok(data)
}

fn parse_pin(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut pin = [0; 32];
    for (i, byte) in pin.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(pin)
}
