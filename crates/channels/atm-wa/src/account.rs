use std::{
    fs::File,
    io::{Read, Write},
    os::{fd::OwnedFd, unix::fs::MetadataExt},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags},
    io::Errno,
};
use tokio::time::{MissedTickBehavior, interval, timeout};
use whatsapp_rust::{PushNameOutcome, TextStatusExpiry, client::Client};
use zune_jpeg::{
    JpegDecoder,
    zune_core::{bytestream::ZCursor, options::DecoderOptions},
};

const MAX_CHARS: usize = 500;
const MAX_PICTURE: usize = 5_000_000;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[derive(Clone, Copy)]
enum Kind {
    Name,
    About,
    Jpeg,
    Png,
}

const INPUTS: [(&str, Kind); 4] = [
    ("name.txt", Kind::Name),
    ("about.txt", Kind::About),
    ("picture.jpg", Kind::Jpeg),
    ("picture.png", Kind::Png),
];

#[derive(Debug, PartialEq)]
enum Action {
    Name(String),
    About(String),
    Picture(Vec<u8>),
}

pub async fn watch(dir: Option<&Path>, client: &Client, verify_account: impl Fn() -> Result<()>) {
    let Some(dir) = dir else {
        return std::future::pending().await;
    };
    let mut poll = interval(Duration::from_secs(3));
    poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut warned = false;
    loop {
        poll.tick().await;
        // Leave pending files untouched during normal WhatsApp reconnects.
        if !client.is_session_ready() {
            continue;
        }
        match process(dir, async |action| {
            verify_account()?;
            timeout(Duration::from_secs(20), apply(client, action))
                .await
                .context("WhatsApp profile update timed out")?
        })
        .await
        {
            Ok(()) => warned = false,
            Err(error) if !warned => {
                eprintln!("atm-wa: could not process WhatsApp account directory: {error:#}");
                warned = true;
            }
            Err(_) => (),
        }
    }
}

async fn apply(client: &Client, action: Action) -> Result<()> {
    let profile = client.profile();
    match action {
        Action::Name(name) => match profile.set_push_name(&name).await {
            Ok(PushNameOutcome::Synced) => (),
            Ok(_) => bail!("display name sent but cross-device sync was not confirmed"),
            Err(_) => bail!("WhatsApp could not set the display name"),
        },
        Action::About(text) => {
            profile
                .set_text_status(&text, None, TextStatusExpiry::Never)
                .await
                .map_err(|_| anyhow::anyhow!("WhatsApp could not set About text"))?;
        }
        Action::Picture(jpeg) => {
            profile
                .set_profile_picture(jpeg)
                .await
                .map_err(|_| anyhow::anyhow!("WhatsApp could not set the profile picture"))?;
        }
    }
    Ok(())
}

async fn process(dir: &Path, apply: impl AsyncFn(Action) -> Result<()>) -> Result<()> {
    let dir = open_dir(dir).context("open account_dir (real directories only)")?;
    let mut pending = Vec::new();
    for (name, kind) in INPUTS {
        match fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) != FileType::Directory => {
                pending.push((name, kind))
            }
            Ok(_) | Err(Errno::NOENT) => (),
            Err(error) => return Err(error).context("check account input"),
        }
    }
    if pending.is_empty() {
        return Ok(());
    }
    let done = open_done(&dir)?;
    let mut results = open_results(&dir)?;
    for (name, kind) in pending {
        let Some(stage) = claim(&dir, name)? else {
            continue;
        };
        let outcome = match open_input(&dir, &stage) {
            Ok(file) => match tokio::task::spawn_blocking(move || decode(file, kind)).await {
                Ok(Ok(action)) => apply(action).await,
                Ok(Err(error)) => Err(error),
                Err(_) => Err(anyhow::anyhow!("could not decode profile input")),
            },
            Err(error) => Err(error),
        };
        let archive = archive(&dir, &done, &stage, name);
        let status = match (outcome, archive) {
            (Ok(()), Ok(())) => "ok".to_owned(),
            (Err(error), Ok(())) => format!("error: {error}"),
            (Ok(()), Err(_)) => format!("error: applied but could not archive {stage}"),
            (Err(error), Err(_)) => format!("error: {error}; could not archive {stage}"),
        };
        writeln!(results, "{} {name}: {status}", jiff::Timestamp::now())
            .context("write result.txt")?;
        results.sync_data().context("save result.txt")?;
    }
    Ok(())
}

// Open each component without following symlinks. All subsequent operations
// use these directory handles and literal file names, not a path the writer
// can redirect outside the profile directory.
fn open_dir(path: &Path) -> Result<OwnedFd> {
    ensure!(path.is_absolute(), "account_dir must be absolute");
    let mut dir = fs::open("/", DIR_FLAGS, Mode::empty())?;
    for component in path.components().skip(1) {
        dir = fs::openat(&dir, component.as_os_str(), DIR_FLAGS, Mode::empty())?;
    }
    Ok(dir)
}

