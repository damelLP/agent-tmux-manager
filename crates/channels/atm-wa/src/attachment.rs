use std::{
    env,
    fs::File,
    io,
    os::fd::{AsRawFd, OwnedFd},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use jiff::{civil::Date, tz::TimeZone};
use rustix::{
    fs::{self, Mode, OFlags},
    io::Errno,
};
use tempfile::NamedTempFile;
use whatsapp_rust::{
    Timestamp, download::Downloadable, prelude::MessageExt, waproto::whatsapp::Message,
};

use crate::atm;

mod opus_duration;
pub mod outbound;

pub struct Attachment<'m> {
    media: &'m dyn Downloadable,
    original: Option<&'m str>,
    mime: Option<&'m str>,
    caption: Option<&'m str>,
}

impl<'m> Attachment<'m> {
    pub fn from_message(message: &'m Message) -> Option<Self> {
        let mut body = message;
        let mut document_only = false;
        loop {
            if body.device_sent_message.is_set()
                || body.edited_message.is_set()
                || body.protocol_message.is_set()
                || body.is_view_once()
            {
                return None;
            }
            if let Some(inner) = body.ephemeral_message.message.as_option() {
                body = inner;
            } else if let Some(inner) = body.document_with_caption_message.message.as_option() {
                document_only = true;
                body = inner;
            } else {
                break;
            }
        }
        if let Some(doc) = body.document_message.as_option() {
            Some(Self {
                media: doc,
                original: doc.file_name.as_deref(),
                mime: doc.mimetype.as_deref(),
                caption: doc.caption.as_deref(),
            })
        } else if !document_only && let Some(image) = body.image_message.as_option() {
            Some(Self {
                media: image,
                original: None,
                mime: image.mimetype.as_deref(),
                caption: image.caption.as_deref(),
            })
        } else {
            None
        }
    }

    pub async fn relay(
        &self,
        atm: &Path,
        agent: &str,
        id: &str,
        date: Date,
        download: &impl AsyncFn(&dyn Downloadable, File) -> Result<()>,
    ) -> String {
        let mime = media_type(self.mime);
        let name = attachment_name(self.original, id, mime);
        let home = home_dir();
        let result = async {
            let dir = atm::seat_dir(atm, agent).await?;
            let dir = expand_seat_dir(&dir, home.as_deref())?;
            let (inbox, stage) = stage_inbox(&dir)?;
            let writer = stage
                .as_file()
                .try_clone()
                .context("open temporary inbox file")?;
            download(self.media, writer)
                .await
                .context("WhatsApp download failed")?;
            let candidate = format!("{date}-{name}");
            let (file_name, size) =
                tokio::task::spawn_blocking(move || publish(inbox, stage, &candidate))
                    .await
                    .context("could not finish saving file")??;
            Ok::<_, anyhow::Error>((dir.join("inbox").join(file_name), size))
        }
        .await;
        let mut notice = match result {
            Ok((path, size)) => format!(
                "[file] {name} ({size} bytes, {mime}) saved to {}",
                display_path(&path, home.as_deref()).display()
            ),
            Err(error) => {
                // SDK errors can contain URLs and path errors can contain local names.
                eprintln!("atm-wa: could not save WhatsApp file {}", id.escape_debug());
                format!("[file] {name} could not be saved: {error}")
            }
        };
        if let Some(caption) = self.caption.filter(|caption| !caption.is_empty()) {
            notice.push('\n');
            notice.push_str(caption);
        }
        notice
    }
}

pub fn local_date(sent: Timestamp, received: Timestamp, zone: &TimeZone) -> Date {
    [sent, received]
        .into_iter()
        .find_map(|time| jiff::Timestamp::from_millisecond(time.as_millis()).ok())
        .unwrap_or_else(jiff::Timestamp::now)
        .to_zoned_datetime(zone.clone())
        .date()
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
}

fn expand_seat_dir(path: &Path, home: Option<&Path>) -> Result<PathBuf> {
    if let Ok(rest) = path.strip_prefix("~") {
        return Ok(home
            .context("HOME is unavailable for the seat folder")?
            .join(rest));
    }
    ensure!(
        path.is_absolute(),
        "seat folder must be absolute or start with ~/"
    );
    Ok(path.to_owned())
}

