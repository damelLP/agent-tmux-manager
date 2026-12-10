//! Edit a private copy of a seat off the drawing thread. Unparseable edits never replace the real file.

use super::feed::Update;
use super::tmux::{Launch, Tmux};
use atm_core::id::SeatName;
use atm_core::paths::Paths;
use atm_core::seat::{SeatConfig, SeatView};
use std::fs::{self, File, Permissions, TryLockError};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::Duration;

const COMMENT: &str = "# atm chat edit: ";
const RETRY_HEADER_LINES: usize = 2;
const FILE_FLAGS: i32 = libc::O_NOFOLLOW | libc::O_NONBLOCK;

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Unchanged,
    Cancelled,
    Saved,
}

impl Outcome {
    pub fn notice(&self) -> &'static str {
        match self {
            Self::Unchanged => "no change",
            Self::Cancelled => "edit cancelled",
            Self::Saved => "saved for next start",
        }
    }
}

pub fn start(
    paths: Paths,
    socket: PathBuf,
    name: SeatName,
    tmux: Tmux,
    launch: Launch,
    tx: Sender<Update>,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name("seat editor".into())
        .spawn(move || {
            let result = edit(&paths, &socket, &name, &tmux, &launch);
            let _ = tx.send(Update::SeatEdited(name, result));
        })
        .map(drop)
}

fn edit(
    paths: &Paths,
    socket: &Path,
    name: &SeatName,
    tmux: &Tmux,
    launch: &Launch,
) -> Result<Outcome, String> {
    let popup = SeatPopup::new(paths, name, launch)?;
    let real = paths.seat_config(name);
    let mut base = seat_snapshot(&real)
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => format!("no seat for {name}"),
            _ => format!("cannot read seat: {e}"),
        })?
        .text;
    let mut draft = base.clone();
    let mut retry: Option<(String, bool)> = None;
    let title = format!("Edit seat: {name}");
    loop {
        let why = retry.as_ref().map(|(why, _)| why.as_str());
        let Some(edited) = popup.open(tmux, &title, &draft, why)? else {
            return Ok(Outcome::Cancelled);
        };
        // After a conflict an explicit save can acknowledge the new base without editing the text.
        let saved_again = retry.as_ref().is_some_and(|(_, conflict)| *conflict) && edited.saved;
        let edited = edited.text.as_slice();
        let changed = (edited != draft || saved_again).then_some(edited);
        match close(&real, &mut base, changed, || show(socket, name))? {
            Close::Unchanged if retry.is_none() => return Ok(Outcome::Unchanged),
            Close::Unchanged => return Ok(Outcome::Cancelled),
            Close::Saved => return Ok(Outcome::Saved),
            Close::Retry { why, conflict } => {
                draft = edited.to_vec();
                retry = Some((why, conflict));
            }
        }
    }
}

/// Edit a never-installed seat. Even an explicit save of unchanged defaults accepts them.
pub fn new_config(
    paths: &Paths,
    name: &SeatName,
    config: &SeatConfig,
    tmux: &Tmux,
    launch: &Launch,
) -> Result<Option<SeatConfig>, String> {
    let popup = SeatPopup::new(paths, name, launch)?;
    let title = format!("New seat: {name}");
    let mut draft = toml::to_string_pretty(config)
        .map_err(|e| format!("cannot write seat defaults: {e}"))?
        .into_bytes();
    let mut why = None;
    while let Some(edited) = popup.open(tmux, &title, &draft, why.as_deref())? {
        if !edited.saved {
            return Ok(None);
        }
        match parse_config(&edited.text) {
            Ok(cfg) => return Ok(Some(cfg)),
            Err(error) => {
                draft = edited.text;
                why = Some(error);
            }
        }
    }
    Ok(None)
}

struct SeatPopup {
    _lease: Lease,
    _private: tempfile::TempDir,
    copy: PathBuf,
    command: String,
}

struct Edited {
    text: Vec<u8>,
    saved: bool,
}

