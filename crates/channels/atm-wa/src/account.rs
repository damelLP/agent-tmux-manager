use std::{
    fs::File,
    io::{Cursor, Read, Write},
    os::{fd::OwnedFd, unix::fs::MetadataExt},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use image::{
    DynamicImage, ExtendedColorType, ImageDecoder,
    codecs::jpeg::{JpegDecoder, JpegEncoder},
    metadata::Orientation,
};
use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags},
    io::Errno,
};
use tokio::time::{MissedTickBehavior, interval, timeout};
use whatsapp_rust::{ErrorChainExt, PushNameOutcome, TextStatusExpiry, client::Client};

const MAX_CHARS: usize = 500;
const MAX_PICTURE: usize = 5_000_000;
const MAX_PICTURE_SIDE: u32 = 4096;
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
            if let Err(error) = profile.set_profile_picture(jpeg).await {
                if let Some(rejection) = error.server_rejection() {
                    let code = rejection.code;
                    if rejection.text.is_empty() {
                        bail!("WhatsApp refused the profile picture (code {code})");
                    }
                    // Write only the server's reason, escaped onto one result.txt line.
                    bail!(
                        "WhatsApp refused the profile picture (code {code}): {:?}",
                        rejection.text
                    );
                }
                return Err(error).context("WhatsApp could not set the profile picture");
            }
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
            Ok(Action::Picture(normalize_jpeg(&contents)?))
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

