use std::{
    fs::File,
    future::Future,
    io::{self, Read, Seek, SeekFrom},
    os::fd::AsRawFd,
    path::Path,
};

use anyhow::{Context, Result};
use whatsapp_rust::{
    ErrorChainExt,
    client::Client,
    download::MediaType,
    prelude::MessageBuilderExt,
    upload::{ClientUploadError, UploadResponse},
    wacore::upload::{EncryptedMediaInfo, UploadSource, encrypt_media_streaming},
    waproto::whatsapp::{
        Message,
        message::{AudioMessage, DocumentMessage},
    },
};

use super::{opus_duration, stage_dir};
use crate::{
    atm::{self, MessageId},
    poll,
};

#[derive(Debug, PartialEq, Eq)]
pub enum Item {
    File(String),
    Poll(poll::Definition),
}

pub struct Reply {
    id: MessageId,
    pub text: String,
    pub items: Vec<Item>,
}

fn line_body(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

fn poll_question(line: &str) -> Option<&str> {
    line.strip_prefix("[poll] ")
        .or_else(|| (line == "[poll]").then_some(""))
}

impl Reply {
    pub fn split(text: String, id: MessageId) -> Self {
        if !text
            .split_inclusive('\n')
            .map(line_body)
            .any(|line| line.starts_with("[file] ") || poll_question(line).is_some())
        {
            return Self {
                id,
                text,
                items: Vec::new(),
            };
        }
        let mut reply = Self {
            id,
            text: String::new(),
            items: Vec::new(),
        };
        let mut lines = text.split_inclusive('\n').peekable();
        while let Some(line) = lines.next() {
            let body = line_body(line);
            if let Some(path) = body.strip_prefix("[file] ") {
                reply.items.push(Item::File(path.to_owned()));
            } else if let Some(question) = poll_question(body) {
                let mut block = line.to_owned();
                let mut options = Vec::new();
                while let Some(option) = lines
                    .peek()
                    .and_then(|line| line_body(line).strip_prefix("- "))
                {
                    let Some(line) = lines.next() else { break };
                    options.push(option.trim().to_owned());
                    block.push_str(line);
                }
                if let Some(definition) = poll::Definition::from_lines(question, options) {
                    reply.items.push(Item::Poll(definition));
                } else {
                    eprintln!("atm-wa: leaving malformed WhatsApp poll in {id} as text");
                    reply.text.push_str(&block);
                }
            } else {
                reply.text.push_str(line);
            }
        }
        reply
    }

    /// Called only after the echo gate. A notification counts as delivery of a
    /// failed item, but a failed notification still leaves the reply unacked.
    pub async fn send<Ready, Upload, SendMessage, SendPoll>(
        self,
        atm: &Path,
        state_dir: &Path,
        ready: impl Fn() -> Ready,
        upload: impl Fn(Attachment) -> Upload,
        send: impl Fn(Message) -> SendMessage,
        send_poll: impl Fn(poll::Definition) -> SendPoll,
    ) -> Result<()>
    where
        Ready: Future<Output = Result<bool>>,
        Upload: Future<Output = Result<Message>>,
        SendMessage: Future<Output = Result<()>>,
        SendPoll: Future<Output = Result<()>>,
    {
        if !ready().await? {
            return Ok(());
        }
        if !self.text.trim().is_empty() {
            send(Message::text(self.text)).await?;
        }
        let id = self.id;
        for item in self.items {
            if !ready().await? {
                return Ok(());
            }
            let requested = match item {
                Item::Poll(definition) => {
                    send_poll(definition).await?;
                    continue;
                }
                Item::File(path) => path,
            };
            let attempt = async {
                let stage = stage_dir(state_dir)?;
                let path = stage.path().join("download");
                atm::history_file(atm, id, &requested, &path).await?;
                let attachment = Attachment::from_staged(&path, &requested)?;
                upload(attachment).await
            }
            .await;
            // A transfer may take a while. Don't send to a retired route even
            // if it was current when encryption/upload began.
            if !ready().await? {
                return Ok(());
            }
            let reason = match attempt {
                Ok(message) => {
                    let failure = if message.audio_message.as_option().is_some() {
                        "WhatsApp audio send failed"
                    } else {
                        "WhatsApp document send failed"
                    };
                    if send(message).await.is_ok() {
                        continue;
                    }
                    if !ready().await? {
                        return Ok(());
                    }
                    failure.to_owned()
                }
                Err(error) => error.to_string(),
            };
            eprintln!("atm-wa: could not send WhatsApp file {id}");
            send(Message::text(failure_notice(&requested, &reason))).await?;
        }
        Ok(())
    }
}

pub struct Attachment {
    file: File,
    name: String,
    mime: &'static str,
    media_type: MediaType,
}

impl Attachment {
    fn from_staged(path: &Path, requested: &str) -> Result<Self> {
        // The directive supplies display metadata only; the staged file is
        // the only path the bridge opens.
        let requested = Path::new(requested);
        let name = requested
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.contains('\\') && !name.chars().any(char::is_control))
            .context("file name is not suitable for WhatsApp")?;
        let (media_type, mime) = media_type_for_path(requested);
        Ok(Self {
            file: File::open(path).context("could not open staged file")?,
            name: name.to_owned(),
            mime,
            media_type,
        })
    }

    pub async fn upload(self, client: &Client) -> Result<Message> {
        let Self {
            file,
            name,
            mime,
            media_type,
        } = self;
        let (encrypted, info, seconds) = tokio::task::spawn_blocking(move || -> Result<_> {
            let seconds = if media_type == MediaType::Ptt {
                opus_duration::seconds(&file)
            } else {
                None
            };
            let (encrypted, info) = encrypt(file, media_type)?;
            Ok((encrypted, info, seconds))
        })
        .await
        .context("could not prepare file")??;
        let receipt = client
            .upload_stream(encrypted, info, media_type)
            .await
            .map_err(|error| upload_error(error, media_type))?;
        Ok(UploadedMedia::from(receipt).into_message(media_type, name, mime, seconds))
    }
}

