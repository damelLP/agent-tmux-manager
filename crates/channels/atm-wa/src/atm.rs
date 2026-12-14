use std::{
    borrow::Cow,
    fmt, fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    process::{ExitStatus, Output},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
    time::{Instant, sleep, timeout},
};

mod command;

use command::Call;

const ATTACHMENT_SEND_TIMEOUT: Duration = Duration::from_secs(10 * 60);

pub async fn add_person(atm: &Path, name: &str, agent: &str) -> Result<()> {
    person_command(atm, "add", Call::PersonAdd { name, agent }).await
}

pub async fn remove_person(atm: &Path, name: &str) -> Result<()> {
    person_command(atm, "remove", Call::PersonRemove(name)).await
}

async fn person_command(atm: &Path, action: &str, call: Call<'_>) -> Result<()> {
    let output = timeout(Duration::from_secs(8), call.output(atm))
        .await
        .context("atm person command timed out")?
        .context("run atm person command")?;
    ensure!(
        output.status.success(),
        "atm person {action} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Read only the voice from the seat view; never print its contents or stderr.
pub async fn seat_voice(atm: &Path, agent: &str) -> Result<Option<String>> {
    const MAX_VIEW_BYTES: usize = 1024 * 1024;
    timeout(Duration::from_secs(3), async {
        let mut child = Call::SeatShow(agent)
            .spawn(atm)
            .context("start atm seat show")?;
        let mut output = Vec::new();
        child
            .stdout
            .take()
            .context("missing atm seat show output pipe")?
            .take(MAX_VIEW_BYTES as u64 + 1)
            .read_to_end(&mut output)
            .await
            .context("read atm seat show output")?;
        ensure!(
            output.len() <= MAX_VIEW_BYTES,
            "atm seat show output too large"
        );
        let status = child.wait().await.context("wait for atm seat show")?;
        ensure!(status.success(), "atm seat show failed ({status})");
        let mut view: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&output)
            .map_err(|_| anyhow::anyhow!("invalid atm seat show JSON"))?;
        match view.remove("voice") {
            None => Ok(None),
            Some(serde_json::Value::String(voice)) if valid_seat_voice(&voice) => Ok(Some(voice)),
            _ => bail!("invalid voice in atm seat show JSON"),
        }
    })
    .await
    .context("atm seat show timed out")?
}

fn valid_seat_voice(voice: &str) -> bool {
    voice.len() <= 64
        && voice.as_bytes().split_first().is_some_and(|(first, rest)| {
            (first.is_ascii_lowercase() || first.is_ascii_digit())
                && rest
                    .iter()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        })
}

pub async fn send<'a>(
    atm: &Path,
    agent: &str,
    person: Option<&str>,
    text: &'a str,
    sent_at: Option<u64>,
    legacy_text: impl Fn() -> Cow<'a, str>,
) -> Result<MessageId> {
    let body = if sent_at.is_some() {
        Cow::Borrowed(text)
    } else {
        legacy_text()
    };
    let attempt = || send_once(atm, agent, person, sent_at, &body);
    let output = if person.is_some() {
        // A guest refusal is not retried: a removed person must not reach the agent.
        timeout(Duration::from_secs(8), attempt())
            .await
            .context("atm send --as timed out")??
    } else {
        retry_send(attempt).await?
    };
    let output = match output {
        Some(output) => output,
        None => {
            // The old CLI rejected the argument before posting. Try without it
            // exactly once, outside the owner's ordinary retry loop.
            eprintln!("atm-wa: atm does not support --sent-at; retrying without it");
            let legacy = legacy_text();
            timeout(
                Duration::from_secs(8),
                send_once(atm, agent, person, None, &legacy),
            )
            .await
            .context("atm send without --sent-at timed out")??
            .context("unexpected rejection of an untimestamped atm send")?
        }
    };
    sent_id(&output.stdout).context("expected a leading message id in successful ATM send output")
}

