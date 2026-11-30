//! Verified with curl 8.23.0 against loopback HTTPS: `--resolve` pins IPv4 and
//! bracketed IPv6 and `%{remote_ip}` reports the connected peer. Redirects
//! are not followed and `--max-filesize` caps even an unknown-length body.
//! Closing the output pipe at the head/body cutoff is not an immediate abort:
//! a site that stalls after its head can hold one of the two fetch slots until
//! curl's 8 s deadline. A killed child has no write-out; never trust a head
//! without a matching peer report. Do not use verbose/trace as peer evidence.
//! `--include` buffered a held PDF's headers until timeout even with
//! `--no-buffer`; `--dump-header` flushes promptly to a separate pipe, keeping
//! headers (including trailers) out of both the HTML and the peer report.

use std::{
    future::Future,
    io,
    net::IpAddr,
    os::fd::{AsRawFd, OwnedFd},
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};

use axum::http::{header, HeaderName};
use tokio::{
    io::{
        self as aio, AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt,
        BufReader,
    },
    process::{Child, ChildStdout, Command},
    sync::oneshot,
    time::{sleep, sleep_until, timeout, timeout_at, Instant},
};
use tokio_util::sync::CancellationToken;

use super::{
    guard::{self, Url},
    page::{self, Media, Page},
    MAX_BODY,
};

const HOP: Duration = Duration::from_secs(8);
const TOTAL: Duration = Duration::from_secs(10);
const REAP_GRACE: Duration = Duration::from_secs(2);
const MAX_HEADERS: usize = 16 * 1024;

struct Reply {
    peer: IpAddr,
    body: Body,
}

enum Body {
    Html(Vec<u8>, Media),
    Redirect(String),
}

/// The caller supplies the resolver and transfers its slot permit. Each real child
/// keeps shared ownership until confirmed reaped, even if the caller stops waiting.
pub(crate) async fn get<R>(
    input: &str,
    own_host: &str,
    resolve: impl FnMut(String) -> R,
    stop: &CancellationToken,
    slot: impl Send + Sync + 'static,
) -> Option<Page>
where
    R: Future<Output = Option<Vec<IpAddr>>>,
{
    let slot = Arc::new(slot);
    fetch_with(
        input,
        own_host,
        resolve,
        |url, pin, deadline| {
            let slot = slot.clone();
            let stop = stop.clone();
            async move {
                let (mut child, headers) = spawn(curl(url.host(), pin)).ok()?;
                let (answer, read) = oneshot::channel();
                tokio::spawn(async move {
                    let expire = async {
                        tokio::select! {
                            () = sleep_until(deadline) => (),
                            () = stop.cancelled() => (),
                        }
                    };
                    transfer(&mut child, headers, &url, expire, slot, answer).await;
                });
                read.await.ok().flatten()
            }
        },
        stop,
    )
    .await
}

async fn fetch_with<R, G>(
    input: &str,
    own_host: &str,
    mut resolve: impl FnMut(String) -> R,
    mut get: impl FnMut(Url, IpAddr, Instant) -> G,
    stop: &CancellationToken,
) -> Option<Page>
where
    R: Future<Output = Option<Vec<IpAddr>>>,
    G: Future<Output = Option<Reply>>,
{
    let end = Instant::now() + TOTAL;
    let own_host = guard::own_host(own_host)?;
    let mut url = Url::parse(input, &own_host)?;
    let mut redirects = 0;
    loop {
        let now = Instant::now();
        if now >= end || stop.is_cancelled() {
            return None;
        }
        let deadline = end.min(now + HOP);
        let host = url.host().to_owned();
        let addresses = tokio::select! {
            biased;
            () = stop.cancelled() => return None,
            found = timeout_at(deadline, resolve(host.clone())) => found.ok()??,
        };
        let pin = guard::pin(&addresses)?;
        if Instant::now() >= deadline || stop.is_cancelled() {
            return None;
        }
        // The GET owns its deadline so it can reap its child before returning.
        let reply = get(url, pin, deadline).await?;
        if reply.peer != pin || Instant::now() >= deadline || stop.is_cancelled() {
            return None;
        }
        match reply.body {
            Body::Html(bytes, media) => return page::scan(&bytes, &host, media),
            Body::Redirect(location) => {
                url = guard::redirect(&location, &own_host, redirects)?;
                redirects += 1;
            }
        }
    }
}