fn open_done(dir: &OwnedFd) -> Result<OwnedFd> {
    match fs::mkdirat(dir, "done", Mode::RUSR | Mode::WUSR | Mode::XUSR) {
        Ok(()) | Err(Errno::EXIST) => (),
        Err(error) => return Err(error).context("create account done directory"),
    }
    fs::openat(dir, "done", DIR_FLAGS, Mode::empty()).context("open account done directory")
}

fn open_results(dir: &OwnedFd) -> Result<File> {
    let result = fs::openat(
        dir,
        "result.txt",
        OFlags::WRONLY
            | OFlags::APPEND
            | OFlags::CREATE
            | OFlags::CLOEXEC
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )
    .context("open result.txt")?;
    let file = File::from(result);
    ensure_regular(&file)?;
    Ok(file)
}

fn open_input(dir: &OwnedFd, name: &str) -> Result<File> {
    let fd = fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .context("input must be a regular file, not a symlink")?;
    let file = File::from(fd);
    ensure_regular(&file)?;
    Ok(file)
}

fn ensure_regular(file: &File) -> Result<()> {
    let metadata = file.metadata().context("inspect profile file")?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "expected a regular file without hard links"
    );
    Ok(())
}

fn stamped(name: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let time = jiff::Timestamp::now().as_millisecond();
    let sequence = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{time}-{sequence}-{name}")
}

fn claim(dir: &OwnedFd, name: &str) -> Result<Option<String>> {
    // A new request can arrive under the original name while the claimed
    // request is being applied. Never archive it in place of the old one.
    loop {
        let stage = format!(".atm-wa-{}", stamped(name));
        match fs::renameat_with(dir, name, dir, stage.as_str(), RenameFlags::NOREPLACE) {
            Ok(()) => return Ok(Some(stage)),
            Err(Errno::EXIST) => (),
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error).context("claim profile input file"),
        }
    }
}

fn archive(dir: &OwnedFd, done: &OwnedFd, stage: &str, name: &str) -> Result<()> {
    loop {
        let destination = stamped(name);
        match fs::renameat_with(
            dir,
            stage,
            done,
            destination.as_str(),
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => return Ok(()),
            Err(Errno::EXIST) => (),
            Err(error) => return Err(error).context("archive profile input file"),
        }
    }
}

fn read_prefix(file: File, limit: usize) -> Result<Vec<u8>> {
    let mut contents = Vec::new();
    file.take((limit + 1) as u64)
        .read_to_end(&mut contents)
        .context("read profile input")?;
    Ok(contents)
}

fn decode(file: File, kind: Kind) -> Result<Action> {
    match kind {
        Kind::Png => bail!("use JPEG"),
        Kind::Jpeg => {
            let contents = read_prefix(file, MAX_PICTURE)?;
            ensure!(!contents.starts_with(PNG_SIGNATURE), "use JPEG");
            ensure!(contents.len() <= MAX_PICTURE, "picture exceeds 5 MB");
            validate_jpeg(&contents)?;
            Ok(Action::Picture(contents))
        }
        Kind::Name | Kind::About => {
            let limit = MAX_CHARS * 4 + 2; // UTF-8 plus an optional CRLF
            let contents = read_prefix(file, limit)?;
            ensure!(contents.len() <= limit, "text exceeds 500 characters");
            let contents = std::str::from_utf8(&contents)
                .context("text must be UTF-8")?
                .trim();
            ensure!(!contents.is_empty(), "profile text is empty");
            ensure!(
                contents.chars().count() <= MAX_CHARS,
                "text exceeds 500 characters"
            );
            Ok(match kind {
                Kind::Name => Action::Name(contents.to_owned()),
                _ => Action::About(contents.to_owned()),
            })
        }
    }
}

