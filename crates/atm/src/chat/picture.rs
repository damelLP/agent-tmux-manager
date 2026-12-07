//! A picture for a draft: read off the clipboard with `wl-paste` (Wayland) or `xclip` (X11), checked, and kept as a
//! file of the chat's own until the message it goes with is sent. The daemon is told the file's path and keeps its
//! own copy; the draft holds only the label `[Image #N]`.

use super::scratch;
use atm_core::limits::MAX_IMAGE;
use atm_core::message::image_type;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

/// A picture kept as a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    pub path: PathBuf,
    /// `image/png` and the like, read from the picture itself.
    pub media_type: &'static str,
    pub bytes: u64,
}

/// The kinds a message may carry, the one the chat would rather have first.
const KINDS: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];
const NONE: &str = "no picture on the clipboard";

/// What stands for picture `number` in a draft and in the message sent.
pub fn label(number: u32) -> String {
    format!("[Image #{number}]")
}

/// A picture in words: `Image #1  PNG  240 KB`.
pub fn words(number: u32, media_type: &str, bytes: u64) -> String {
    let kind = match media_type {
        "image/png" => "PNG",
        "image/jpeg" => "JPEG",
        "image/gif" => "GIF",
        "image/webp" => "WebP",
        other => other,
    };
    format!("Image #{number}  {kind}  {}", size(bytes))
}

/// A file's size as a person reads it: `812 B`, `240 KB`, `1.2 MB`.
pub fn size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    if bytes < KB {
        format!("{bytes} B")
    } else if bytes < MB {
        format!("{} KB", bytes.div_ceil(KB))
    } else {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    }
}

/// Reads the clipboard's picture into a file of the chat's own. Runs a program and waits for it: call it off the
/// drawing thread.
pub fn from_clipboard() -> Result<Picture, String> {
    let bytes = read()?;
    keep(scratch::folder()?, &bytes)
}

/// The clipboard's picture, as the program for this display hands it over.
fn read() -> Result<Vec<u8>, String> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    if set("WAYLAND_DISPLAY") {
        let kinds = run("wl-paste", &["--list-types"])?;
        let kind = choose(&String::from_utf8_lossy(&kinds)).ok_or(NONE)?;
        run("wl-paste", &["--no-newline", "--type", kind])
    } else if set("DISPLAY") {
        let clipboard = ["-selection", "clipboard", "-o", "-t"];
        let kinds = run("xclip", &[&clipboard[..], &["TARGETS"]].concat())?;
        let kind = choose(&String::from_utf8_lossy(&kinds)).ok_or(NONE)?;
        run("xclip", &[&clipboard[..], &[kind]].concat())
    } else {
        Err("no display here: the clipboard cannot be read".to_owned())
    }
}

/// What `program` printed. An empty clipboard is not a fault of the program's: it reads as no picture.
fn run(program: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => {
                format!("{program} is not installed: it reads the clipboard's picture")
            }
            _ => format!("cannot run {program}: {e}"),
        })?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let said = said.lines().next().unwrap_or("").trim();
    let empty = ["Nothing is copied", "not available"];
    if said.is_empty() || empty.iter().any(|words| said.contains(words)) {
        Err(NONE.to_owned())
    } else {
        Err(format!("{program}: {said}"))
    }
}

/// The kind to ask the clipboard for, given the kinds it offers (one to a line).
fn choose(offered: &str) -> Option<&'static str> {
    KINDS
        .into_iter()
        .find(|kind| offered.lines().any(|line| line.trim() == *kind))
}

/// Checks `bytes` are a picture a message may carry, and writes them to a new file in `dir`.
fn keep(dir: &Path, bytes: &[u8]) -> Result<Picture, String> {
    let media_type =
        image_type(bytes).ok_or("the clipboard's picture is not a PNG, JPEG, GIF or WebP")?;
    let length = bytes.len() as u64;
    if length > MAX_IMAGE {
        return Err(format!(
            "the picture is {}; the most is {} MB",
            size(length),
            MAX_IMAGE / (1024 * 1024)
        ));
    }
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let kind = media_type.trim_start_matches("image/");
    let name = format!("picture-{}.{kind}", NEXT.fetch_add(1, Ordering::Relaxed));
    let path = dir.join(name);
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut file| file.write_all(bytes));
    match written {
        Ok(()) => Ok(Picture {
            path,
            media_type,
            bytes: length,
        }),
        Err(e) => {
            let _ = fs::remove_file(&path);
            Err(format!("cannot keep the picture: {e}"))
        }
    }
}

#[cfg(test)]
pub const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_picture_is_named_by_its_number_kind_and_size() {
        assert_eq!(label(2), "[Image #2]");
        assert_eq!(words(1, "image/png", 245_760), "Image #1  PNG  240 KB");
        assert_eq!(words(3, "image/webp", 100), "Image #3  WebP  100 B");
        assert_eq!(size(1023), "1023 B");
        assert_eq!(size(1025), "2 KB");
        assert_eq!(size(1_258_291), "1.2 MB");
    }

    #[test]
    fn the_kind_asked_for_is_one_the_clipboard_offers() {
        // A screenshot tool offers the picture; a browser offers it in several kinds, and text beside it.
        assert_eq!(choose("image/png\n"), Some("image/png"));
        assert_eq!(
            choose("text/html\nimage/jpeg\nimage/png\n"),
            Some("image/png")
        );
        assert_eq!(choose("image/bmp\nimage/webp\n"), Some("image/webp"));
        // Text alone, or a kind no message carries, is no picture.
        assert_eq!(choose("text/plain;charset=utf-8\nUTF8_STRING\n"), None);
        assert_eq!(choose("image/bmp\nimage/svg+xml\n"), None);
        assert_eq!(choose(""), None);
    }

    #[test]
    fn a_picture_is_kept_as_a_file_of_the_owners_alone() {
        let dir = tempfile::tempdir().unwrap();
        let picture = keep(dir.path(), PNG).unwrap();
        assert_eq!(picture.media_type, "image/png");
        assert_eq!(picture.bytes, PNG.len() as u64);
        assert_eq!(fs::read(&picture.path).unwrap(), PNG);
        assert_eq!(picture.path.extension().unwrap(), "png");
        let mode = fs::metadata(&picture.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // The next has a file of its own.
        let next = keep(dir.path(), b"\xff\xd8\xff\xe0 a jpeg").unwrap();
        assert_ne!(next.path, picture.path);
        assert_eq!(next.media_type, "image/jpeg");
    }

    #[test]
    fn what_is_not_a_picture_or_is_too_large_is_refused_and_no_file_kept() {
        let dir = tempfile::tempdir().unwrap();
        // What the clipboard calls a picture is not believed: the bytes are.
        let not = keep(dir.path(), b"<svg xmlns=...").unwrap_err();
        assert!(not.contains("not a PNG, JPEG, GIF or WebP"), "{not}");
        let mut large = PNG.to_vec();
        large.resize(MAX_IMAGE as usize + 1, 0);
        let too = keep(dir.path(), &large).unwrap_err();
        assert_eq!(too, "the picture is 10.0 MB; the most is 10 MB");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