impl SeatPopup {
    fn new(paths: &Paths, name: &SeatName, launch: &Launch) -> Result<Self, String> {
        let lease = lease(&paths.run().join("chat-seat-edit.lock"))?;
        let private = tempfile::Builder::new()
            .prefix("atm-seat-edit-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .map_err(scratch_error)?;
        let copy = std::path::absolute(private.path().join(format!("{name}.seat.toml")))
            .map_err(scratch_error)?;
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&copy)
            .map_err(scratch_error)?;
        let filename = copy.to_str().ok_or("seat copy path is not UTF-8")?;
        let editor = editor_script(std::env::var("VISUAL").ok(), std::env::var("EDITOR").ok());
        let command = launch.program(
            Path::new("/bin/sh"),
            &["-c", &editor, "seat editor", filename],
        );
        Ok(Self {
            _lease: lease,
            _private: private,
            copy,
            command,
        })
    }

    fn open(
        &self,
        tmux: &Tmux,
        title: &str,
        draft: &[u8],
        why: Option<&str>,
    ) -> Result<Option<Edited>, String> {
        let header = why.map_or_else(Vec::new, comments);
        let before = File::options()
            .write(true)
            .custom_flags(FILE_FLAGS)
            .open(&self.copy)
            .and_then(|mut file| {
                file.set_len(0)?;
                file.write_all(&header)?;
                file.write_all(draft)?;
                file.metadata()
            })
            .map_err(scratch_error)?;
        if !tmux.popup(title, &self.command, None)? {
            return Ok(None);
        }
        let after = snapshot(&self.copy).map_err(scratch_error)?;
        let text = without_comments(&after.text, &header);
        let saved = text != draft
            || before.modified().ok() != after.meta.modified().ok()
            || before.ino() != after.meta.ino();
        Ok(Some(Edited {
            text: text.to_vec(),
            saved,
        }))
    }
}

fn editor_script(visual: Option<String>, editor: Option<String>) -> String {
    match [visual, editor]
        .into_iter()
        .flatten()
        .find(|s| !s.trim().is_empty())
    {
        Some(editor) => format!("{editor} \"$1\""),
        None => {
            "if command -v nvim >/dev/null 2>&1; then exec nvim \"$1\"; else exec vi \"$1\"; fi"
                .into()
        }
    }
}

#[derive(Debug)]
struct Lease(File);

impl Drop for Lease {
    fn drop(&mut self) {
        // A forked child can still hold a copy of the descriptor until it execs.
        let _ = self.0.unlock();
    }
}

// Agents and Profile are separate processes; the lock spans both. It is not used by seat.update.
fn lease(path: &Path) -> Result<Lease, String> {
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(FILE_FLAGS)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("cannot lock seat edit: {e}"))?;
    file.try_lock().map_err(|e| match e {
        TryLockError::WouldBlock => "seat edit already open".into(),
        TryLockError::Error(e) => format!("cannot lock seat edit: {e}"),
    })?;
    Ok(Lease(file))
}

fn scratch_error(e: io::Error) -> String {
    format!("cannot use seat copy: {e}")
}

struct Snapshot {
    text: Vec<u8>,
    meta: fs::Metadata,
}

// Like the daemon, don't follow links in the seat store or open a pipe as a seat file.
fn seat_snapshot(path: &Path) -> io::Result<Snapshot> {
    for dir in path.ancestors().skip(1).take(2) {
        if !fs::symlink_metadata(dir)?.is_dir() {
            return Err(io::Error::other("expected a real directory"));
        }
    }
    snapshot(path)
}

fn snapshot(path: &Path) -> io::Result<Snapshot> {
    let mut file = File::options()
        .read(true)
        .custom_flags(FILE_FLAGS)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    let mut text = Vec::new();
    file.read_to_end(&mut text)?;
    Ok(Snapshot { text, meta })
}

fn replace(path: &Path, text: &[u8], mode: Permissions) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("no seat directory"))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(text)?;
    temp.as_file().set_permissions(mode)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Close {
    Unchanged,
    Retry { why: String, conflict: bool },
    Saved,
}