fn validate_jpeg(bytes: &[u8]) -> Result<()> {
    let options = DecoderOptions::default()
        .set_max_width(4096)
        .set_max_height(4096)
        .set_strict_mode(true);
    JpegDecoder::new_with_options(ZCursor::new(bytes), options)
        .decode()
        .map_err(|_| anyhow::anyhow!("invalid JPEG or image exceeds 4096 × 4096 pixels"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, fs, os::unix::fs::symlink};

    #[tokio::test]
    async fn applies_only_named_profile_requests_and_archives_png_with_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::write(path.join("name.txt"), "  A name\n").unwrap();
        fs::write(path.join("about.txt"), "An about line\n").unwrap();
        fs::write(path.join("other.txt"), "ignored").unwrap();
        let jpeg = include_bytes!("../tests/fixtures/profile.jpg");
        fs::write(path.join("picture.jpg"), jpeg).unwrap();
        fs::write(path.join("picture.png"), PNG_SIGNATURE).unwrap();
        let applied = RefCell::new(Vec::new());
        process(path, async |action| {
            applied.borrow_mut().push(action);
            Ok(())
        })
        .await
        .unwrap();
        let applied = applied.into_inner();
        assert_eq!(
            applied,
            [
                Action::Name("A name".into()),
                Action::About("An about line".into()),
                Action::Picture(jpeg.to_vec())
            ]
        );
        let archives: Vec<_> = fs::read_dir(path.join("done"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(archives.len(), 4);
        for (name, _) in INPUTS {
            assert!(!path.join(name).exists());
            assert!(
                archives
                    .iter()
                    .any(|file| file.ends_with(&format!("-{name}"))
                        && file.starts_with(|ch: char| ch.is_ascii_digit()))
            );
        }
        assert_eq!(
            fs::read_to_string(path.join("other.txt")).unwrap(),
            "ignored"
        );
        let results = fs::read_to_string(path.join("result.txt")).unwrap();
        assert_eq!(results.lines().count(), 4);
        for name in ["name.txt", "about.txt", "picture.jpg"] {
            assert!(results.contains(&format!(" {name}: ok\n")));
        }
        assert!(results.contains(" picture.png: error: use JPEG\n"));
        process(path, async |_| panic!("processed a request twice"))
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(path.join("result.txt")).unwrap(),
            results
        );
    }

    #[tokio::test]
    async fn records_rejections_and_profile_errors_without_retrying_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::write(path.join("name.txt"), "é".repeat(501)).unwrap();
        fs::write(path.join("about.txt"), "About").unwrap();
        File::create(path.join("picture.jpg"))
            .unwrap()
            .set_len(MAX_PICTURE as u64 + 1)
            .unwrap();
        process(path, async |action| {
            assert_eq!(action, Action::About("About".into()));
            bail!("test: WhatsApp denied update")
        })
        .await
        .unwrap();
        let results = fs::read_to_string(path.join("result.txt")).unwrap();
        assert_eq!(results.lines().count(), 3);
        assert!(results.contains("name.txt: error: text exceeds 500 characters\n"));
        assert!(results.contains("about.txt: error: test: WhatsApp denied update\n"));
        assert!(results.contains("picture.jpg: error: picture exceeds 5 MB\n"));
        assert_eq!(fs::read_dir(path.join("done")).unwrap().count(), 3);
    }

    #[tokio::test]
    async fn detects_a_png_disguised_as_jpeg_and_rejects_invalid_jpegs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        for input in [PNG_SIGNATURE, b"not an image"] {
            fs::write(path.join("picture.jpg"), input).unwrap();
            process(path, async |_| panic!("passed invalid JPEG to WhatsApp"))
                .await
                .unwrap();
        }
        let results = fs::read_to_string(path.join("result.txt")).unwrap();
        assert!(results.contains("picture.jpg: error: use JPEG\n"));
        assert!(results.contains("picture.jpg: error: invalid JPEG"));
    }

    #[tokio::test]
    async fn a_replacement_written_during_apply_remains_a_separate_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let name = path.join("name.txt");
        fs::write(&name, "First").unwrap();
        process(path, async |action| {
            assert_eq!(action, Action::Name("First".into()));
            fs::write(&name, "Second")?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&name).unwrap(), "Second");
        process(path, async |action| {
            assert_eq!(action, Action::Name("Second".into()));
            Ok(())
        })
        .await
        .unwrap();
        assert!(!name.exists());
        assert_eq!(fs::read_dir(path.join("done")).unwrap().count(), 2);
        assert_eq!(
            fs::read_to_string(path.join("result.txt"))
                .unwrap()
                .lines()
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn does_not_follow_input_links_or_redirect_results_and_archives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile");
        fs::create_dir(&path).unwrap();
        let outside = dir.path().join("outside.txt");
        fs::write(&outside, "untouched").unwrap();
        symlink(&outside, path.join("name.txt")).unwrap();
        fs::hard_link(&outside, path.join("about.txt")).unwrap();
        process(&path, async |_| panic!("used a linked file as a request"))
            .await
            .unwrap();
        let result = path.join("result.txt");
        let contents = fs::read_to_string(&result).unwrap();
        assert!(contents.contains("name.txt: error: input must be a regular file, not a symlink"));
        assert!(contents.contains("about.txt: error: expected a regular file without hard links"));
        fs::remove_file(&result).unwrap();
        symlink(&outside, &result).unwrap();
        fs::write(path.join("name.txt"), "test").unwrap();
        assert!(
            process(&path, async |_| panic!("unsafe result sink"))
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "untouched");
        assert!(path.join("name.txt").exists());

        fs::remove_file(result).unwrap();
        fs::remove_dir_all(path.join("done")).unwrap();
        symlink(dir.path(), path.join("done")).unwrap();
        assert!(
            process(&path, async |_| panic!("unsafe archive directory"))
                .await
                .is_err()
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
