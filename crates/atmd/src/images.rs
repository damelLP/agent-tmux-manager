//! Import image bytes once, then read archived pictures or expose them to the receiving run.

use crate::{attachments::AttachmentSource, fs_atomic};
use atm_core::id::{AgentId, MessageId};
use atm_core::limits::{MAX_IMAGE, MAX_IMAGE_COUNT, MAX_IMAGE_TOTAL};
use atm_core::message::{image_type, Image, Message};
use atm_core::paths::Paths;
use atm_protocol::SendImage;
use std::collections::HashSet;
use std::ffi::CString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub(crate) struct Imported {
    pub info: Image,
    pub data: Vec<u8>,
}

/// All validation and input I/O happen before the routing gate is taken.
pub(crate) fn read(
    body: &str,
    inputs: &[SendImage],
    source: AttachmentSource<'_>,
) -> Result<Vec<Imported>, String> {
    if inputs.len() > MAX_IMAGE_COUNT {
        return Err(format!(
            "A message can have at most {MAX_IMAGE_COUNT} images"
        ));
    }
    let mut numbers = HashSet::new();
    let mut total = 0;
    let mut images = Vec::with_capacity(inputs.len());
    for SendImage { number, path } in inputs {
        let label = format!("Image #{number}");
        if *number == 0 {
            return Err("Image numbers must be positive".into());
        }
        if !numbers.insert(*number) {
            return Err(format!("{label} is attached more than once"));
        }
        if !body.contains(&format!("[{label}]")) {
            return Err(format!(
                "{label} is attached but has no label in the message"
            ));
        }
        let mut file = source
            .open(Path::new(path), |err| {
                format!("{label} cannot be opened: {err}")
            })
            .map_err(|err| err.to_string())?;
        let len = file
            .metadata()
            .map_err(|err| format!("{label} cannot be read: {err}"))?
            .len();
        let too_big = |len| {
            let limit = MAX_IMAGE / (1024 * 1024);
            let mb = format!("{:.2}", len as f64 / (1024.0 * 1024.0));
            let size = if mb == format!("{limit}.00") {
                format!("{len} bytes")
            } else {
                format!("{} MB", mb.trim_end_matches('0').trim_end_matches('.'))
            };
            format!("{label} is {size}; the limit is {limit} MB")
        };
        if len > MAX_IMAGE {
            return Err(too_big(len));
        }
        // Read from the pinned descriptor, and keep the bound even if the file grows while reading.
        let mut data = Vec::new();
        (&mut file)
            .take(MAX_IMAGE + 1)
            .read_to_end(&mut data)
            .map_err(|err| format!("{label} cannot be read: {err}"))?;
        let bytes = data.len() as u64;
        if bytes > MAX_IMAGE {
            return Err(too_big(
                file.metadata().map_or(bytes, |meta| meta.len().max(bytes)),
            ));
        }
        total += bytes;
        if total > MAX_IMAGE_TOTAL {
            let limit = MAX_IMAGE_TOTAL / (1024 * 1024);
            return Err(format!(
                "The images in a message can be at most {limit} MB in total"
            ));
        }
        let kind =
            image_type(&data).ok_or_else(|| format!("{label} is not a PNG, JPEG, GIF or WebP"))?;
        images.push(Imported {
            info: Image {
                number: *number,
                media_type: kind.into(),
                bytes,
            },
            data,
        });
    }
    Ok(images)
}

/// Classify a local attachment by signature, without following links or opening special files.
/// On send, the daemon independently checks the bytes it copies.
pub fn attachment_is_picture(path: &Path) -> io::Result<bool> {
    let mut header = Vec::new();
    open_attachment(path)?.take(12).read_to_end(&mut header)?;
    Ok(image_type(&header).is_some())
}

pub(crate) fn open_attachment(path: &Path) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(io::Error::other("the path must be absolute"));
    }
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: open_how is the kernel's zero-initialized struct of u64 fields.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_NO_SYMLINKS;
    // SAFETY: path is nul-terminated and how is initialized with the size of the Linux ABI struct.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            libc::AT_FDCWD,
            path.as_ptr(),
            &how,
            std::mem::size_of_val(&how),
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        return Err(if err.raw_os_error() == Some(libc::ELOOP) {
            io::Error::other("the path must not contain symbolic links")
        } else {
            err
        });
    }
    // SAFETY: a successful openat2 owns a fresh descriptor.
    let pinned = unsafe { File::from_raw_fd(fd as i32) };
    if !pinned.metadata()?.is_file() {
        return Err(io::Error::other("the path must name a regular file"));
    }
    // Open the inode checked above, not the original path (which may now name another object).
    File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))
}

fn filename(id: MessageId, image: &Image) -> io::Result<String> {
    let ext = match image.media_type.as_str() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => return Err(io::Error::other("unsupported stored image type")),
    };
    Ok(format!("{id}-{}.{ext}", image.number))
}

pub(crate) fn save(folder: &Path, id: MessageId, images: &[Imported]) -> io::Result<()> {
    for image in images {
        fs_atomic::write_private(&folder.join(filename(id, &image.info)?), &image.data)?;
    }
    Ok(())
}