struct UploadedMedia {
    url: String,
    direct_path: String,
    media_key_timestamp: i64,
    info: EncryptedMediaInfo,
}

impl From<UploadResponse> for UploadedMedia {
    fn from(upload: UploadResponse) -> Self {
        Self {
            url: upload.url,
            direct_path: upload.direct_path,
            media_key_timestamp: upload.media_key_timestamp,
            info: EncryptedMediaInfo {
                media_key: upload.media_key,
                file_sha256: upload.file_sha256,
                file_enc_sha256: upload.file_enc_sha256,
                file_length: upload.file_length,
                streaming_sidecar: upload.streaming_sidecar,
            },
        }
    }
}

impl UploadedMedia {
    fn into_message(
        self,
        media_type: MediaType,
        name: String,
        mime: &str,
        seconds: Option<u32>,
    ) -> Message {
        let mut message = Message::default();
        if matches!(media_type, MediaType::Audio | MediaType::Ptt) {
            let mut audio = AudioMessage::default()
                .with_mimetype(mime)
                .with_url(self.url)
                .with_direct_path(self.direct_path)
                .with_media_key(self.info.media_key)
                .with_file_sha256(self.info.file_sha256)
                .with_file_enc_sha256(self.info.file_enc_sha256)
                .with_file_length(self.info.file_length)
                .with_media_key_timestamp(self.media_key_timestamp)
                .with_ptt(media_type == MediaType::Ptt);
            audio.seconds = seconds;
            audio.streaming_sidecar = self.info.streaming_sidecar;
            message.audio_message = audio.into();
        } else {
            message.document_message = DocumentMessage::default()
                .with_file_name(name)
                .with_mimetype(mime)
                .with_url(self.url)
                .with_direct_path(self.direct_path)
                .with_media_key(self.info.media_key)
                .with_file_sha256(self.info.file_sha256)
                .with_file_enc_sha256(self.info.file_enc_sha256)
                .with_file_length(self.info.file_length)
                .with_media_key_timestamp(self.media_key_timestamp)
                .into();
        }
        message
    }
}