#[derive(Clone, Copy)]
pub enum SendAttachment<'a> {
    File(&'a Path),
    Picture(&'a Path),
}

pub async fn send_attachment(
    atm: &Path,
    agent: &str,
    person: Option<&str>,
    caption: &str,
    sent_at: Option<u64>,
    attachment: SendAttachment<'_>,
) -> Result<MessageId> {
    let file = match attachment {
        SendAttachment::File(path) | SendAttachment::Picture(path) => path,
    };
    let call = Call::Send {
        agent,
        person,
        sent_at,
        attach: Some(attachment),
    };
    attachment_reply(file, run_send(atm, call, caption)).await
}

async fn attachment_reply(
    file: &Path,
    attempt: impl Future<Output = Result<(Output, io::Result<()>)>>,
) -> Result<MessageId> {
    // ATM answers after copying the file. Allow large copies, but don't
    // stall the incoming queue forever or retry a potentially committed send.
    let (output, write) = timeout(ATTACHMENT_SEND_TIMEOUT, attempt)
        .await
        .context("ATM attachment send timed out")?
        .context("ATM attachment send failed")?;
    if !output.status.success() {
        if let Some(reason) = attachment_refusal(&output.stderr, file) {
            bail!("ATM attachment send failed: {reason}");
        }
        bail!("ATM attachment send failed ({})", output.status);
    }
    write.context("write attachment caption to ATM")?;
    sent_id(&output.stdout).context("expected a leading message id in successful ATM send output")
}

fn attachment_refusal(stderr: &[u8], file: &Path) -> Option<String> {
    let line = String::from_utf8_lossy(stderr.split(|byte| *byte == b'\n').next()?);
    let line = line.trim();
    let line = line.strip_prefix("atm: ").unwrap_or(line);
    let line = match file
        .parent()
        .and_then(Path::to_str)
        .filter(|p| !p.is_empty())
    {
        Some(stage) => Cow::Owned(line.replace(stage, "<staging>")),
        None => Cow::Borrowed(line),
    };
    let reason: String = line
        .chars()
        .take(300)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    (!reason.trim().is_empty()).then_some(reason)
}

pub async fn history_file(atm: &Path, id: MessageId, path: &str, out: &Path) -> Result<()> {
    // Do not expand, canonicalize or open the requested path here. Only block
    // option-shaped strings, which cannot be absolute or home-relative paths.
    ensure!(
        !path.starts_with('-'),
        "expected an absolute path or ~/path"
    );
    let status = Call::HistoryFile { id, path, out }
        .status(atm)
        .await
        .context("run atm history file")?;
    match status.code() {
        Some(0) => Ok(()),
        Some(3) => bail!("not on that message's [file] line"),
        Some(4) => bail!("outside the sender's folders"),
        _ => bail!("atm history file failed ({status})"),
    }
}

fn sent_id(stdout: &[u8]) -> Result<MessageId> {
    // ATM prints `mNNN sent to NAME`; only the leading id is meaningful here.
    let token = std::str::from_utf8(stdout)?
        .split_ascii_whitespace()
        .next()
        .context("empty ATM send output")?;
    MessageId::parse(token)
}

async fn retry_send<T, F: Future<Output = Result<T>>>(mut send: impl FnMut() -> F) -> Result<T> {
    timeout(Duration::from_secs(30), async {
        let mut delays = [2, 4, 8, 12].into_iter();
        loop {
            let error = match timeout(Duration::from_secs(8), send()).await {
                Ok(Ok(result)) => return Ok(result),
                Ok(Err(error)) => error,
                Err(_) => anyhow::anyhow!("atm send attempt timed out"),
            };
            let Some(delay) = delays.next() else {
                return Err(error);
            };
            sleep(Duration::from_secs(delay)).await;
        }
    })
    .await
    .context("atm send retry window expired (30s)")?
}

/// `None` means an older CLI rejected `--sent-at` before it could post.
async fn send_once(
    atm: &Path,
    agent: &str,
    person: Option<&str>,
    sent_at: Option<u64>,
    text: &str,
) -> Result<Option<Output>> {
    let call = Call::Send {
        agent,
        person,
        sent_at,
        attach: None,
    };
    let (output, write) = run_send(atm, call, text).await?;
    if sent_at.is_some()
        && output.status.code() == Some(2)
        && output.stderr.split(|byte| *byte == b'\n').next()
            == Some(b"error: unexpected argument '--sent-at' found")
    {
        return Ok(None);
    }
    ensure!(
        output.status.success(),
        "atm send failed ({})",
        output.status
    );
    write.context("write text to atm send")?;
    Ok(Some(output))
}

async fn run_send(atm: &Path, call: Call<'_>, text: &str) -> Result<(Output, io::Result<()>)> {
    let mut child = call.spawn(atm).context("start atm send")?;
    let write = child
        .stdin
        .take()
        .context("missing atm send stdin pipe")?
        .write_all(text.as_bytes())
        .await;
    let output = child
        .wait_with_output()
        .await
        .context("wait for atm send")?;
    // When ATM refuses before reading stdin, prefer its refusal to a broken pipe.
    Ok((output, write))
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct MessageId(u64);

impl fmt::Display for MessageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "m{}", self.0)
    }
}

impl MessageId {
    pub fn parse(id: &str) -> Result<Self> {
        let digits = id.strip_prefix('m').context("expected an ATM message id")?;
        ensure!(
            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()),
            "expected digits after m in ATM message id"
        );
        Ok(Self(digits.parse().context("ATM message id out of range")?))
    }
}

#[derive(Debug, PartialEq)]
pub struct Reply {
    pub id: MessageId,
    pub reply_to: Option<MessageId>,
    pub also_answers: Vec<MessageId>,
    pub text: String,
}