fn display_path(path: &Path, home: Option<&Path>) -> PathBuf {
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(tail) => Path::new("~").join(tail),
        None => path.to_owned(),
    }
}

fn stage_inbox(seat: &Path) -> Result<(OwnedFd, NamedTempFile)> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let seat = fs::open(seat, flags, Mode::empty()).context("could not open seat folder")?;
    match fs::mkdirat(&seat, "inbox", Mode::RUSR | Mode::WUSR | Mode::XUSR) {
        Ok(()) | Err(Errno::EXIST) => (),
        Err(error) => return Err(error).context("could not create inbox"),
    }
    let inbox = fs::openat(&seat, "inbox", flags | OFlags::NOFOLLOW, Mode::empty())
        .context("inbox must be a real directory")?;
    // Anchor staging and publication to this directory handle, even if the
    // configured path changes or the inbox is renamed during the download.
    let stage = NamedTempFile::new_in(fd_path(&inbox)).context("could not stage inbox file")?;
    Ok((inbox, stage))
}

fn fd_path(fd: &impl AsRawFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

fn publish(inbox: OwnedFd, mut stage: NamedTempFile, candidate: &str) -> Result<(String, u64)> {
    stage
        .as_file()
        .sync_all()
        .context("could not sync inbox file")?;
    let size = stage
        .as_file()
        .metadata()
        .context("could not read saved file size")?
        .len();
    let path = fd_path(&inbox);
    let (stem, ext) = candidate.rsplit_once('.').unwrap_or((candidate, ""));
    let ext = if ext.is_empty() {
        String::new()
    } else {
        format!(".{ext}")
    };
    for version in 1..=u64::MAX {
        let name = if version == 1 {
            candidate.to_owned()
        } else {
            format!("{stem}-{version}{ext}")
        };
        match stage.persist_noclobber(path.join(&name)) {
            Ok(_) => return Ok((name, size)),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => stage = error.file,
            Err(error) => return Err(error.error).context("could not publish inbox file"),
        }
    }
    bail!("no free inbox filename")
}

fn attachment_name(original: Option<&str>, id: &str, mime: &str) -> String {
    if let Some(base) = original.and_then(|name| name.rsplit(['/', '\\']).next()) {
        let base = base.trim().trim_start_matches('.');
        let (stem, ext) = base.rsplit_once('.').unwrap_or((base, ""));
        let stem = safe_part(stem, 112);
        if stem.bytes().any(|b| b.is_ascii_alphanumeric()) {
            let ext = safe_part(ext, 16);
            return if ext.is_empty() {
                stem
            } else {
                format!("{stem}.{ext}")
            };
        }
    }
    let id = safe_part(id, 64);
    let id = if id.is_empty() { "unknown" } else { &id };
    format!("wa-{id}.{}", mime_extension(mime))
}

fn safe_part(input: &str, max: usize) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if ch == '.' && (out.is_empty() || out.ends_with('.')) {
            continue;
        }
        out.push(
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            },
        );
        if out.len() == max {
            break;
        }
    }
    out.truncate(out.trim_end_matches('.').len());
    out
}

fn media_type(raw: Option<&str>) -> &str {
    fn token(s: &str) -> bool {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
    }
    raw.and_then(|mime| mime.split(';').next())
        .map(str::trim)
        .filter(|mime| {
            mime.len() <= 127
                && mime
                    .split_once('/')
                    .is_some_and(|(kind, subtype)| token(kind) && token(subtype))
        })
        .unwrap_or("application/octet-stream")
}