fn upload_error(error: ClientUploadError, media_type: MediaType) -> anyhow::Error {
    let reason = match (error.http_status(), media_type) {
        // The published document limit is an upper bound, not a guarantee.
        (Some(413), MediaType::Document) => {
            "WhatsApp rejected the upload size (documents up to 2 GB)"
        }
        (Some(413), _) => "WhatsApp rejected the upload size",
        _ => "WhatsApp upload failed",
    };
    anyhow::Error::new(error).context(reason)
}

struct Ciphertext {
    file: File,
    len: u64,
}

impl UploadSource for Ciphertext {
    fn len(&self) -> u64 {
        self.len
    }

    fn reader_from(&self, offset: u64) -> io::Result<Box<dyn Read + Send>> {
        // Reopen, not try_clone: retries/resumes need an independent offset.
        let mut reader = File::open(format!("/proc/self/fd/{}", self.file.as_raw_fd()))?;
        reader.seek(SeekFrom::Start(offset))?;
        Ok(Box::new(reader))
    }
}

fn encrypt(file: File, media_type: MediaType) -> Result<(Ciphertext, EncryptedMediaInfo)> {
    // The SDK can stream retryable ciphertext, not a plaintext reader. Stage
    // it privately on disk so neither plaintext nor ciphertext needs a Vec.
    let mut encrypted = tempfile::tempfile().context("could not stage file for upload")?;
    let info = encrypt_media_streaming(file, &mut encrypted, media_type)
        .context("could not prepare file for upload")?;
    let len = encrypted
        .metadata()
        .context("could not inspect staged file")?
        .len();
    Ok((
        Ciphertext {
            file: encrypted,
            len,
        },
        info,
    ))
}

fn failure_notice(requested: &str, reason: &str) -> String {
    let basename = requested
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !matches!(*name, "" | "." | ".."))
        .unwrap_or("attachment");
    let name: String = basename
        .chars()
        .take(96)
        .map(|ch| if ch.is_control() { '_' } else { ch })
        .collect();
    format!("[file] {name} could not be sent: {reason}")
}