fn resolve_arg(host: &str, port: u16, pin: IpAddr) -> String {
    match pin {
        IpAddr::V4(ip) => format!("{host}:{port}:{ip}"),
        IpAddr::V6(ip) => format!("{host}:{port}:[{ip}]"),
    }
}

fn curl(host: &str, pin: IpAddr) -> Command {
    let mut cmd = Command::new("curl");
    cmd.env_clear().args([
        "--disable",
        "--globoff",
        "--noproxy",
        "*",
        "--proto",
        "=https",
        "--http1.1",
        "--silent",
        "--no-buffer",
        "--connect-timeout",
        "4",
        "--max-time",
        "8",
        "--max-redirs",
        "0",
        "--request",
        "GET",
        "--user-agent",
        "atm-link-preview/1",
        "--header",
        "Accept: text/html",
        "--write-out",
        "%{stderr}%{remote_ip}\n",
        "--resolve",
        &resolve_arg(host, 443, pin),
        "--max-filesize",
        &MAX_BODY.to_string(),
        "--config",
        "-",
    ]);
    cmd
}

fn spawn(mut cmd: Command) -> io::Result<(Child, ChildStdout)> {
    let (read, write) = io::pipe()?;
    let read = ChildStdout::from_std(OwnedFd::from(read).into())?;
    cmd.arg("--dump-header")
        .arg(format!("/proc/self/fd/{}", write.as_raw_fd()));
    // SAFETY: the closure owns the pipe descriptor; in the child it only calls
    // async-signal-safe fcntl and reads errno on failure, without touching the parent.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(write.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    Ok((child, read))
}

async fn transfer(
    child: &mut Child,
    header_pipe: ChildStdout,
    url: &Url,
    expire: impl Future<Output = ()>,
    slot: impl Send,
    answer: oneshot::Sender<Option<Reply>>,
) {
    let exchange = async {
        // Keep the path/query off argv as well as out of logs. Url validates config quoting.
        let config = format!("url = \"{}\"\n", url.as_str());
        child
            .stdin
            .take()?
            .write_all(config.as_bytes())
            .await
            .ok()?;
        let mut header_pipe = BufReader::new(header_pipe.take(MAX_HEADERS as u64 + 1));
        let (head, seen) = read_head(&mut header_pipe).await?;
        let stdout = child.stdout.take()?;
        let read = async move {
            match head {
                Head::Html(media) => read_body(stdout, media).await,
                Head::Redirect(location) => {
                    drop(stdout);
                    Ok((Body::Redirect(location), true))
                }
                Head::Interim => Err(io::ErrorKind::InvalidData.into()),
            }
        };
        let trailers = async {
            // Drain separately so trailers cannot become body text or block curl's exit.
            let trailers = aio::copy(&mut header_pipe, &mut aio::sink()).await?;
            if seen as u64 + trailers > MAX_HEADERS as u64 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        };
        let ((body, cutoff), ()) = tokio::try_join!(read, trailers).ok()?;
        let mut report = String::new();
        child
            .stderr
            .take()?
            .take(64)
            .read_to_string(&mut report)
            .await
            .ok()?;
        let status = child.wait().await.ok()?;
        // Expected early exits: broken output pipe or curl's own byte cap.
        if !(status.success() || cutoff && matches!(status.code(), Some(23 | 63))) {
            return None;
        }
        let peer = report.strip_suffix('\n')?.parse().ok()?;
        Some(Reply { peer, body })
    };
    let reply = tokio::select! {
        biased;
        () = expire => None,
        result = exchange => result,
    };
    if child.id().is_some() {
        let _ = child.start_kill();
    }
    answer_after_exit(
        reply,
        |reply| {
            let _ = answer.send(reply);
        },
        slot,
        wait_for_exit(child),
    )
    .await;
}

pub(super) trait Wait: Send {
    fn wait(&mut self) -> impl Future<Output = io::Result<ExitStatus>> + Send;
}

impl Wait for Child {
    fn wait(&mut self) -> impl Future<Output = io::Result<ExitStatus>> + Send {
        Child::wait(self)
    }
}

