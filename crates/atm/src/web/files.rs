//! Message-named files have their own sandbox, including when opened as top-level documents.

use super::{document, http_header, Daemon, Fault, Reply};
use crate::chat::markdown;
use atm_core::{address::Address, message::Message};
use atm_protocol::{HistoryFileLine, HistoryFileParams};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::json;
use std::{
    io::{Read, Seek, Write},
    path::{Component, Path},
    time::Duration,
};
use tiny_http::{Header, Request, Response, StatusCode};

const HTML: &str = "text/html; charset=utf-8";
const CSP: &str =
    "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; frame-ancestors 'self'";
const WAIT: Duration = Duration::from_secs(3);
const TEXT: &str = "text/plain; charset=utf-8";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Form {
    Raw,
    Document,
}

pub(super) fn route(path: &str) -> Option<(&str, Form)> {
    if let Some(id) = path.strip_prefix("/api/files/") {
        Some((id, Form::Raw))
    } else {
        path.strip_prefix("/api/docs/")
            .map(|id| (id, Form::Document))
    }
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
    form: Form,
    paired: impl FnOnce() -> bool,
) -> Result<Reply, Fault> {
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
    let (mime, kind) = media(&name);
    if form == Form::Document && kind != Kind::Document {
        return Err(Fault(
            415,
            "only Markdown files can be rendered as documents".into(),
        ));
    }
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
    if form == Form::Document {
        // A device revoked during staging should not cause a full copy and render.
        if !paired() {
            return Err(Fault(401, "device not paired".into()));
        }
        let mut source = Vec::new();
        file.read_to_end(&mut source).map_err(disk)?;
        let html = document::html(&String::from_utf8_lossy(&source));
        let response = headers(HTML)?.into_iter().fold(
            Response::from_data(html.into_bytes()).with_chunked_threshold(usize::MAX),
            Response::with_header,
        );
        return Ok(Reply::Body(response));
    }
    let mut headers = headers(mime)?;
    if kind == Kind::Download {
        let mut disposition = "attachment; filename*=UTF-8''".to_owned();
        for byte in name.bytes() {
            use std::fmt::Write as _;
            write!(disposition, "%{byte:02X}").map_err(|_| Fault::internal())?;
        }
        headers.push(http_header("Content-Disposition", &disposition)?);
    }
    Ok(Reply::File(
        Response::new(StatusCode(200), headers, file, Some(length), None)
            .with_chunked_threshold(usize::MAX),
    ))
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
    Document,
    Preview,
    Picture,
    Download,
}

fn media(name: &str) -> (&'static str, Kind) {
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    match ext.as_deref() {
        Some("html" | "htm") => (HTML, Kind::Preview),
        Some("md" | "markdown") => (TEXT, Kind::Document),
        Some("png") => ("image/png", Kind::Picture),
        Some("jpg" | "jpeg") => ("image/jpeg", Kind::Picture),
        Some("gif") => ("image/gif", Kind::Picture),
        Some("webp") => ("image/webp", Kind::Picture),
        Some("txt" | "log" | "json" | "csv" | "toml" | "yaml" | "yml") => (TEXT, Kind::Preview),
        _ => ("application/octet-stream", Kind::Download),
    }
}

#[derive(serde::Serialize)]
pub(super) struct Reference<'a> {
    path: &'a str,
    name: &'a str,
    kind: Kind,
}

fn reference(line: &str) -> Option<Reference<'_>> {
    let path = line.strip_prefix("[file] ")?;
    let parsed = Path::new(path);
    let name = parsed.file_name()?.to_str()?;
    if !(parsed.is_absolute() || path.starts_with("~/"))
        || path.ends_with('/')
        || path.ends_with("/.")
        || parsed.components().any(|part| part == Component::ParentDir)
    {
        return None;
    }
    Some(Reference {
        path,
        name,
        kind: media(name).1,
    })
}

pub(super) fn message_body(message: &Message) -> (String, Vec<Reference<'_>>) {
    if !matches!(message.from, Address::Agent(_)) {
        return (markdown::html(&message.body), Vec::new());
    }
    let mut refs = Vec::new();
    let lines = message.body.split_inclusive('\n').map(|raw| {
        // Match the daemon's exact lines, before Markdown strips formatting or whitespace.
        if let Some(file) = raw.lines().next().and_then(reference) {
            refs.push(file);
            None
        } else {
            Some(raw)
        }
    });
    (markdown::html_with_file_marks(lines), refs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_lines_from_agents_make_file_buttons() {
        let body = "Ordinary [file] /demo/inline.txt\n [file] /demo/indented.txt\n[file] ~user/not-absolute\n[file] /demo/../parent.txt\n[file] /demo/dir/\n[file] /demo/dir/.\n> [file] /demo/quoted.txt\n\0\n```\nstill code\r\n[file] /demo/<file>\"&.HtM\r\nmore code\n```\n[file] /demo/chart.GIF\n[file] ~/report.md";
        let mut message: Message = serde_json::from_value(json!({
            "id":"m1", "from":"writer", "to":"@reader", "body":body, "at":1,
            "blocker":false, "notice":false,
        }))
        .unwrap();
        let (html, files) = message_body(&message);
        assert_eq!(
            serde_json::to_value(files).unwrap(),
            json!([
                {"path":"/demo/<file>\"&.HtM", "name":"<file>\"&.HtM", "kind":"preview"},
                {"path":"/demo/chart.GIF", "name":"chart.GIF", "kind":"picture"},
                {"path":"~/report.md", "name":"report.md", "kind":"document"},
            ])
        );
        assert_eq!(html.matches("data-file-number=").count(), 3);
        assert!(!html.contains("<file>"));
        assert!(html.contains("<pre><code>more code</code></pre>"));
        for rejected in [
            "inline.txt",
            "indented.txt",
            "~user/not-absolute",
            "../parent.txt",
            "dir/",
            "dir/.",
            "quoted.txt",
        ] {
            assert!(html.contains(rejected), "{rejected} in {html}");
        }
        for sender in ["@writer", "writer@south"] {
            message.from = serde_json::from_value(json!(sender)).unwrap();
            let (html, files) = message_body(&message);
            assert!(files.is_empty());
            assert!(!html.contains("data-file-number="));
            assert!(html.contains("[file] /demo/chart.GIF"));
        }
    }

    #[test]
    fn files_and_formulas_in_one_message_keep_their_places() {
        let message: Message = serde_json::from_value(json!({
            "id":"m1", "from":"writer", "to":"@reader", "at":1,
            "blocker":false, "notice":false,
            "body":"Inline $x^2$ beside [file] /demo/just-text.txt\n[file] /demo/$name$.txt\n$$\ny^2\n$$\n[file] /demo/report.html",
        })).unwrap();
        let (html, refs) = message_body(&message);
        assert_eq!(refs.len(), 2);
        let (inline, rest) = html.split_once("data-file-number=\"0\"").unwrap();
        let (display, _) = rest.split_once("data-file-number=\"1\"").unwrap();
        assert!(
            inline.contains(r#"<span class="math">$x^2$</span> beside [file] /demo/just-text.txt"#)
        );
        assert!(display.contains("<div class=\"math display\">$$\ny^2\n$$</div>"));
        assert!(
            !html.contains("$name$"),
            "a file name is not formula markup"
        );

        // A display delimiter can't swallow a separately declared file line.
        let mut message = message;
        message.body = "$$\nx\n[file] /demo/boundary.txt\n$$".into();
        let (html, refs) = message_body(&message);
        assert_eq!(refs.len(), 1);
        assert!(html.contains("data-file-number=\"0\""));
    }
}