fn media_type_for_path(file: &Path) -> (MediaType, &'static str) {
    let ext = file
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mime = match ext.as_str() {
        "mp3" => return (MediaType::Audio, "audio/mpeg"),
        "m4a" => return (MediaType::Audio, "audio/mp4"),
        "aac" => return (MediaType::Audio, "audio/aac"),
        "ogg" | "opus" => return (MediaType::Ptt, "audio/ogg; codecs=opus"),
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "epub" => "application/epub+zip",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "xml" => "application/xml",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "tif" | "tiff" => "image/tiff",
        "heic" => "image/heic",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        _ => "application/octet-stream",
    };
    (MediaType::Document, mime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        fs,
        future::ready,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
    };

    use anyhow::anyhow;

    fn id() -> MessageId {
        MessageId::parse("m10").unwrap()
    }

    #[test]
    fn only_a_size_refusal_mentions_the_document_limit() {
        use whatsapp_rust::http::HttpStatusError;

        let refused = |status, media_type| {
            upload_error(
                ClientUploadError::Status {
                    context: "private upstream response".into(),
                    status: HttpStatusError { status },
                },
                media_type,
            )
        };
        assert_eq!(
            failure_notice(
                "/somewhere/video.mp4",
                &refused(413, MediaType::Document).to_string()
            ),
            "[file] video.mp4 could not be sent: WhatsApp rejected the upload size (documents up to 2 GB)"
        );
        assert_eq!(
            refused(403, MediaType::Document).to_string(),
            "WhatsApp upload failed"
        );
        assert_eq!(
            failure_notice(
                "/somewhere/drill.mp3",
                &refused(413, MediaType::Audio).to_string()
            ),
            "[file] drill.mp3 could not be sent: WhatsApp rejected the upload size"
        );
    }

    #[test]
    fn only_directive_lines_are_removed_and_keep_their_order() {
        let parts = Reply::split(
            "mention [file] /plain\r\n[file] ~/work/one two.pdf\r\n  [file] /literal\n[file] /last"
                .into(),
            id(),
        );
        assert_eq!(parts.text, "mention [file] /plain\r\n  [file] /literal\n");
        assert_eq!(
            parts.items,
            [
                Item::File("~/work/one two.pdf".into()),
                Item::File("/last".into())
            ]
        );
        assert_eq!(
            Reply::split("[file] \n".into(), id()).items,
            [Item::File("".into())]
        );
        let text_only = Reply::split("plain text\n".into(), id());
        assert_eq!(text_only.text, "plain text\n");
        assert!(text_only.items.is_empty());
    }

    #[test]
    fn malformed_polls_are_verbatim_text_and_dont_swallow_later_directives() {
        for bad in [
            "[poll] Only one\r\n- A\r\n".to_owned(),
            "[poll] \n- A\n- B\n".to_owned(),
            "[poll] Duplicate\n- A\n-  A \n".to_owned(),
            "[poll] Gap\n- A\n\n- B\n".to_owned(),
            "[poll] Blank option\n- A\n- \n".to_owned(),
            format!(
                "[poll] Too many\n{}",
                (0..13).map(|i| format!("- {i}\n")).collect::<String>()
            ),
        ] {
            let reply = Reply::split(
                format!("{bad}[poll] Good?\r\n- C\r\n- D\r\n[file] /next"),
                id(),
            );
            assert_eq!(reply.text, bad);
            assert_eq!(
                reply.items,
                [
                    Item::Poll(
                        poll::Definition::from_lines("Good?", vec!["C".into(), "D".into()])
                            .unwrap()
                    ),
                    Item::File("/next".into())
                ]
            );
        }
        let dozen = format!(
            "[poll] Twelve\n{}",
            (0..12).map(|i| format!("- {i}\n")).collect::<String>()
        );
        assert!(
            matches!(Reply::split(dozen, id()).items.as_slice(), [Item::Poll(def)] if def.options.len() == 12)
        );
    }

    #[test]
    fn playable_audio_extensions_choose_audio_uploads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("download");
        fs::write(&path, b"synthetic file").unwrap();
        for (name, media_type, mime) in [
            ("drill.MP3", MediaType::Audio, "audio/mpeg"),
            ("track.m4a", MediaType::Audio, "audio/mp4"),
            ("track.aac", MediaType::Audio, "audio/aac"),
            ("track.ogg", MediaType::Ptt, "audio/ogg; codecs=opus"),
            ("track.OPUS", MediaType::Ptt, "audio/ogg; codecs=opus"),
            ("track.wav", MediaType::Document, "audio/wav"),
            ("track.flac", MediaType::Document, "audio/flac"),
            ("track.mp4", MediaType::Document, "video/mp4"),
            ("track.mp3.pdf", MediaType::Document, "application/pdf"),
        ] {
            let file = Attachment::from_staged(&path, name).unwrap();
            assert_eq!((file.media_type, file.mime), (media_type, mime), "{name}");
        }
    }

    #[test]
    fn uploaded_audio_builds_the_requested_ptt_mode_with_streaming_metadata() {
        for (name, expected_mime, ptt, seconds) in [
            ("track.mp3", "audio/mpeg", false, None),
            ("track.ogg", "audio/ogg; codecs=opus", true, Some(2)),
            ("track.opus", "audio/ogg; codecs=opus", true, None),
        ] {
            let file = tempfile::tempfile().unwrap();
            let length = 70 * 1024;
            file.set_len(length).unwrap();
            let (media_type, mime) = media_type_for_path(Path::new(name));
            let (_, info) = encrypt(file, media_type).unwrap();
            let sidecar = info.streaming_sidecar.clone().unwrap();
            assert!(!sidecar.is_empty());
            let media_key = info.media_key;
            let message = UploadedMedia {
                url: "synthetic-url".into(),
                direct_path: "/audio/upload".into(),
                media_key_timestamp: 123,
                info,
            }
            .into_message(media_type, name.into(), mime, seconds);
            assert!(message.document_message.as_option().is_none());
            let audio = message.audio_message.unwrap();
            assert_eq!(audio.mimetype.as_deref(), Some(expected_mime));
            assert_eq!(audio.ptt, Some(ptt), "{name}");
            assert_eq!(audio.seconds, seconds);
            assert_eq!(audio.waveform, None);
            assert_eq!(audio.url.as_deref(), Some("synthetic-url"));
            assert_eq!(audio.direct_path.as_deref(), Some("/audio/upload"));
            assert_eq!(audio.media_key.as_deref(), Some(media_key.as_slice()));
            assert_eq!(audio.media_key_timestamp, Some(123));
            assert_eq!(audio.file_length, Some(length));
            assert_eq!(audio.streaming_sidecar, Some(sidecar));
        }
    }

    fn fake_atm(dir: &Path) -> PathBuf {
        let path = dir.join("fake-atm");
        fs::write(
            &path,
            r#"#!/bin/sh
set -eu
[ "$#" = 6 ]
[ "$1 $2 $3 $5" = 'history file m10 --out' ]
[ "$(readlink /proc/$$/fd/1)" = /dev/null ]
[ "$(readlink /proc/$$/fd/2)" = /dev/null ]
base=$(cd "${0%/*}" && pwd -P)
case "$6" in
    "$base"/state/transfer-*/download) ;;
    *) exit 7 ;;
