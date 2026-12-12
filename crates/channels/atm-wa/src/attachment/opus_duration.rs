use std::{fs::File, os::unix::fs::FileExt};

const HEADER: usize = 27;
const MAX_PAGE: usize = HEADER + 255 + 255 * 255;

/// Best-effort metadata for a single-stream Ogg Opus file with an ordinary
/// one-segment identification header. Inspect only the prefix and one page's
/// worth of tail bytes; don't decode audio or disturb the upload reader.
pub(super) fn seconds(file: &File) -> Option<u32> {
    let mut prefix = [0; HEADER + 1 + 19];
    file.read_exact_at(&mut prefix, 0).ok()?;
    let (head, body) = prefix.split_first_chunk::<HEADER>()?;
    let start = PageHeader::parse(head)?;
    if start.flags != 2 || start.granule != 0 || start.sequence != 0 || start.segments != 1 {
        return None;
    }
    let [
        19..=254,
        b'O',
        b'p',
        b'u',
        b's',
        b'H',
        b'e',
        b'a',
        b'd',
        1,
        1..=255,
        lo,
        hi,
        ..,
    ] = body
    else {
        return None;
    };
    let pre_skip = u64::from(u16::from_le_bytes([*lo, *hi]));

    let len = file.metadata().ok()?.len();
    let tail_len = len.min(MAX_PAGE as u64);
    let mut tail = vec![0; tail_len as usize];
    file.read_exact_at(&mut tail, len - tail_len).ok()?;
    let end = tail
        .windows(4)
        .enumerate()
        .rev()
        .find_map(|(offset, marker)| {
            if marker != b"OggS" {
                return None;
            }
            end_granule(tail.get(offset..)?, start.serial)
        })?;
    // RFC 7845 granules and pre-skip are in 48 kHz samples. Round up so a
    // playable fraction of a second doesn't appear as a zero-length note.
    let samples = end.checked_sub(pre_skip)?;
    u32::try_from(samples.div_ceil(48_000))
        .ok()
        .filter(|&n| n != 0)
}

struct PageHeader {
    flags: u8,
    granule: u64,
    serial: u32,
    sequence: u32,
    segments: u8,
}

impl PageHeader {
    fn parse(bytes: &[u8; HEADER]) -> Option<Self> {
        let [b'O', b'g', b'g', b'S', 0, flags, fields @ .., segments] = *bytes else {
            return None;
        };
        if flags & !7 != 0 {
            return None;
        }
        let (granule, fields) = fields.split_first_chunk::<8>()?;
        let (serial, fields) = fields.split_first_chunk::<4>()?;
        let sequence = fields.first_chunk::<4>()?;
        Some(Self {
            flags,
            granule: u64::from_le_bytes(*granule),
            serial: u32::from_le_bytes(*serial),
            sequence: u32::from_le_bytes(*sequence),
            segments,
        })
    }
}

fn end_granule(page: &[u8], serial: u32) -> Option<u64> {
    let (head, body) = page.split_first_chunk::<HEADER>()?;
    let end = PageHeader::parse(head)?;
    if end.serial != serial || end.sequence == 0 || end.flags & 6 != 4 {
        return None;
    }
    // End-of-stream page must end at EOF and must not leave a partial packet.
    let (lacing, payload) = body.split_at_checked(usize::from(end.segments))?;
    if *lacing.last()? == 255
        || lacing.iter().map(|&n| usize::from(n)).sum::<usize>() != payload.len()
    {
        return None;
    }
    Some(end.granule)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    // Synthetic page fields for metadata tests. No codec decoding or CRC check.
    fn page(flags: u8, granule: u64, serial: u32, sequence: u32, packet: &[u8]) -> Vec<u8> {
        let mut page = b"OggS\0".to_vec();
        page.push(flags);
        page.extend_from_slice(&granule.to_le_bytes());
        page.extend_from_slice(&serial.to_le_bytes());
        page.extend_from_slice(&sequence.to_le_bytes());
        page.extend_from_slice(&[0; 4]);
        page.extend_from_slice(&[1, u8::try_from(packet.len()).unwrap()]);
        page.extend_from_slice(packet);
        page
    }

    #[test]
    fn probes_opus_duration_with_preskip_without_moving_the_file_offset() {
        let preskip: u16 = 312;
        let serial = 7;
        let mut head = b"OpusHead\x01\x01".to_vec();
        head.extend_from_slice(&preskip.to_le_bytes());
        head.extend_from_slice(&[0; 7]);
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&page(2, 0, serial, 0, &head)).unwrap();
        file.write_all(&page(0, 0, serial, 1, b"OpusTags\0\0\0\0\0\0\0\0"))
            .unwrap();
        // Exact two seconds only after subtracting pre-skip; raw granule rounds to three.
        let granule = 2 * 48_000 + u64::from(preskip);
        let end_offset = file.stream_position().unwrap();
        file.write_all(&page(4, granule, serial, 2, &[1, 2]))
            .unwrap();
        file.seek(SeekFrom::Start(1)).unwrap();
        assert_eq!(seconds(&file), Some(2));
        assert_eq!(file.stream_position().unwrap(), 1);
        file.set_len(end_offset).unwrap();
        assert_eq!(seconds(&file), None); // Without EOS, duration is unknown.
        file.write_all_at(&page(4, granule, serial + 1, 2, &[1, 2]), end_offset)
            .unwrap();
        assert_eq!(seconds(&file), None); // The end must belong to the same stream.
    }
}
