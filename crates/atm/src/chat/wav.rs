//! Take a playable snapshot of a recorder's growing WAV without changing the recorder's file.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use tempfile::NamedTempFile;

pub fn snapshot(path: &Path, dir: &Path) -> io::Result<NamedTempFile> {
    let mut recording = File::open(path)?;
    // Take a fixed-length slice. The recorder can append more audio while we copy it.
    let end = recording.metadata()?.len();
    let mut header = [0; 12];
    recording.read_exact(&mut header)?;
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "not a complete WAV header");
    if &header[..4] != b"RIFF" || &header[8..] != b"WAVE" {
        return Err(invalid());
    }
    let mut at = 12;
    let mut align = None;
    let data = loop {
        if at + 8 > end {
            return Err(invalid());
        }
        recording.seek(SeekFrom::Start(at))?;
        let mut chunk = [0; 8];
        recording.read_exact(&mut chunk)?;
        let [kind @ .., a, b, c, d] = chunk;
        let size = u64::from(u32::from_le_bytes([a, b, c, d]));
        if &kind == b"data" {
            break at + 8;
        }
        if &kind == b"fmt " && size >= 16 && at + 24 <= end {
            let mut format = [0; 16];
            recording.read_exact(&mut format)?;
            align = Some(u64::from(u16::from_le_bytes([format[12], format[13]])));
        }
        // RIFF chunks are padded to even offsets; the padding is not in the size field.
        at += 8 + size + size % 2;
    };
    let align = align.filter(|&n| n != 0).ok_or_else(invalid)?;
    // The data chunk size is only a placeholder until the recorder closes it. Do not include a
    // sample frame that is still being written.
    let audio = (end - data) / align * align;
    if audio == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "no samples yet",
        ));
    }
    let copy_end = data + audio;
    let riff_size = u32::try_from(copy_end - 8 + audio % 2).map_err(|_| invalid())?;
    let audio_size = u32::try_from(audio).map_err(|_| invalid())?;
    let mut out = tempfile::Builder::new()
        .prefix("voice-preview-")
        .suffix(".wav")
        .tempfile_in(dir)?;
    recording.rewind()?;
    if io::copy(&mut recording.take(copy_end), &mut out)? != copy_end {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "recording changed during snapshot",
        ));
    }
    if audio % 2 != 0 {
        out.write_all(&[0])?;
    }
    out.seek(SeekFrom::Start(4))?;
    out.write_all(&riff_size.to_le_bytes())?;
    out.seek(SeekFrom::Start(data - 4))?;
    out.write_all(&audio_size.to_le_bytes())?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn snapshot_repairs_sizes_after_a_padded_chunk_and_omits_an_incomplete_sample() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("growing.wav");
        let mut contents = b"RIFF\0\0\0\0WAVEJUNK\x03\0\0\0abc\0fmt \x10\0\0\0".to_vec();
        contents.extend_from_slice(&[1, 0, 1, 0, 128, 62, 0, 0, 0, 125, 0, 0, 2, 0, 16, 0]);
        contents.extend_from_slice(b"data\0\0\0\0\x01\x02\x03\x04\x05");
        fs::write(&source, &contents).unwrap();
        let out = snapshot(&source, dir.path()).unwrap();
        let clipped = fs::read(out.path()).unwrap();
        let mut want = contents[..contents.len() - 1].to_vec();
        let riff_len = (want.len() as u32 - 8).to_le_bytes();
        want[4..8].copy_from_slice(&riff_len);
        want[52..56].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(clipped, want);
        assert_eq!(fs::read(&source).unwrap(), contents);
        assert_eq!(
            fs::metadata(out.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let path = out.path().to_path_buf();
        drop(out);
        assert!(!path.exists());
    }
}
