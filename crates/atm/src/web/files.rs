//! Message-named files have their own sandbox, including when opened as top-level documents.

use super::{http_header, Daemon, Fault};
use atm_protocol::{HistoryFileLine, HistoryFileParams};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::json;
use std::{
    fs::File,
    io::{Seek, Write},
    path::Path,
    time::Duration,
};
use tiny_http::{Header, Request, Response, StatusCode};

const PREFIX: &str = "/api/files/";
const CSP: &str =
    "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; frame-ancestors 'self'";
const WAIT: Duration = Duration::from_secs(3);
const TEXT: &str = "text/plain; charset=utf-8";

pub(super) fn route(path: &str) -> Option<&str> {
    path.strip_prefix(PREFIX)
}

pub(super) fn is_request(request: &Request) -> bool {
    route(request.url().split('?').next().unwrap_or_default()).is_some()
}

fn headers(mime: &str) -> Result<Vec<Header>, Fault> {
    Ok(vec![
        http_header("Content-Type", mime)?,
        http_header("Cache-Control", "no-store")?,
        http_header("Referrer-Policy", "no-referrer")?,
        http_header("X-Content-Type-Options", "nosniff")?,
        http_header("Content-Security-Policy", CSP)?,
    ])
}

pub(super) fn error(request: Request, status: u16, reason: String) {
    // These headers are ASCII constants. If they cannot be made, send no content.
    let reply = match headers(TEXT) {
        Ok(headers) => headers.into_iter().fold(
            Response::from_string(reason).with_status_code(status),
            Response::with_header,
        ),
        Err(_) => Response::from_string(String::new()).with_status_code(500),
    };
    let _ = request.respond(reply);
}

pub(super) fn prepare(
    daemon: &Daemon,
    state: &Path,
    id: &str,
    query: &str,
) -> Result<Response<File>, Fault> {
    let id = id.parse().map_err(|_| Fault::bad("invalid message id"))?;
    let path = query
        .strip_prefix("path=")
        .filter(|path| !path.contains('&'))
        .and_then(decode)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| Fault::bad("expected one file path"))?;
    daemon.owner()?;
    let mut lines = daemon.open("history.file", json!(HistoryFileParams { id, path }))?;
    let bad = || Fault(502, "atmd returned an incomplete or invalid file".into());
    let header = lines.next(Some(WAIT))?.ok_or_else(bad)?;
    let HistoryFileLine::File { name, bytes } =
        serde_json::from_value(header).map_err(|_| bad())?
    else {
        return Err(bad());
    };
    let length = usize::try_from(bytes).map_err(|_| bad())?;
    let disk = |_| {
        Fault(
            500,
            "could not stage the file in atm web's state folder".into(),
        )
    };
    // Don't start the HTTP answer until the entire declared body is in hand. In particular,
    // tiny_http cannot shut down a kept-alive connection from its request handler on a short read.
    let mut file = tempfile::tempfile_in(state).map_err(disk)?;
    let mut remaining = bytes;
    while let Some(line) = lines.next(Some(WAIT))? {
        let HistoryFileLine::Chunk(chunk) = serde_json::from_value(line).map_err(|_| bad())? else {
            return Err(bad());
        };
        let chunk = STANDARD.decode(chunk).map_err(|_| bad())?;
        if chunk.is_empty() || chunk.len() as u64 > remaining {
            return Err(bad());
        }
        file.write_all(&chunk).map_err(disk)?;
        remaining -= chunk.len() as u64;
    }
    if remaining != 0 {
        return Err(bad());
    }
    file.rewind().map_err(disk)?;
    let (mime, kind) = media(&name);
    let mut headers = headers(mime)?;
    if kind == Kind::Download {
        let mut disposition = "attachment; filename*=UTF-8''".to_owned();
        for byte in name.bytes() {
            use std::fmt::Write as _;
            write!(disposition, "%{byte:02X}").map_err(|_| Fault::internal())?;
        }
        headers.push(http_header("Content-Disposition", &disposition)?);
    }
    Ok(
        Response::new(StatusCode(200), headers, file, Some(length), None)
            .with_chunked_threshold(usize::MAX),
    )
}

fn decode(value: &str) -> Option<String> {
    let mut bytes = value.bytes();
    let mut out = Vec::new();
    while let Some(byte) = bytes.next() {
        out.push(match byte {
            b'%' => {
                let high = char::from(bytes.next()?).to_digit(16)? as u8;
                let low = char::from(bytes.next()?).to_digit(16)? as u8;
                high * 16 + low
            }
            b'+' => b' ',
            plain => plain,
        });
    }
    String::from_utf8(out).ok()
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Preview,
    Picture,
    Download,
}

pub(super) fn media(name: &str) -> (&'static str, Kind) {
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    match ext.as_deref() {
        Some("html" | "htm") => ("text/html; charset=utf-8", Kind::Preview),
        Some("png") => ("image/png", Kind::Picture),
        Some("jpg" | "jpeg") => ("image/jpeg", Kind::Picture),
        Some("gif") => ("image/gif", Kind::Picture),
        Some("webp") => ("image/webp", Kind::Picture),
        Some("md" | "txt" | "log" | "json" | "csv" | "toml" | "yaml" | "yml") => {
            (TEXT, Kind::Preview)
        }
        _ => ("application/octet-stream", Kind::Download),
    }
}
