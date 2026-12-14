use std::{
    fs::{self, File, OpenOptions, Permissions},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};

use anyhow::{Context, Result};
use tempfile::TempDir;
use whatsapp_rust::{download::Downloadable, prelude::MessageExt, waproto::whatsapp::Message};

use crate::atm::SendAttachment;

mod opus_duration;
pub mod outbound;

pub struct Attachment<'m> {
    media: &'m dyn Downloadable,
    original: Option<&'m str>,
    document: bool,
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
                document: true,
                mime: doc.mimetype.as_deref(),
                caption: doc.caption.as_deref(),
            })
        } else if !document_only && let Some(image) = body.image_message.as_option() {
            Some(Self {
                media: image,
                original: None,
                document: false,
                mime: image.mimetype.as_deref(),
                caption: image.caption.as_deref(),
            })
        } else {
            None
        }
    }

    pub fn name(&self, id: &str) -> String {
        attachment_name(self.original, id, media_type(self.mime))
    }

    pub fn caption(&self) -> &str {
        self.caption.unwrap_or_default()
    }

    pub fn for_atm<'p>(&self, staged: &'p Path) -> SendAttachment<'p> {
        if self.document {
            SendAttachment::File(staged)
        } else {
            SendAttachment::Picture(staged)
        }
    }

    pub async fn download(
        &self,
        path: &Path,
        download: &impl AsyncFn(&dyn Downloadable, File) -> Result<()>,
    ) -> Result<()> {
        let writer = OpenOptions::new()
            .write(true)
            .read(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .context("could not stage WhatsApp file")?;
        download(self.media, writer)
            .await
            .context("WhatsApp download failed")
    }
}

const TRANSFER_PREFIX: &str = "transfer-";

/// Only call with the session lock held and before starting any transfers.
pub fn clear_stale_transfers(state_dir: &Path) -> Result<()> {
    for entry in fs::read_dir(state_dir).context("list state_dir for abandoned transfers")? {
        let entry = entry.context("read state_dir entry")?;
        if entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(TRANSFER_PREFIX.as_bytes())
            && entry
                .file_type()
                .context("inspect abandoned transfer")?
                .is_dir()
        {
            fs::remove_dir_all(entry.path())
                .context("remove abandoned WhatsApp file staging folder")?;
        }
    }
    Ok(())
}

pub fn stage_dir(state_dir: &Path) -> Result<TempDir> {
    // ATM opens attachment paths without following any symlink components.
    let state_dir = fs::canonicalize(state_dir).context("resolve state_dir for file staging")?;
    tempfile::Builder::new()
        .prefix(TRANSFER_PREFIX)
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(state_dir)
        .context("could not create private file staging folder")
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
}