fn close(
    path: &Path,
    base: &mut Vec<u8>,
    edited: Option<&[u8]>,
    show: impl FnOnce() -> Result<(), String>,
) -> Result<Close, String> {
    let Some(edited) = edited else {
        return Ok(Close::Unchanged);
    };
    if let Err(why) = parse_config(edited) {
        return Ok(Close::Retry {
            why,
            conflict: false,
        });
    }
    let current = seat_snapshot(path).map_err(|e| format!("cannot read seat: {e}"))?;
    // Compare again on every attempt. A subsequent save acknowledges the new base only.
    if current.text != *base {
        *base = current.text;
        return Ok(Close::Retry {
            why:
                "The seat file changed while you were editing. Saving again replaces that version."
                    .into(),
            conflict: true,
        });
    }
    replace(path, edited, current.meta.permissions())
        .map_err(|e| format!("cannot save seat: {e}"))?;
    if let Err(why) = show() {
        let after = seat_snapshot(path).map_err(|e| format!("cannot restore seat: {e}"))?;
        if after.text != edited {
            *base = after.text;
            return Ok(Close::Retry {
                why: format!("{why}\nThe seat file changed again. Saving replaces that version."),
                conflict: true,
            });
        }
        replace(path, &current.text, after.meta.permissions())
            .map_err(|e| format!("cannot restore seat: {e}"))?;
        return Ok(Close::Retry {
            why,
            conflict: false,
        });
    }
    Ok(Close::Saved)
}

fn show(socket: &Path, name: &SeatName) -> Result<(), String> {
    let value = crate::client::call(
        socket,
        "seat.show",
        serde_json::json!({"name": name}),
        Duration::from_secs(10),
    )
    .map_err(|e| e.to_string())?;
    serde_json::from_value::<SeatView>(value)
        .map(drop)
        .map_err(|e| format!("cannot read atmd's seat reply: {e}"))
}

fn parse_config(draft: &[u8]) -> Result<SeatConfig, String> {
    let text = std::str::from_utf8(draft).map_err(|e| e.to_string())?;
    toml::from_str(text).map_err(|e| parse_reason(draft, &e))
}

fn parse_reason(draft: &[u8], error: &toml::de::Error) -> String {
    let message = error.message();
    let Some(before) = error.span().and_then(|span| draft.get(..span.start)) else {
        return message.to_owned();
    };
    let line = before.iter().filter(|&&byte| byte == b'\n').count() + 1 + RETRY_HEADER_LINES;
    format!("line {line}: {message}")
}

fn comments(why: &str) -> Vec<u8> {
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{COMMENT}not saved: {why}\n{COMMENT}Fix and save, or quit unchanged to cancel.\n")
        .into_bytes()
}