esac
[ "$(stat -c %a "${6%/*}")" = 700 ]
printf '%s\n' "$4" >> "${0%/*}/requested"
case "$4" in
    '~/work/one two.mp4'|'/work/upload-fails.zip'|'/work/send-fails.pdf'|'/work/last.txt')
        printf 'synthetic file' > "$6" ;;
    '~/work/missing.txt')
        printf '%s\n' "atm: not on that message's [file] line" >&2
        exit 3 ;;
    '/outside/outside.txt')
        printf '%s\n' "atm: outside the sender's folders" >&2
        exit 4 ;;
    *) exit 7 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn fake_document(attachment: Attachment) -> Message {
        let mut message = Message::default();
        message.document_message = DocumentMessage::default()
            .with_file_name(attachment.name)
            .with_mimetype(attachment.mime)
            .into();
        message
    }

    async fn no_poll(_: poll::Definition) -> Result<()> {
        panic!("unexpected poll")
    }

    #[tokio::test]
    async fn chat_sends_text_first_then_polls_documents_and_safe_failure_notices_in_order() {
        let _guard = crate::PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let atm = fake_atm(dir.path());
        let state = dir.path().join("state");
        fs::create_dir(&state).unwrap();
        let body = "before\n[poll] First?\n- Yes\n- No\n[file] ~/work/one two.mp4\n\
            [file] /outside/outside.txt\n[file] ~/work/missing.txt\nafter\n[file] /work/upload-fails.zip\n\
            [file] /work/send-fails.pdf\n[poll] Second?\n- A\n- B\n[file] /work/last.txt";
        let sent = RefCell::new(Vec::new());
        Reply::split(body.into(), id())
            .send(
                &atm,
                &state,
                || ready(Ok(true)),
                |mut attachment| {
                    let mut bytes = String::new();
                    attachment.file.read_to_string(&mut bytes).unwrap();
                    assert_eq!(bytes, "synthetic file");
                    assert_eq!(fs::read_dir(&state).unwrap().count(), 1);
                    ready(if attachment.name == "upload-fails.zip" {
                        Err(anyhow!("https://cdn.example/hidden").context("WhatsApp upload failed"))
                    } else {
                        Ok(fake_document(attachment))
                    })
                },
                |message| {
                    if let Some(doc) = message.document_message.as_option() {
                        let name = doc.file_name.as_deref().unwrap();
                        if name == "send-fails.pdf" {
                            return ready(Err(anyhow!("private SDK error")));
                        }
                        sent.borrow_mut().push(format!(
                            "document: {name} ({})",
                            doc.mimetype.as_deref().unwrap()
                        ));
                    } else {
                        sent.borrow_mut().push(message.conversation.unwrap());
                    }
                    ready(Ok(()))
                },
                |definition| {
                    assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
                    sent.borrow_mut().push(format!(
                        "poll: {} {}",
                        definition.question,
                        definition.options.join("/")
                    ));
                    ready(Ok(()))
                },
            )
            .await
            .unwrap();
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
        assert_eq!(
            fs::read_to_string(dir.path().join("requested")).unwrap(),
            "~/work/one two.mp4\n/outside/outside.txt\n~/work/missing.txt\n/work/upload-fails.zip\n/work/send-fails.pdf\n/work/last.txt\n"
        );
        assert_eq!(
            *sent.borrow(),
            [
                "before\nafter\n",
                "poll: First? Yes/No",
                "document: one two.mp4 (video/mp4)",
                "[file] outside.txt could not be sent: outside the sender's folders",
                "[file] missing.txt could not be sent: not on that message's [file] line",
                "[file] upload-fails.zip could not be sent: WhatsApp upload failed",
                "[file] send-fails.pdf could not be sent: WhatsApp document send failed",
                "poll: Second? A/B",
                "document: last.txt (text/plain)",
            ]
        );
    }

    #[tokio::test]
    async fn failed_notification_returns_error_to_leave_the_reply_pending() {
        let _guard = crate::PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let atm = fake_atm(dir.path());
        let state = dir.path().join("state");
        fs::create_dir(&state).unwrap();
        let result = Reply::split("[file] ~/work/missing.txt".into(), id())
            .send(
                &atm,
                &state,
                || ready(Ok(true)),
                |_| async { panic!("must not attempt upload after refusal") },
                |message| {
                    assert_eq!(
                        message.conversation.as_deref(),
                        Some("[file] missing.txt could not be sent: not on that message's [file] line")
                    );
                    ready(Err(anyhow!("WhatsApp unavailable")))
                },
                no_poll,
            )
            .await;
        assert_eq!(result.unwrap_err().to_string(), "WhatsApp unavailable");
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn route_retired_during_upload_never_sends_a_document() {
        let _guard = crate::PROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let atm = fake_atm(dir.path());
        let state = dir.path().join("state");
        fs::create_dir(&state).unwrap();
        let current = Cell::new(true);
        Reply::split("[file] /work/last.txt".into(), id())
            .send(
                &atm,
                &state,
                || ready(Ok(current.get())),
                |attachment| {
                    current.set(false);
                    ready(Ok(fake_document(attachment)))
                },
                |_| async { panic!("retired route must not send anything") },
                no_poll,
            )
            .await
            .unwrap();
        assert!(!current.get());
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
    }

    #[test]
    fn eighty_mib_streams_to_disk_and_resume_readers_have_independent_offsets() {
        use whatsapp_rust::wacore::upload::encrypted_len;
        let file = tempfile::tempfile().unwrap();
        let size = 80 * 1024 * 1024;
        file.set_len(size as u64).unwrap();
        let (ciphertext, info) = encrypt(file, MediaType::Document).unwrap();
        assert_eq!(info.file_length, size as u64);
        assert_eq!(ciphertext.len(), encrypted_len(size) as u64);
        assert!(info.streaming_sidecar.is_none());
        let mut first = ciphertext.reader_from(0).unwrap();
        let mut resumed = ciphertext.reader_from(16).unwrap();
        let mut prefix = [0; 32];
        let mut suffix = [0; 16];
        first.read_exact(&mut prefix).unwrap();
        resumed.read_exact(&mut suffix).unwrap();
        assert_eq!(&prefix[16..], &suffix);
        let mut tail = Vec::new();
        ciphertext
            .reader_from(ciphertext.len() - 10)
            .unwrap()
            .read_to_end(&mut tail)
            .unwrap();
        assert_eq!(tail.len(), 10);
    }
}