#[cfg(test)]
impl Reply {
    pub fn new(id: MessageId, reply_to: Option<MessageId>, text: impl Into<String>) -> Self {
        Self {
            id,
            reply_to,
            also_answers: Vec::new(),
            text: text.into(),
        }
    }
}

pub fn seed_cursor(path: &Path, baseline: MessageId) -> Result<()> {
    if !path
        .try_exists()
        .context("check for person history cursor")?
    {
        save_cursor(path, baseline).context("save initial ATM history cursor")?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub struct Conversation<'a> {
    pub agent: &'a str,
    pub recipient: &'a str,
    pub guest: bool,
}

pub struct ReplyCursor {
    path: PathBuf,
    last: MessageId,
}

impl ReplyCursor {
    pub fn open(path: PathBuf) -> Result<Self> {
        let value = fs::read_to_string(&path).context("read history cursor")?;
        let last = MessageId::parse(value.trim()).context("read history cursor")?;
        Ok(Self { path, last })
    }

    pub fn last(&self) -> MessageId {
        self.last
    }

    pub fn is_current(&self) -> Result<bool> {
        match fs::read_to_string(&self.path) {
            Ok(value) => {
                Ok(MessageId::parse(value.trim()).context("read history cursor")? == self.last)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).context("read history cursor"),
        }
    }

    pub async fn deliver<G>(
        &mut self,
        reply: Reply,
        send: impl AsyncFnOnce(Reply) -> Result<()>,
        lock_checkpoint: impl FnOnce() -> Result<G>,
    ) -> Result<bool> {
        let id = reply.id;
        send(reply).await?;
        // An administrator can invalidate this cursor while the send is in flight.
        let _guard = lock_checkpoint()?;
        if !self.is_current()? {
            return Ok(false);
        }
        save_cursor(&self.path, id).context("save delivered ATM reply id")?;
        self.last = id;
        Ok(true)
    }
}

fn save_cursor(path: &Path, id: MessageId) -> Result<()> {
    crate::state::write_atomic(path, format!("m{}\n", id.0).as_bytes())
}

pub async fn history_tip(atm: &Path, thread: Conversation<'_>) -> Result<MessageId> {
    let output = timeout(
        Duration::from_secs(8),
        Call::History {
            thread,
            follow: false,
        }
        .output(atm),
    )
    .await
    .context("initial atm history snapshot timed out")?
    .context("run initial atm history snapshot")?;
    ensure!(
        output.status.success(),
        "initial atm history snapshot failed ({})",
        output.status
    );
    let line = std::str::from_utf8(&output.stdout)
        .context("initial ATM history is not UTF-8")?
        .trim();
    if line.is_empty() {
        return Ok(MessageId(0));
    }
    let line: HistoryLine = serde_json::from_str(line)
        .map_err(|_| anyhow::anyhow!("invalid initial ATM history JSON"))?;
    MessageId::parse(&line.id).context("invalid initial ATM history id")
}

pub async fn follow_thread(
    atm: &Path,
    thread: Conversation<'_>,
    mut after: MessageId,
    replies: mpsc::UnboundedSender<Reply>,
) {
    let mut backoff = HistoryBackoff(1);
    loop {
        let started = Instant::now();
        let reason = match follow_once(atm, thread, &mut after, &replies).await {
            Ok(Some(status)) => format!("atm history exited ({status})"),
            Ok(None) => "atm history closed stdout".to_owned(),
            Err(error) => format!("{error:#}"),
        };
        let delay = backoff.next(started.elapsed());
        eprintln!(
            "atm-wa: {reason}; restarting atm history for {} in {}s",
            thread.recipient,
            delay.as_secs()
        );
        sleep(delay).await;
    }
}

struct HistoryBackoff(u64);

impl HistoryBackoff {
    fn next(&mut self, uptime: Duration) -> Duration {
        if uptime >= Duration::from_secs(60) {
            self.0 = 1;
        }
        let delay = self.0;
        self.0 = (self.0 * 2).min(30);
        Duration::from_secs(delay)
    }
}

async fn follow_once(
    atm: &Path,
    thread: Conversation<'_>,
    after: &mut MessageId,
    replies: &mpsc::UnboundedSender<Reply>,
) -> Result<Option<ExitStatus>> {
    let mut child = Call::History {
        thread,
        follow: true,
    }
    .spawn(atm)
    .context("start atm history")?;
    let stdout = child
        .stdout
        .take()
        .context("missing atm history stdout pipe")?;
    let mut lines = BufReader::new(stdout).lines();
    while let Some(line) = lines.next_line().await.context("read atm history")? {
        // A follower restart can replay replies already queued.
        if let Some(reply) = thread_reply(&line, thread.agent, thread.recipient)
            .context("invalid atm history line")?
            .filter(|reply| reply.id > *after)
        {
            let id = reply.id;
            replies
                .send(reply)
                .map_err(|_| anyhow::anyhow!("history queue closed"))?;
            *after = id;
        }
    }
    // Drain buffered replies before handling exit. If stdout closed without
    // the process exiting, drop (kill) it rather than blocking supervision.
    child.try_wait().context("check atm history exit status")
}

#[derive(Deserialize)]
struct HistoryLine {
    id: String,
    from: String,
    to: String,
    body: String,
    reply_to: Option<String>,
    #[serde(default)]
    also_answers: Vec<String>,
}

fn thread_reply(line: &str, agent: &str, recipient: &str) -> Result<Option<Reply>> {
    let HistoryLine {
        id,
        from,
        to,
        body,
        reply_to,
        also_answers,
    } = serde_json::from_str(line).map_err(|_| anyhow::anyhow!("invalid JSON record"))?;
    let id = MessageId::parse(&id)?;
    if from == agent && to == recipient {
        let reply_to = reply_to
            .as_deref()
            .map(MessageId::parse)
            .transpose()
            .context("invalid ATM reply target")?;
        let also_answers = also_answers
            .iter()
            .map(|id| MessageId::parse(id))
            .collect::<Result<Vec<_>>>()
            .context("invalid ATM additional answer target")?;
        Ok(Some(Reply {
            id,
            reply_to,
            also_answers,
            text: body,
        }))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    use crate::PROCESS_TEST_LOCK;

    const OWNER_THREAD: Conversation<'static> = Conversation {
        agent: "helper",
        recipient: "@owner",
        guest: false,
    };

    #[test]
    fn history_keeps_only_agent_to_person_messages_and_retains_reply_to() {
        let reply = Reply::new(MessageId(2), Some(MessageId(1)), "line one\nline two");
        for (from, to, expected) in [
            ("helper", "@owner", Some(reply)),
            ("@owner", "helper", None),
            ("helper", "@elsewhere", None),
            ("helper", "other-agent", None),
            ("other-agent", "@owner", None),
        ] {
            let line = serde_json::json!({"id": "m2", "from": from, "to": to, "body": "line one\nline two", "reply_to": "m1"}).to_string();
            assert_eq!(thread_reply(&line, "helper", "@owner").unwrap(), expected);
        }
        let standalone =
            r#"{"id":"m2","from":"helper","to":"@owner","body":"a reminder","reply_to":null}"#;
        assert_eq!(
            thread_reply(standalone, "helper", "@owner").unwrap(),
            Some(Reply::new(MessageId(2), None, "a reminder"))
        );
        assert!(thread_reply("not JSON", "helper", "@owner").is_err());
    }

    #[test]
    fn validates_and_orders_message_ids_numerically() {
        assert!(MessageId::parse("m10").unwrap() > MessageId::parse("m9").unwrap());
        for invalid in ["9", "m", "m+9", "m-9", "m18446744073709551616"] {
            assert!(MessageId::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[tokio::test]
    async fn seat_show_validates_the_voice_field_without_exposing_the_view() {
        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let atm = dir.path().join("test atm");
        let view = dir.path().join("seat-view");
        fs::write(
            &atm,
            r#"#!/bin/sh
set -eu
[ "$*" = 'seat show agent-2 --json' ]
exec /bin/cat "${0%/*}/seat-view"
"#,
        )
        .unwrap();
        fs::set_permissions(&atm, fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["voice-2".to_owned(), "9".repeat(64)] {
            fs::write(
                &view,
                serde_json::json!({"voice": name, "unrelated": 1}).to_string(),
            )
            .unwrap();
            assert_eq!(seat_voice(&atm, "agent-2").await.unwrap(), Some(name));
        }
        fs::write(&view, r#"{"unrelated":true}"#).unwrap();
        assert_eq!(seat_voice(&atm, "agent-2").await.unwrap(), None);
        for bad in [
            "",
            "-voice",
            "Uppercase",
            "voice_2",
            "voice.2",
            "voix-é",
            &"a".repeat(65),
        ] {
            fs::write(&view, serde_json::json!({"voice": bad}).to_string()).unwrap();
            assert_eq!(
                seat_voice(&atm, "agent-2").await.unwrap_err().to_string(),
                "invalid voice in atm seat show JSON"
            );
        }
        fs::write(&view, "[\"not-a-seat-object\"]").unwrap();
        assert_eq!(
            seat_voice(&atm, "agent-2").await.unwrap_err().to_string(),
            "invalid atm seat show JSON"
        );
        assert!(
            seat_voice(&atm, "other-agent")
                .await
                .unwrap_err()
                .to_string()
                .starts_with("atm seat show failed")
        );
    }

    #[test]
    fn send_result_requires_a_leading_message_id() {
        assert_eq!(sent_id(b"m42 sent to helper\n").unwrap(), MessageId(42));
        for changed in [
            b"".as_slice(),
            b"sent m42 to helper\n",
            b"m42: sent to helper\n",
        ] {
            assert!(
                sent_id(changed).is_err(),
                "accepted unexpected stdout: {changed:?}"
            );
        }
    }

    #[tokio::test]
    async fn retries_failed_child_then_passes_text_verbatim() {
        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let atm = dir.path().join("fake atm");
        fs::write(
            &atm,
            r#"#!/bin/sh
set -eu
[ "$*" = 'send --sent-at 123 -- helper' ]
marker="${0%/*}/first-send"
if [ ! -e "$marker" ]; then
    touch "$marker"
    exit 7
fi
cat > "${0%/*}/delivered"
printf '%s\n' 'm43 sent to helper'
"#,
        )
        .unwrap();
        fs::set_permissions(&atm, fs::Permissions::from_mode(0o700)).unwrap();
        let text = "--wait $(echo no shell); \"quotes\"\nline 2 🚲\n";
        let id = send(&atm, "helper", None, text, Some(123), || {
            panic!("legacy fallback")
        })
        .await
        .unwrap();
        assert_eq!(id, MessageId(43));
        assert_eq!(
            fs::read_to_string(dir.path().join("delivered")).unwrap(),
            text
        );
        assert!(
            send_once(&atm, "wrong-agent", None, Some(123), text)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn sends_as_person_and_does_not_retry_an_atm_refusal() {
        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let atm = dir.path().join("fake atm");
        fs::write(
            &atm,
            r#"#!/bin/sh
set -eu
printf '%s\n' called >> "${0%/*}/calls"
if [ "$3" = @removed ]; then
    printf '%s\n' 'error: invalid value for --sent-at' >&2
    exit 2
fi
[ "$*" = 'send --as @friend --sent-at 123 -- helper' ]
cat > "${0%/*}/text"
printf '%s\n' 'm42 sent to helper'
"#,
        )
        .unwrap();
        fs::set_permissions(&atm, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            send(
                &atm,
                "helper",
                Some("@removed"),
                "denied",
                Some(123),
                || panic!("legacy fallback")
            )
            .await
            .is_err()
        );
        let text = "--wait \"quoted\" $(not shell)\nsecond line";
        let id = send(&atm, "helper", Some("@friend"), text, Some(123), || {
            panic!("legacy fallback")
        })
        .await
        .unwrap();
        assert_eq!(id, MessageId(42));
        assert_eq!(fs::read_to_string(dir.path().join("text")).unwrap(), text);
        assert_eq!(
            fs::read_to_string(dir.path().join("calls")).unwrap(),
            "called\ncalled\n"
        );
    }

    #[tokio::test]
    async fn an_unsuccessful_legacy_fallback_does_not_enter_the_owner_retry_loop() {
        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let atm = dir.path().join("fake atm");
        fs::write(
            &atm,
            r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "${0%/*}/calls"
if [ "$2" = --sent-at ]; then
    printf '%s\n' "error: unexpected argument '--sent-at' found" >&2
    exit 2
fi
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&atm, fs::Permissions::from_mode(0o700)).unwrap();
        let result = timeout(
            Duration::from_secs(1),
            send(&atm, "helper", None, "body", Some(123), || {
                Cow::Borrowed("legacy")
            }),
        )
        .await
        .expect("the fallback should be attempted once");
        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(dir.path().join("calls")).unwrap(),
            "send --sent-at 123 -- helper\nsend -- helper\n"
        );
    }

    #[test]
    fn attachment_refusal_is_one_bounded_line_without_the_staging_path() {
        let file = Path::new("/state/transfer-abc/report.pdf");
        assert_eq!(
            attachment_refusal(
                b"atm: /state/transfer-abc/report.pdf\ttoo large\r\nadditional detail",
                file,
            )
            .as_deref(),
            Some("<staging>/report.pdf too large"),
        );
        assert_eq!(attachment_refusal(b"\nadditional detail", file), None);
        assert_eq!(attachment_refusal(&[b'x'; 500], file).unwrap().len(), 300);
    }

    #[tokio::test(start_paused = true)]
    async fn hung_attachment_send_times_out_without_a_retry() {
        let start = Instant::now();
        let error = attachment_reply(Path::new("report.pdf"), std::future::pending())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "ATM attachment send timed out");
        assert_eq!(start.elapsed(), Duration::from_secs(10 * 60));
    }

    #[tokio::test(start_paused = true)]
    async fn retries_failed_sends_until_success() {
        let start = Instant::now();
        let mut attempts = 0;
        retry_send(|| {
            attempts += 1;
            std::future::ready(if attempts == 3 {
                Ok(())
            } else {
                Err(anyhow::anyhow!("transient failure"))
            })
        })
        .await
        .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(start.elapsed(), Duration::from_secs(6));
    }

    #[tokio::test(start_paused = true)]
    async fn stops_retrying_and_reports_the_last_error() {
        let start = Instant::now();
        let mut attempts = 0;
        let error = retry_send(|| {
            attempts += 1;
            std::future::ready(Err::<(), _>(anyhow::anyhow!("failed attempt {attempts}")))
        })
        .await
        .unwrap_err();
        assert_eq!(attempts, 5);
        assert_eq!(start.elapsed(), Duration::from_secs(26));
        assert_eq!(error.to_string(), "failed attempt 5");
    }

    #[tokio::test(start_paused = true)]
    async fn bounds_total_retry_time_even_when_sends_hang() {
        let start = Instant::now();
        let mut attempts = 0;
        let error = retry_send(|| {
            attempts += 1;
            std::future::pending::<Result<()>>()
        })
        .await
        .unwrap_err();
        assert_eq!(attempts, 3);
        assert_eq!(start.elapsed(), Duration::from_secs(30));
        assert!(error.to_string().contains("retry window expired"));
    }

    #[test]
    fn history_backoff_caps_and_resets() {
        let mut backoff = HistoryBackoff(1);
        for delay in [1, 2, 4, 8, 16, 30, 30] {
            assert_eq!(backoff.next(Duration::from_secs(59)).as_secs(), delay);
        }
        assert_eq!(backoff.next(Duration::from_secs(60)).as_secs(), 1);
        assert_eq!(backoff.next(Duration::ZERO).as_secs(), 2);
    }

    #[tokio::test]
    async fn replays_only_new_replies_after_startup_and_restarts() {
        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let atm = dir.path().join("fake atm");
        fs::write(
            &atm,
            r#"#!/bin/sh
set -eu
if [ "$*" = 'history --json --last 1 -- helper' ]; then
    printf '%s\n' '{"id":"m9","from":"helper","to":"@owner","body":"snapshot tip"}'
    exit 0
fi
[ "$*" = 'history --follow --json --last 50 -- helper' ]
printf '%s\n' '{"id":"m8","from":"helper","to":"@owner","body":"old reply"}'
printf '%s\n' '{"id":"m9","from":"helper","to":"@owner","body":"snapshot tip"}'
printf '%s\n' '{"id":"m10","from":"helper","to":"@owner","body":"after snapshot"}'
marker="${0%/*}/first-attempt"
if [ ! -e "$marker" ]; then
    touch "$marker"
    exit 7
fi
printf '%s\n' '{"id":"m11","from":"@owner","to":"helper","body":"ignore"}'
printf '%s\n' '{"id":"m12","from":"helper","to":"@owner","body":"after restart"}'
"#,
        )
        .unwrap();
        fs::set_permissions(&atm, fs::Permissions::from_mode(0o700)).unwrap();
        let file = dir.path().join("history.cursor");
        seed_cursor(&file, history_tip(&atm, OWNER_THREAD).await.unwrap()).unwrap();
        let mut cursor = ReplyCursor::open(file.clone()).unwrap();
        assert_eq!(cursor.last(), MessageId(9));
        assert_eq!(fs::read_to_string(&cursor.path).unwrap(), "m9\n");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let first = tokio::select! {
            () = follow_thread(&atm, OWNER_THREAD, cursor.last(), tx) => panic!("follower unexpectedly returned"),
            result = timeout(Duration::from_secs(5), async {
                let first = rx.recv().await.unwrap();
                assert_eq!(first.text, "after snapshot");
                assert_eq!(rx.recv().await.unwrap().text, "after restart");
                first
            }) => result.unwrap(),
        };
        // Only the first reply was delivered before the whole bridge stopped.
        cursor
            .deliver(first, async |_| Ok(()), || Ok(()))
            .await
            .unwrap();
        drop(cursor);
        let mut after = ReplyCursor::open(file).unwrap().last();
        let (tx, mut rx) = mpsc::unbounded_channel();
        follow_once(&atm, OWNER_THREAD, &mut after, &tx)
            .await
            .unwrap();
        assert_eq!(rx.try_recv().unwrap().text, "after restart");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn named_threads_filter_other_recipients_and_keep_independent_cursors() {
        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let atm = dir.path().join("fake atm");
        fs::write(&atm, r#"#!/bin/sh
set -eu
case "$*" in
    'history --follow --json --last 50 -- @friend helper'|'history --follow --json --last 50 -- @other helper') ;;
    *) exit 7 ;;
esac
printf '%s\n' "$*" >> "${0%/*}/calls"
printf '%s\n' '{"id":"m40","from":"helper","to":"@friend","body":"before first text"}'
printf '%s\n' '{"id":"m41","from":"helper","to":"@owner","body":"from the owner thread"}'
printf '%s\n' '{"id":"m43","from":"helper","to":"@friend","body":"to friend only"}'
printf '%s\n' '{"id":"m43","from":"helper","to":"@friend","body":"duplicate"}'
printf '%s\n' '{"id":"m44","from":"helper","to":"@other","body":"to other only"}'
printf '%s\n' '{"id":"m45","from":"@friend","to":"helper","body":"do not echo"}'
printf '%s\n' '{"id":"m46","from":"outside","to":"@friend","body":"not from the configured agent"}'
"#).unwrap();
        fs::set_permissions(&atm, fs::Permissions::from_mode(0o700)).unwrap();
        let first_path = dir.path().join("history.friend.300.cursor");
        let second_path = dir.path().join("history.other.400.cursor");
        let first = Conversation {
            agent: "helper",
            recipient: "@friend",
            guest: true,
        };
        let second = Conversation {
            recipient: "@other",
            ..first
        };
        assert!(ReplyCursor::open(first_path.clone()).is_err());
        seed_cursor(&first_path, MessageId(42)).unwrap();
        seed_cursor(&second_path, MessageId(43)).unwrap();
        for (path, thread, expected) in [
            (&first_path, first, "to friend only"),
            (&second_path, second, "to other only"),
        ] {
            let mut cursor = ReplyCursor::open(path.clone()).unwrap();
            let mut after = cursor.last();
            let (tx, mut rx) = mpsc::unbounded_channel();
            follow_once(&atm, thread, &mut after, &tx).await.unwrap();
            cursor
                .deliver(
                    rx.try_recv().unwrap(),
                    async |reply| {
                        assert_eq!(reply.text, expected);
                        Ok(())
                    },
                    || Ok(()),
                )
                .await
                .unwrap();
            if thread.recipient == "@friend" {
                assert_eq!(fs::read_to_string(&second_path).unwrap(), "m43\n");
            }
            assert!(rx.try_recv().is_err());
            let mut after = ReplyCursor::open(path.clone()).unwrap().last();
            follow_once(&atm, thread, &mut after, &tx).await.unwrap();
            assert!(
                rx.try_recv().is_err(),
                "a restarted follower replayed a delivered reply"
            );
        }
        assert_eq!(fs::read_to_string(first_path).unwrap(), "m43\n");
        assert_eq!(fs::read_to_string(second_path).unwrap(), "m44\n");
        assert_eq!(
            fs::read_to_string(dir.path().join("calls")).unwrap(),
            concat!(
                "history --follow --json --last 50 -- @friend helper\n",
                "history --follow --json --last 50 -- @friend helper\n",
                "history --follow --json --last 50 -- @other helper\n",
                "history --follow --json --last 50 -- @other helper\n",
            )
        );
    }

    #[tokio::test]
    async fn empty_history_starts_at_zero() {
        let _guard = PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.cursor");
        let baseline = history_tip(Path::new("/bin/true"), OWNER_THREAD)
            .await
            .unwrap();
        seed_cursor(&path, baseline).unwrap();
        let cursor = ReplyCursor::open(path).unwrap();
        assert_eq!(cursor.last(), MessageId(0));
        assert_eq!(fs::read_to_string(&cursor.path).unwrap(), "m0\n");
    }

    #[tokio::test]
    async fn skipped_echoes_are_consumed_in_order_without_retrying_the_text() {
        use crate::{call::Replies, config::Route, echo::EchoBook};

        let dir = tempfile::tempdir().unwrap();
        let cursor_path = dir.path().join("history.cursor");
        seed_cursor(&cursor_path, MessageId(0)).unwrap();
        let mut cursor = ReplyCursor::open(cursor_path.clone()).unwrap();
        let route = Route {
            number: "200".into(),
            address: "@owner".into(),
            agent: "helper".into(),
            guest: false,
        };
        let echo = EchoBook::new(dir.path().to_path_buf()).thread(&route);
        let replies = Replies::default();
        for id in [MessageId(1), MessageId(9)] {
            echo.record_send(std::future::ready(Ok(id))).await.unwrap();
        }
        let mut texts = Vec::new();
        for (id, from, to, reply_to, body) in [
            ("m1", "@owner", "helper", None, "from WhatsApp"),
            ("m2", "helper", "helper", None, "schedule notice"),
            ("m3", "helper", "@owner", Some("m2"), "skip schedule reply"),
            ("m4", "@owner", "helper", None, "from ATM chat"),
            ("m5", "helper", "@owner", None, "skip standalone after chat"),
            ("m6", "helper", "helper", None, "another schedule notice"),
            ("m7", "helper", "@owner", Some("m6"), "skip schedule reply"),
            ("m8", "helper", "@owner", Some("m1"), "reply to WhatsApp"),
            ("m9", "@owner", "helper", None, "from WhatsApp again"),
            ("m10", "helper", "@owner", Some("m4"), "skip chat reply"),
            (
                "m11",
                "helper",
                "@owner",
                None,
                "skip standalone after WhatsApp",
            ),
            ("m12", "helper", "@owner", None, "[whatsapp]\nexplicit"),
        ] {
            let line =
                serde_json::json!({"id":id,"from":from,"to":to,"reply_to":reply_to,"body":body})
                    .to_string();
            let Some(reply) = thread_reply(&line, &route.agent, &route.address).unwrap() else {
                assert_ne!((from, to), ("helper", "@owner"));
                continue;
            };
            let id = reply.id;
            assert!(
                cursor
                    .deliver(
                        reply,
                        async |reply| {
                            echo.deliver(&replies, &route, reply, async |reply| {
                                assert!(reply.items.is_empty());
                                texts.push(reply.text);
                                Ok(())
                            })
                            .await
                        },
                        || Ok(())
                    )
                    .await
                    .unwrap()
            );
            assert_eq!(ReplyCursor::open(cursor_path.clone()).unwrap().last(), id);
        }
        assert_eq!(texts, ["reply to WhatsApp", "explicit"]);
    }

    #[tokio::test]
    async fn grouped_stop_notices_echo_if_any_answer_targets_whatsapp() {
        use crate::{call::Replies, config::Route, echo::EchoBook};

        let dir = tempfile::tempdir().unwrap();
        let route = Route {
            number: "200".into(),
            address: "@owner".into(),
            agent: "helper".into(),
            guest: false,
        };
        let echo = EchoBook::new(dir.path().to_path_buf()).thread(&route);
        echo.record_send(std::future::ready(Ok(MessageId(1))))
            .await
            .unwrap();
        let calls = Replies::default();
        for (reply_to, also_answers, expected) in [
            ("m2", Some(&["m3", "m1"][..]), true),
            ("m2", Some(&["m3", "m4"][..]), false),
            ("m1", None, true),
            ("m2", None, false),
        ] {
            let mut line = serde_json::json!({
                "id": "m5", "from": route.agent, "to": route.address,
                "body": "Seat stopped", "notice": true, "reply_to": reply_to,
            });
            if let Some(ids) = also_answers {
                line["also_answers"] = serde_json::json!(ids);
            }
            let reply = thread_reply(&line.to_string(), &route.agent, &route.address)
                .unwrap()
                .unwrap();
            let mut sent = false;
            echo.deliver(&calls, &route, reply, async |outbound| {
                assert_eq!(outbound.text, "Seat stopped");
                sent = true;
                Ok(())
            })
            .await
            .unwrap();
            assert_eq!(sent, expected, "{line}");
        }
    }

    #[tokio::test]
    async fn checkpoint_cannot_resurrect_or_overwrite_a_rebound_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.friend.300.cursor");
        for new_baseline in [None, Some(MessageId(100))] {
            save_cursor(&path, MessageId(10)).unwrap();
            let mut cursor = ReplyCursor::open(path.clone()).unwrap();
            let saved = cursor
                .deliver(
                    Reply::new(MessageId(11), None, "in flight"),
                    async |_| {
                        fs::remove_file(&path)?;
                        if let Some(new_baseline) = new_baseline {
                            seed_cursor(&path, new_baseline)?;
                        }
                        Ok(())
                    },
                    || Ok(()),
                )
                .await
                .unwrap();
            assert!(!saved);
            assert_eq!(
                fs::read_to_string(&path).ok().as_deref(),
                new_baseline.map(|_| "m100\n")
            );
        }
    }

    #[tokio::test]
    async fn advances_cursor_only_after_delivery_and_uses_it_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.cursor");
        fs::write(&path, "m99\n").unwrap();
        let mut cursor = ReplyCursor::open(path.clone()).unwrap();
        assert_eq!(cursor.last(), MessageId(99));
        let reply = || Reply::new(MessageId(100), None, "backlog");
        let error = cursor
            .deliver(reply(), async |_| anyhow::bail!("send failed"), || Ok(()))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "send failed");
        assert_eq!(fs::read_to_string(&path).unwrap(), "m99\n");
        assert_eq!(cursor.last(), MessageId(99));

        let mut cursor = ReplyCursor::open(path.clone()).unwrap();
        cursor
            .deliver(
                reply(),
                async |reply| {
                    assert_eq!(reply.text, "backlog");
                    assert_eq!(fs::read_to_string(&path).unwrap(), "m99\n");
                    Ok(())
                },
                || Ok(()),
            )
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "m100\n");
        let restarted = ReplyCursor::open(path).unwrap();
        assert_eq!(restarted.last(), MessageId(100));
    }
}