fn without_comments<'a>(mut text: &'a [u8], header: &[u8]) -> &'a [u8] {
    // Remove the comments we added, even if the editor deleted some of those lines already.
    for line in header.split_inclusive(|&b| b == b'\n') {
        if let Some(rest) = text.strip_prefix(line) {
            text = rest;
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &[u8] = b"# keep me\nsummary = 'old'\n";
    const EDITED: &[u8] = b"# keep me\nsummary = 'new'\n";
    const OTHER: &[u8] = b"summary = 'other'\nsection = 'Studio'\n";

    fn seat() -> (tempfile::TempDir, PathBuf, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let file = paths.seat_config(&"test-seat".parse().unwrap());
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, OLD).unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o640)).unwrap();
        (dir, file, OLD.to_vec())
    }

    #[test]
    fn unchanged_or_invalid_never_replaces_the_file_or_asks_the_daemon() {
        let (_dir, file, mut base) = seat();
        let no_call = || panic!("asked the daemon for an unsaved draft");
        let ino = fs::metadata(&file).unwrap().ino();
        assert_eq!(
            close(&file, &mut base, None, no_call).unwrap(),
            Close::Unchanged
        );
        for invalid in [
            b"summary = [".as_slice(),
            b"summary = 5",
            b"typo = true",
            b"\xff",
        ] {
            assert!(matches!(
                close(&file, &mut base, Some(invalid), no_call).unwrap(),
                Close::Retry {
                    conflict: false,
                    ..
                }
            ));
            assert_eq!(fs::read(&file).unwrap(), OLD);
            assert_eq!(fs::metadata(&file).unwrap().ino(), ino);
        }
    }

    #[test]
    fn conflict_keeps_the_other_edit_until_a_second_save() {
        let (_dir, file, mut base) = seat();
        fs::write(&file, OTHER).unwrap();
        let conflict = close(&file, &mut base, Some(EDITED), || panic!("no save yet")).unwrap();
        assert!(matches!(conflict, Close::Retry { conflict: true, .. }));
        assert_eq!(fs::read(&file).unwrap(), OTHER);
        assert_eq!(base, OTHER);
        assert_eq!(
            close(&file, &mut base, Some(EDITED), || Ok(())).unwrap(),
            Close::Saved
        );
        assert_eq!(fs::read(&file).unwrap(), EDITED);
    }

    #[test]
    fn daemon_refusal_puts_back_the_old_text_and_save_preserves_permissions() {
        let (_dir, file, mut base) = seat();
        let ino = fs::metadata(&file).unwrap().ino();
        let result = close(&file, &mut base, Some(EDITED), || {
            assert_eq!(fs::read(&file).unwrap(), EDITED);
            assert_ne!(
                fs::metadata(&file).unwrap().ino(),
                ino,
                "replaced, not truncated"
            );
            Err("refused by daemon".into())
        });
        assert_eq!(
            result.unwrap(),
            Close::Retry {
                why: "refused by daemon".into(),
                conflict: false
            }
        );
        assert_eq!(fs::read(&file).unwrap(), OLD);
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o640);
        assert_eq!(
            close(&file, &mut base, Some(EDITED), || Ok(())).unwrap(),
            Close::Saved
        );
        assert_eq!(fs::read(&file).unwrap(), EDITED);
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o640);
    }

    #[test]
    fn a_refusal_does_not_put_back_text_over_a_newer_edit() {
        let (_dir, file, mut base) = seat();
        let retry = close(&file, &mut base, Some(EDITED), || {
            fs::write(&file, OTHER).unwrap();
            Err("refused by daemon".into())
        });
        assert!(matches!(
            retry.unwrap(),
            Close::Retry { conflict: true, .. }
        ));
        assert_eq!(fs::read(&file).unwrap(), OTHER);
        assert_eq!(base, OTHER);
    }

    #[test]
    fn toml_reason_counts_lines_in_the_reopened_copy() {
        let (_dir, path, mut base) = seat();
        let draft = b"# a comment\nsummary = 'new'\ninvalid = true\n";
        let Close::Retry {
            why,
            conflict: false,
        } = close(&path, &mut base, Some(draft), || panic!("invalid edit")).unwrap()
        else {
            panic!("expected a parse error");
        };
        let header = comments(&why);
        let reopened = [&header, draft.as_slice()].concat();
        let text = std::str::from_utf8(&reopened).unwrap();
        assert!(text.starts_with("# atm chat edit: not saved: line 5: unknown field `invalid`"));
        assert_eq!(text.lines().nth(4), Some("invalid = true"));
        assert_eq!(fs::read(&path).unwrap(), OLD);
    }

    #[test]
    fn comments_are_toml_and_only_the_diagnostic_header_is_stripped() {
        let header = comments("first line\nsecond line");
        let draft = b"# atm chat edit: user's own comment\nsummary = 'new'\n";
        let text = [&header, draft.as_slice()].concat();
        let first = b"# atm chat edit: not saved: first line second line\n";
        assert!(text.starts_with(first));
        assert_eq!(
            header.split_inclusive(|&b| b == b'\n').count(),
            RETRY_HEADER_LINES
        );
        assert!(toml::from_str::<SeatConfig>(std::str::from_utf8(&text).unwrap()).is_ok());
        assert_eq!(without_comments(&text, &header), draft);
        assert_eq!(without_comments(&text[first.len()..], &header), draft);
        assert_eq!(without_comments(OLD, &header), OLD);
    }

    #[test]
    fn another_handle_cannot_start_an_edit_until_the_lease_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("edit.lock");
        let first = lease(&lock).unwrap();
        assert_eq!(lease(&lock).unwrap_err(), "seat edit already open");
        drop(first);
        assert!(lease(&lock).is_ok());
    }

    #[test]
    fn dropping_the_lease_releases_it_even_with_a_duplicated_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("edit.lock");
        let first = lease(&lock).unwrap();
        // Stand in for a child that has forked but not yet execed.
        let inherited = first.0.try_clone().unwrap();
        drop(first);
        assert!(lease(&lock).is_ok());
        drop(inherited);
    }

    #[test]
    fn editor_prefers_visual_and_accepts_flags() {
        assert_eq!(
            editor_script(Some("nvim --clean".into()), Some("vi".into())),
            "nvim --clean \"$1\""
        );
        assert_eq!(
            editor_script(Some(" ".into()), Some("vi".into())),
            "vi \"$1\""
        );
        assert!(editor_script(None, None).contains("command -v nvim"));
    }
}