pub(super) async fn wait_for_exit(child: &mut impl Wait) {
    // An OS error other than ECHILD is not a receipt. Back off rather than
    // admitting a replacement child or spinning on a persistent error.
    while let Err(error) = child.wait().await {
        if error.raw_os_error() == Some(libc::ECHILD) {
            break;
        }
        sleep(REAP_GRACE).await;
    }
}

pub(super) async fn answer_after_exit<T>(
    reply: Option<T>,
    answer: impl FnOnce(Option<T>),
    slot: impl Send,
    wait: impl Future<Output = ()>,
) {
    tokio::pin!(wait);
    if timeout(REAP_GRACE, &mut wait).await.is_ok() {
        drop(slot);
        answer(reply);
    } else {
        answer(None);
        wait.await;
        drop(slot);
    }
}

enum Head {
    Interim,
    Html(Media),
    Redirect(String),
}

fn headers(block: &[u8]) -> Option<Head> {
    let mut lines = std::str::from_utf8(block.strip_suffix(b"\r\n\r\n")?)
        .ok()?
        .split("\r\n");
    let status = lines.next()?;
    let status = status
        .strip_prefix("HTTP/1.1 ")
        .or_else(|| status.strip_prefix("HTTP/1.0 "))?;
    let (code, reason) = status.split_at_checked(3)?;
    if !code.bytes().all(|b| b.is_ascii_digit()) || !(reason.is_empty() || reason.starts_with(' '))
    {
        return None;
    }
    let code = code.parse::<u16>().ok()?;
    let (mut media, mut encoding, mut location) = (None, None, None);
    for line in lines {
        let (name, value) = line.split_once(':')?;
        let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
        if value.bytes().any(|b| b != b'\t' && b.is_ascii_control()) {
            return None;
        }
        let slot = if name == header::CONTENT_TYPE {
            &mut media
        } else if name == header::CONTENT_ENCODING {
            &mut encoding
        } else if name == header::LOCATION {
            &mut location
        } else {
            continue;
        };
        if slot.replace(value.trim_ascii()).is_some() {
            return None;
        }
    }
    let media = media.and_then(|m| m.split(';').next()).map(str::trim_ascii);
    match code {
        100..=199 if code != 101 => Some(Head::Interim),
        200..=299 if encoding.is_none_or(|v| v.eq_ignore_ascii_case("identity")) => match media? {
            m if m.eq_ignore_ascii_case("text/html") => Some(Head::Html(Media::Html)),
            m if m.eq_ignore_ascii_case("application/xhtml+xml") => Some(Head::Html(Media::Xhtml)),
            _ => None,
        },
        301 | 302 | 303 | 307 | 308 => Some(Head::Redirect(location?.into())),
        _ => None,
    }
}

// The pipe is capped before buffering; each iteration retains at most that bound.
async fn read_head(mut pipe: impl AsyncBufRead + Unpin) -> Option<(Head, usize)> {
    let mut seen = 0;
    loop {
        let mut block = Vec::new();
        while !block.ends_with(b"\r\n\r\n") {
            let n = pipe.read_until(b'\n', &mut block).await.ok()?;
            seen += n;
            if n == 0 || seen > MAX_HEADERS {
                return None;
            }
        }
        match headers(&block)? {
            Head::Interim => continue,
            head => return Some((head, seen)),
        }
    }
}

// Own the read end: returning at either cutoff closes the body pipe.
async fn read_body(stdout: impl AsyncRead + Unpin, media: Media) -> io::Result<(Body, bool)> {
    let mut stdout = stdout.take(MAX_BODY as u64);
    let mut body = Vec::new();
    let mut chunk = [0; 8192];
    let mut tags = page::Tags::new(media);
    while body.len() < MAX_BODY {
        let n = stdout.read(&mut chunk).await?;
        if n == 0 {
            return Ok((Body::Html(body, media), false));
        }
        body.extend_from_slice(chunk.get(..n).ok_or(io::ErrorKind::InvalidData)?);
        if let Some(end) = tags.end(&body) {
            body.truncate(end);
            break;
        }
    }
    Ok((Body::Html(body, media), true))
}

#[cfg(test)]
#[path = "fetch_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "fetch_tls_tests.rs"]
mod tls_tests;