fn mime_extension(mime: &str) -> String {
    let mime = mime.to_ascii_lowercase();
    let (_, subtype) = mime.split_once('/').unwrap_or_default();
    match mime.as_str() {
        "image/jpeg" => "jpg",
        "image/svg+xml" => "svg",
        "image/tiff" => "tif",
        "application/zip" | "application/x-zip-compressed" => "zip",
        "application/gzip" | "application/x-gzip" => "gz",
        "text/plain" => "txt",
        "application/msword" => "doc",
        "application/vnd.ms-excel" => "xls",
        "application/vnd.ms-powerpoint" => "ppt",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        _ if !subtype.is_empty()
            && subtype.len() <= 12
            && subtype.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            subtype
        }
        _ => "bin",
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Write, os::unix::fs::symlink};

    #[test]
    fn attachment_names_are_safe_basenames_and_keep_the_extension() {
        for (original, mime, expected) in [
            (
                Some("../../.flight..plan 1.pdf"),
                "application/pdf",
                "flight.plan_1.pdf",
            ),
            (
                Some(r"C:\private\budget?.xlsx"),
                "application/octet-stream",
                "budget_.xlsx",
            ),
            (Some("../.."), "image/jpeg", "wa-stanza-1.jpg"),
            (None, "image/png", "wa-stanza-1.png"),
            (None, "application/octet-stream", "wa-stanza-1.bin"),
        ] {
            let got = attachment_name(original, "stanza-1", mime);
            assert_eq!(got, expected);
            assert!(!got.starts_with('.') && !got.contains(".."));
        }
        let long = format!("{}.pdf", "a".repeat(300));
        let got = attachment_name(Some(&long), "id", "application/pdf");
        assert_eq!(got, format!("{}.pdf", "a".repeat(112)));
        assert_eq!(media_type(Some("image/JPEG; charset=x")), "image/JPEG");
        assert_eq!(
            media_type(Some("image/jpg\nheader")),
            "application/octet-stream"
        );
        assert_eq!(
            attachment_name(None, "../../id", "image/JPEG"),
            "wa-_._id.jpg"
        );
    }

    #[test]
    fn expands_home_for_seat_and_shortens_only_paths_under_home() {
        let home = Path::new("/home/example");
        let seat = expand_seat_dir(Path::new("~/work"), Some(home)).unwrap();
        assert_eq!(seat, home.join("work"));
        assert_eq!(
            display_path(&seat.join("inbox/document.pdf"), Some(home)),
            Path::new("~/work/inbox/document.pdf")
        );
        let outside = Path::new("/home/example-other/work");
        assert_eq!(display_path(outside, Some(home)), outside);
        assert!(expand_seat_dir(Path::new("~/work"), None).is_err());
        assert!(expand_seat_dir(Path::new("work"), Some(home)).is_err());
    }

    #[test]
    fn name_date_uses_original_timestamp_in_local_zone() {
        let at = |iso: &str| {
            Timestamp::from_millis(iso.parse::<jiff::Timestamp>().unwrap().as_millisecond())
                .unwrap()
        };
        assert_eq!(
            local_date(
                at("2026-01-02T23:59:00Z"),
                at("2026-01-04T00:01:00Z"),
                &TimeZone::fixed(jiff::tz::offset(2)),
            )
            .to_string(),
            "2026-01-03"
        );
    }

    #[test]
    fn collisions_never_replace_files_or_follow_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let (inbox, stage) = stage_inbox(dir.path()).unwrap();
        let base = dir.path().join("inbox");
        fs::write(base.join("2026-01-02-note.pdf"), b"first").unwrap();
        let unmade = dir.path().join("do-not-create");
        symlink(&unmade, base.join("2026-01-02-note-2.pdf")).unwrap();
        stage.as_file().write_all(b"third").unwrap();
        let (name, size) = publish(inbox, stage, "2026-01-02-note.pdf").unwrap();
        assert_eq!(name, "2026-01-02-note-3.pdf");
        assert_eq!(size, 5);
        assert_eq!(fs::read(base.join(name)).unwrap(), b"third");
        assert_eq!(
            fs::read(base.join("2026-01-02-note.pdf")).unwrap(),
            b"first"
        );
        assert_eq!(
            fs::read_link(base.join("2026-01-02-note-2.pdf")).unwrap(),
            unmade
        );
        assert!(!unmade.exists());
    }

    #[test]
    fn symlinked_inbox_is_not_a_save_destination() {
        let seat = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        symlink(other.path(), seat.path().join("inbox")).unwrap();
        assert_eq!(
            stage_inbox(seat.path()).unwrap_err().to_string(),
            "inbox must be a real directory"
        );
        assert_eq!(fs::read_dir(other.path()).unwrap().count(), 0);
    }
}