/// Read the file named by stored metadata. The same regular-file and no-symlink rules apply as on import.
pub(crate) fn load(folder: &Path, id: MessageId, image: &Image) -> io::Result<Vec<u8>> {
    if image.bytes > MAX_IMAGE {
        return Err(io::Error::other("stored picture exceeds the size limit"));
    }
    let path = std::path::absolute(folder.join(filename(id, image)?))?;
    let mut data = Vec::new();
    open_attachment(&path)?
        .take(image.bytes + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 != image.bytes || image_type(&data) != Some(image.media_type.as_str()) {
        return Err(io::Error::other("stored picture differs from its metadata"));
    }
    Ok(data)
}

pub(crate) fn discard(folder: &Path, id: MessageId, images: &[Imported]) {
    for image in images {
        if let Ok(name) = filename(id, &image.info) {
            let _ = fs::remove_file(folder.join(name));
        }
    }
}

/// Add image paths to the delivered text, not the stored body. Only boxed runs need a separate read-only inbox.
pub(crate) fn show(
    paths: &Paths,
    who: &AgentId,
    unboxed: bool,
    message: &Message,
    text: &mut String,
) -> io::Result<()> {
    if message.images.is_empty() {
        return Ok(());
    }
    let archive = paths.message_images();
    let inbox = paths.image_inbox(who);
    let dir = if unboxed {
        std::path::absolute(&archive)?
    } else {
        PathBuf::from(atm_sandbox::BOX_IMAGES)
    };
    for image in &message.images {
        let name = filename(message.id, image)?;
        if !unboxed {
            match fs::hard_link(archive.join(&name), inbox.join(&name)) {
                Ok(()) => (),
                // The same message can be delivered again after a daemon restart or an interrupt.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(error),
            }
        }
        let _ = write!(
            text,
            "\n> [Image #{}: {}/{name}] (open it with your file-reading tool to see it)",
            image.number,
            dir.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
    const BODY: &str = "Look at [Image #1]";

    fn read(body: &str, inputs: &[SendImage]) -> Result<Vec<Imported>, String> {
        super::read(body, inputs, AttachmentSource::default())
    }

    fn input(path: impl AsRef<Path>) -> SendImage {
        SendImage {
            number: 1,
            path: path.as_ref().to_str().unwrap().to_owned(),
        }
    }

    fn refused(input: SendImage) -> String {
        read(BODY, &[input]).err().expect("an invalid image")
    }

    #[test]
    fn kind_is_decided_by_signature_not_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("misleading.jpg");
        for (bytes, kind) in [
            (PNG, "image/png"),
            (&b"\xff\xd8\xff\xe0"[..], "image/jpeg"),
            (b"GIF87a", "image/gif"),
            (b"GIF89a", "image/gif"),
            (b"RIFF\x01\x02\x03\x04WEBP", "image/webp"),
        ] {
            fs::write(&path, bytes).unwrap();
            let images = read(BODY, &[input(&path)]).unwrap();
            assert_eq!(images[0].data, bytes);
            assert_eq!(
                images[0].info,
                Image {
                    number: 1,
                    media_type: kind.into(),
                    bytes: bytes.len() as u64,
                }
            );
        }
        for bytes in [&b"not an image"[..], b"RIFF\0\0\0\0WAVE", b"\x89PNG"] {
            fs::write(&path, bytes).unwrap();
            assert!(refused(input(&path)).contains("is not a PNG"));
        }
    }

    #[test]
    fn accepts_at_most_ten_mb_per_file_and_twenty_per_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large");
        fs::write(&path, PNG).unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_len(MAX_IMAGE).unwrap();
        assert_eq!(
            read(BODY, &[input(&path)]).unwrap()[0].info.bytes,
            MAX_IMAGE
        );
        let inputs: Vec<_> = (1..=3)
            .map(|number| SendImage {
                number,
                ..input(&path)
            })
            .collect();
        let body = "[Image #1][Image #2][Image #3]";
        assert_eq!(read(body, &inputs[..2]).unwrap().len(), 2);
        assert!(read(body, &inputs).err().unwrap().contains("20 MB"));
        file.set_len(MAX_IMAGE + 1).unwrap();
        assert!(refused(input(&path)).contains("the limit is 10 MB"));
    }

    #[test]
    fn accepts_the_picture_count_limit_and_refuses_one_more() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source");
        fs::write(&path, PNG).unwrap();
        let inputs: Vec<_> = (1..=MAX_IMAGE_COUNT as u32 + 1)
            .map(|number| SendImage {
                number,
                ..input(&path)
            })
            .collect();
        let body: String = inputs
            .iter()
            .map(|image| format!("[Image #{}]", image.number))
            .collect();
        assert_eq!(
            read(&body, &inputs[..MAX_IMAGE_COUNT]).unwrap().len(),
            MAX_IMAGE_COUNT
        );
        assert_eq!(
            read(&body, &inputs).err().unwrap(),
            format!("A message can have at most {MAX_IMAGE_COUNT} images")
        );
    }

    #[test]
    fn refuses_missing_relative_non_regular_and_linked_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source");
        fs::write(&path, PNG).unwrap();
        let link = dir.path().join("link");
        symlink(&path, &link).unwrap();
        let parent_link = dir.path().join("alias");
        symlink(dir.path(), &parent_link).unwrap();
        let fifo = dir.path().join("pipe");
        assert!(Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        for path in [link, parent_link.join("source"), "/proc/self/exe".into()] {
            assert!(refused(input(path)).contains("must not contain symbolic links"));
        }
        for path in [dir.path(), &fifo, Path::new("/dev/null")] {
            assert!(refused(input(path)).contains("must name a regular file"));
        }
        assert!(refused(input(dir.path().join("missing"))).contains("cannot be opened"));
        assert!(refused(input("source")).contains("the path must be absolute"));
    }

    #[test]
    fn each_image_needs_a_unique_positive_number_and_label() {
        let dir = tempfile::tempdir().unwrap();
        let input = input(dir.path().join("source"));
        fs::write(&input.path, PNG).unwrap();
        assert!(read(BODY, &[input.clone(), input.clone()])
            .err()
            .unwrap()
            .contains("more than once"));
        assert!(read("Look", std::slice::from_ref(&input))
            .err()
            .unwrap()
            .contains("no label"));
        assert!(refused(SendImage { number: 0, ..input }).contains("must be positive"));
    }
}