fn normalize_jpeg(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut decoder =
        JpegDecoder::new(Cursor::new(bytes)).context("picture is not a readable JPEG")?;
    let (width, height) = decoder.dimensions();
    ensure!(
        width <= MAX_PICTURE_SIDE && height <= MAX_PICTURE_SIDE,
        "picture exceeds {MAX_PICTURE_SIDE} × {MAX_PICTURE_SIDE} pixels"
    );
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image =
        DynamicImage::from_decoder(decoder).context("picture is not a readable JPEG")?;
    image.apply_orientation(orientation);
    let pixels = image.into_rgb8();
    // Rebuild a baseline JFIF from sRGB pixels, without copying metadata.
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 85)
        .encode(
            &pixels,
            pixels.width(),
            pixels.height(),
            ExtendedColorType::Rgb8,
        )
        .context("could not encode profile picture as JPEG")?;
    Ok(jpeg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, Rgb, RgbImage};
    use std::{cell::RefCell, fs, os::unix::fs::symlink};
    use whatsapp_rust::test_support::CallFixture;

    const PROFILE_JPEG: &[u8] = include_bytes!("../tests/fixtures/profile.jpg");

    fn ffmpeg_style_jpeg() -> Vec<u8> {
        // The synthetic fixture starts with a 1x1-density JFIF header. Insert a
        // Lavc comment segment, as ffmpeg does, before the remaining markers.
        assert_eq!(
            &PROFILE_JPEG[2..20],
            b"\xff\xe0\x00\x10JFIF\0\x01\x01\0\0\x01\0\x01\0\0"
        );
        [
            &PROFILE_JPEG[..20],
            b"\xff\xfe\x00\x07Lavc\0",
            &PROFILE_JPEG[20..],
        ]
        .concat()
    }

    fn jpeg_headers(mut jpeg: &[u8]) -> Vec<u8> {
        jpeg = jpeg.strip_prefix(b"\xff\xd8").unwrap();
        let mut markers = Vec::new();
        loop {
            assert_eq!(jpeg[0], 0xff);
            let marker = jpeg[1];
            markers.push(marker);
            if marker == 0xda {
                return markers; // Start of scan, after all headers.
            }
            let length = usize::from(u16::from_be_bytes([jpeg[2], jpeg[3]]));
            assert!(length >= 2);
            jpeg = &jpeg[2 + length..];
        }
    }

    #[test]
    fn normalizes_exif_orientation_before_stripping_app1() {
        let pixels = RgbImage::from_fn(16, 8, |x, _| {
            if x < 8 {
                Rgb([255, 0, 0])
            } else {
                Rgb([0, 0, 255])
            }
        });
        for (orientation, size, red_at, blue_at) in [
            (6, (8, 16), (4, 3), (4, 12)), // Rotate 90° clockwise.
            (2, (16, 8), (12, 4), (3, 4)), // Mirror horizontally.
        ] {
            // Little-endian TIFF with one IFD entry: Orientation (0x0112), SHORT.
            let mut exif = b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
            exif.extend_from_slice(&[orientation, 0, 0, 0, 0, 0, 0, 0]);
            let mut input = Vec::new();
            let mut encoder = JpegEncoder::new(&mut input);
            encoder.set_exif_metadata(exif).unwrap();
            encoder
                .encode(
                    &pixels,
                    pixels.width(),
                    pixels.height(),
                    ExtendedColorType::Rgb8,
                )
                .unwrap();
            assert!(jpeg_headers(&input).contains(&0xe1));

            let normalized = normalize_jpeg(&input).unwrap();
            assert!(!jpeg_headers(&normalized).contains(&0xe1));
            let output = image::load_from_memory_with_format(&normalized, image::ImageFormat::Jpeg)
                .unwrap()
                .into_rgb8();
            assert_eq!(output.dimensions(), size, "orientation {orientation}");
            let red = output.get_pixel(red_at.0, red_at.1);
            let blue = output.get_pixel(blue_at.0, blue_at.1);
            assert!(
                red[0] > 200 && red[2] < 50,
                "orientation {orientation}: {red:?}"
            );
            assert!(
                blue[2] > 200 && blue[0] < 50,
                "orientation {orientation}: {blue:?}"
            );
        }
    }

    #[tokio::test]
    async fn applies_only_named_profile_requests_and_archives_png_with_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::write(path.join("name.txt"), "  A name\n").unwrap();
        fs::write(path.join("about.txt"), "An about line\n").unwrap();
        fs::write(path.join("other.txt"), "ignored").unwrap();
        let jpeg = ffmpeg_style_jpeg();
        assert!(jpeg_headers(&jpeg).contains(&0xfe));
        fs::write(path.join("picture.jpg"), &jpeg).unwrap();
        fs::write(path.join("picture.png"), PNG_SIGNATURE).unwrap();
        let applied = RefCell::new(Vec::new());
        process(path, async |action| {
            applied.borrow_mut().push(action);
            Ok(())
        })
        .await
        .unwrap();
        let applied = applied.into_inner();
        let [
            Action::Name(name),
            Action::About(about),
            Action::Picture(normalized),
        ] = applied.as_slice()
        else {
            panic!("unexpected profile actions");
        };
        assert_eq!(name, "A name");
        assert_eq!(about, "An about line");
        let headers = jpeg_headers(normalized);
        assert!(headers.contains(&0xc0)); // Baseline SOF.
        assert!(
            headers
                .iter()
                .all(|tag| matches!(tag, 0xe0 | 0xc0 | 0xdb | 0xc4 | 0xda))
        );
        assert!(normalized.ends_with(b"\xff\xd9"));
        let decoded =
            image::load_from_memory_with_format(normalized, image::ImageFormat::Jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (4, 5));
        assert_eq!(decoded.color(), image::ColorType::Rgb8);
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
        assert!(results.contains("picture.jpg: error: picture is not a readable JPEG\n"));
    }

    #[tokio::test]
    async fn records_the_server_code_and_reason_for_a_picture_refusal() {
        // Real SDK profile IQ, synthetic server (answers unsupported IQs with 503).
        let fixture = CallFixture::new().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("picture.jpg"), PROFILE_JPEG).unwrap();
        process(dir.path(), async |action| {
            timeout(Duration::from_secs(5), apply(fixture.client(), action)).await?
        })
        .await
        .unwrap();
        let results = fs::read_to_string(dir.path().join("result.txt")).unwrap();
        assert_eq!(results.lines().count(), 1);
        assert!(results.ends_with(
            " picture.jpg: error: WhatsApp refused the profile picture (code 503): \"unsupported fixture IQ\"\n"
        ));
        fixture.shutdown().await.unwrap();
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
