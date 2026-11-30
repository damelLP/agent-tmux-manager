use super::reader::{open_file, segments, SegmentReader};
use super::{corrupt, io_error, lock, Envelope, EventLogError, OrgSequence, Stream};
use chrono::{DateTime, Utc};
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const SEGMENT_BYTES: u64 = 16 * 1024 * 1024;
const RAW_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);

fn prune_candidates(
    files: &[(PathBuf, SystemTime)],
    now: SystemTime,
    max_age: Duration,
) -> Vec<PathBuf> {
    files
        .iter()
        .filter(|(_, modified)| now.duration_since(*modified).is_ok_and(|age| age > max_age))
        .map(|(path, _)| path.clone())
        .collect()
}

fn segment_path(directory: &Path, seq: u64) -> PathBuf {
    directory.join(format!("{seq:08}.jsonl"))
}

fn create_segment(directory: &Path, seq: u64) -> Result<(File, PathBuf), EventLogError> {
    let path = segment_path(directory, seq);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| io_error(&path, e))?;
    Ok((file, path))
}

// Persist directory entries from the existing ancestor down to the stream.
// Syncing only the stream leaves freshly created parents vulnerable to loss.
fn create_directory(
    directory: &Path,
    sync: &mut impl FnMut(&Path) -> Result<(), EventLogError>,
) -> Result<(), EventLogError> {
    let parent = directory.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        }
    });
    if !directory.is_dir() {
        if let Some(parent) = parent.filter(|parent| *parent != directory) {
            create_directory(parent, sync)?;
        }
        fs::create_dir_all(directory).map_err(|e| io_error(directory, e))?;
    }
    if let Some(parent) = parent {
        sync(parent)?;
    }
    Ok(())
}

pub(super) fn sync_directory(directory: &Path) -> Result<(), EventLogError> {
    File::open(directory)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| io_error(directory, e))
}

fn lock_directory(directory: &Path) -> Result<lock::Lock, EventLogError> {
    let path = directory.join(".lock");
    lock::try_lock(&path)
        .map_err(|e| io_error(&path, e))?
        .ok_or(EventLogError::Locked(path))
}

fn require_directory(path: &Path, allow_missing: bool) -> Result<(), EventLogError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Err(error) if allow_missing && error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(path, error)),
        Ok(_) => Err(io_error(
            path,
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "expected a directory, not a file or symlink",
            ),
        )),
    }
}

/// Declare the first organization event number in a fresh offline state dir.
/// Only an identical, unused reservation can be retried. Shares the ordinary
/// EVENTS writer lock. Blocking, without an internal timeout.
pub fn init_journal(state: &Path, base: u64) -> Result<(), EventLogError> {
    init_journal_with_sync(state, base, sync_directory)
}

fn init_journal_with_sync(
    state: &Path,
    base: u64,
    sync_reservation: impl FnOnce(&Path) -> Result<(), EventLogError>,
) -> Result<(), EventLogError> {
    let invalid = |message: String| {
        io_error(
            state,
            std::io::Error::new(std::io::ErrorKind::InvalidInput, message),
        )
    };
    if OrgSequence::new(base).is_none() {
        return Err(invalid(format!(
            "journal base must be between 1 and {}",
            OrgSequence::MAX
        )));
    }
    if !state.is_absolute() {
        return Err(invalid(
            "state directory must be an existing absolute path".into(),
        ));
    }
    // Check complete path components, not just the last name (which could
    // be hidden by a trailing slash or `.`). Use an operator-controlled path.
    let mut prefix = PathBuf::new();
    for component in state.components() {
        prefix.push(component);
        require_directory(&prefix, false)?;
    }
    let log = state.join("log");
    let directory = Stream::Events.directory(state);
    require_directory(&log, true)?;
    require_directory(&directory, true)?;
    create_directory(&directory, &mut sync_directory)?;
    let _lock = lock_directory(&directory)?;
    let files = segments(&directory)?;
    let path = segment_path(&directory, base);
    let existing = match files.as_slice() {
        [] => None,
        [segment] if segment.path == path => {
            let file = open_file(&path, true)?;
            if file.metadata().map_err(|e| io_error(&path, e))?.len() != 0 {
                return Err(corrupt(
                    &path,
                    0,
                    "journal has records or an incomplete tail; not fresh",
                ));
            }
            Some(file)
        }
        _ => {
            return Err(corrupt(
                &directory,
                0,
                "journal already has a different reservation or multiple segments",
            ))
        }
    };
    super::format::ensure_format(&log)?;
    let file = match existing {
        Some(file) => file,
        None => create_segment(&directory, base)?.0,
    };
    // Never unlink a reservation after a failed sync: retry the exact base.
    file.sync_all().map_err(|e| io_error(&path, e))?;
    sync_reservation(&directory)
}

pub(super) struct Writer {
    _lock: lock::Lock,
    file: File,
    path: PathBuf,
    next: Option<u64>,
    sequence: Option<OrgSequence>,
    stream: Stream,
    directory: PathBuf,
    size: u64,
    max_bytes: u64,
}

impl Writer {
    pub fn open(
        directory: &Path,
        stream: Stream,
        organization: bool,
    ) -> Result<Self, EventLogError> {
        create_directory(directory, &mut sync_directory)?;
        let lock = lock_directory(directory)?;
        super::format::ensure_format(directory.parent().unwrap_or_else(|| Path::new(".")))?;
        let files = segments(directory)?;
        let base = files.first().map_or(1, |segment| segment.first);
        let sequence = if organization {
            Some(OrgSequence::new(base).ok_or_else(|| {
                corrupt(
                    directory,
                    0,
                    format!("invalid organisation journal base {base}"),
                )
            })?)
        } else {
            None
        };
        let following = |last: u64| match sequence {
            Some(sequence) => sequence.expected_next(last),
            None => last.checked_add(1),
        };
        // Snapshot ages before repairing the tail changes the newest mtime.
        let ages = if stream == Stream::Raw {
            files
                .iter()
                .filter_map(|segment| {
                    match fs::metadata(&segment.path).and_then(|m| m.modified()) {
                        Ok(modified) => Some((segment.path.clone(), modified)),
                        Err(error) => {
                            tracing::warn!(path = %segment.path.display(), %error, "Cannot inspect raw segment for pruning");
                            None
                        }
                    }
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let (file, path, next) = if let Some(newest) = files.last() {
            if organization && OrgSequence::new(newest.first).is_none() {
                return Err(corrupt(
                    &newest.path,
                    0,
                    format!("invalid organisation sequence {}", newest.first),
                ));
            }
            let mut reader = SegmentReader::new(newest.clone(), true)?;
            while reader.next_record()?.is_some() {}
            let mut file = open_file(&newest.path, true)?;
            if reader.tail_bytes > 0 {
                file.set_len(reader.valid_bytes)
                    .map_err(|e| io_error(&newest.path, e))?;
                file.sync_data().map_err(|e| io_error(&newest.path, e))?;
                tracing::warn!(?stream, path = %newest.path.display(), line = reader.line,
                    dropped_bytes = reader.tail_bytes, "Dropped incomplete event log tail");
            }
            file.seek(SeekFrom::End(0))
                .map_err(|e| io_error(&newest.path, e))?;
            (
                file,
                newest.path.clone(),
                reader.last.map_or(Some(newest.first), following),
            )
        } else {
            let (file, path) = create_segment(directory, 1)?;
            sync_directory(directory)?;
            (file, path, Some(1))
        };
        let size = file.metadata().map_err(|e| io_error(&path, e))?.len();
        let mut writer = Self {
            _lock: lock,
            file,
            path,
            next,
            sequence,
            stream,
            directory: directory.to_owned(),
            size,
            max_bytes: SEGMENT_BYTES,
        };
        let expired = prune_candidates(&ages, SystemTime::now(), RAW_MAX_AGE);
        writer.prune(&expired);
        Ok(writer)
    }

    pub fn opening(&self) -> (Option<OrgSequence>, Option<u64>) {
        (self.sequence, self.next)
    }

    pub fn append(
        &mut self,
        ts: DateTime<Utc>,
        kind: String,
        body: serde_json::Value,
    ) -> Result<Envelope, EventLogError> {
        let seq = self.next.ok_or(EventLogError::SequenceExhausted)?;
        let envelope = Envelope {
            seq,
            ts,
            kind,
            body,
        };
        let mut bytes = serde_json::to_vec(&envelope)
            .map_err(|e| io_error(&self.path, std::io::Error::other(e)))?;
        bytes.push(b'\n');
        if self.size > 0 && self.size.saturating_add(bytes.len() as u64) > self.max_bytes {
            self.rotate()?;
        }
        let unknown = |source| EventLogError::WriteOutcomeUnknown {
            path: self.path.clone(),
            source,
        };
        // write_all can fail after a partial write; a failed sync can leave a
        // complete record visible to replay. Neither is a known-unwritten error.
        self.file.write_all(&bytes).map_err(unknown)?;
        if self.stream.sync_each_record() {
            self.file.sync_data().map_err(unknown)?;
        }
        self.size = self.size.saturating_add(bytes.len() as u64);
        self.next = match self.sequence {
            Some(sequence) => sequence.expected_next(seq),
            None => seq.checked_add(1),
        };
        Ok(envelope)
    }

    fn prune(&mut self, expired: &[PathBuf]) {
        if self.size > 0 && expired.contains(&self.path) {
            // Never delete the newest nonempty segment without its successor.
            if let Err(error) = self.rotate() {
                tracing::warn!(path = %self.path.display(), %error, "Cannot prepare raw pruning; keeping old segments");
                return;
            }
        }
        for path in expired {
            if *path != self.path {
                if let Err(error) = fs::remove_file(path) {
                    tracing::warn!(path = %path.display(), %error, "Cannot prune raw segment");
                }
            }
        }
        if !expired.is_empty() {
            if let Err(error) = sync_directory(&self.directory) {
                tracing::warn!(path = %self.directory.display(), %error, "Cannot sync raw pruning");
            }
        }
    }

    fn rotate(&mut self) -> Result<(), EventLogError> {
        let next = self.next.ok_or(EventLogError::SequenceExhausted)?;
        // Raw is synced at segment boundaries, never per record. Events have
        // already synced each append; syncing here also covers an empty marker.
        self.file.sync_data().map_err(|e| io_error(&self.path, e))?;
        let (file, path) = create_segment(&self.directory, next)?;
        self.file = file;
        self.path = path;
        self.size = 0;
        // Even if directory sync fails, future writes must use the new highest
        // filename, not put its sequence back in the old segment. Pruning then
        // keeps all old segments; an append caller gets a known-unwritten error.
        sync_directory(&self.directory)
    }

    pub fn close(&self) -> Result<(), EventLogError> {
        if !self.stream.sync_each_record() {
            self.file.sync_data().map_err(|e| io_error(&self.path, e))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_journal_can_retry_an_uncertain_reservation_sync_only_at_the_same_base() {
        let root = tempfile::tempdir().unwrap();
        let directory = Stream::Events.directory(root.path());
        let base = 1_000_000_000;
        let path = segment_path(&directory, base);
        let error = init_journal_with_sync(root.path(), base, |target| {
            assert_eq!(target, directory);
            assert_eq!(fs::read(&path).unwrap(), b"");
            assert!(matches!(
                lock_directory(target),
                Err(EventLogError::Locked(_))
            ));
            Err(io_error(
                target,
                std::io::Error::other("injected reservation sync failure"),
            ))
        })
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("injected reservation sync failure"));
        assert_eq!(fs::read(&path).unwrap(), b"");
        assert!(init_journal(root.path(), base + 1).is_err());
        init_journal(root.path(), base).unwrap();
        assert_eq!(segments(&directory).unwrap().len(), 1);
        assert_eq!(fs::read(&path).unwrap(), b"");
    }

    #[test]
    fn new_directories_sync_their_parents() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let directory = state.join("log/events");
        let mut synced = Vec::new();
        create_directory(&directory, &mut |path| {
            sync_directory(path)?;
            synced.push(path.to_owned());
            Ok(())
        })
        .unwrap();
        assert!(directory.is_dir());
        for path in [root.path().to_owned(), state.clone(), state.join("log")] {
            assert!(
                synced.contains(&path),
                "parent {} was not synced: {synced:?}",
                path.display()
            );
        }
        let error = create_directory(&directory, &mut |path| {
            Err(io_error(
                path,
                std::io::Error::other("injected parent sync failure"),
            ))
        })
        .unwrap_err();
        assert!(error.to_string().contains("parent sync failure"));
    }

    #[test]
    fn pruning_is_strictly_older_than_limit_and_ignores_future_times() {
        let now = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000);
        let limit = Duration::from_secs(14 * 24 * 60 * 60);
        let files = vec![
            (PathBuf::from("old"), now - limit - Duration::from_secs(1)),
            (PathBuf::from("boundary"), now - limit),
            (PathBuf::from("new"), now),
            (PathBuf::from("future"), now + Duration::from_secs(1)),
        ];
        assert_eq!(prune_candidates(&files, now, limit), [PathBuf::from("old")]);
    }

    #[test]
    fn exact_rotation_limit_reopen_and_failed_rotation_keep_records() {
        if super::super::test_support::isolated(
            "eventlog::writer::tests::exact_rotation_limit_reopen_and_failed_rotation_keep_records",
        ) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = Stream::Raw.directory(dir.path());
        let ts = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut writer = Writer::open(&path, Stream::Raw, false).unwrap();
        writer
            .append(ts, "same".into(), serde_json::Value::Null)
            .unwrap();
        let one = writer.file.metadata().unwrap().len();
        writer.max_bytes = one * 2;
        writer
            .append(ts, "same".into(), serde_json::Value::Null)
            .unwrap();
        assert_eq!(segments(&path).unwrap().len(), 1, "rotated at exact limit");
        drop(writer);
        // Direct Writer drop releases the lock synchronously. Reopen exactly once.
        let mut writer = Writer::open(&path, Stream::Raw, false).unwrap();
        writer.max_bytes = one * 2;
        // Existing destination must not be overwritten; failed rotation sync
        // or create must leave the committed old file and next seq intact.
        fs::write(path.join("00000003.jsonl"), "do not overwrite").unwrap();
        assert!(writer
            .append(ts, "same".into(), serde_json::Value::Null)
            .is_err());
        assert_eq!(writer.next, Some(3));
        assert_eq!(
            fs::read_to_string(path.join("00000003.jsonl")).unwrap(),
            "do not overwrite"
        );
        fs::remove_file(path.join("00000003.jsonl")).unwrap();
        writer
            .append(ts, "same".into(), serde_json::Value::Null)
            .unwrap();
        assert_eq!(
            segments(&path)
                .unwrap()
                .iter()
                .map(|s| s.first)
                .collect::<Vec<_>>(),
            [1, 3]
        );
        let rows: Vec<_> = super::super::read_from(dir.path(), Stream::Raw, 1)
            .map(|r| r.unwrap().seq)
            .collect();
        assert_eq!(rows, [2, 3]);
    }

    #[test]
    fn journal_origin_writes_rotates_and_reopens_at_the_expected_number() {
        if super::super::test_support::isolated(
            "eventlog::writer::tests::journal_origin_writes_rotates_and_reopens_at_the_expected_number",
        ) {
            return;
        }
        for base in [1, 1_000_000_000, OrgSequence::MAX - 1] {
            let dir = tempfile::tempdir().unwrap();
            let path = Stream::Events.directory(dir.path());
            if base != 1 {
                fs::create_dir_all(&path).unwrap();
                fs::write(path.join(format!("{base:08}.jsonl")), []).unwrap();
            }
            let ts = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
            let mut writer = Writer::open(&path, Stream::Events, true).unwrap();
            assert_eq!(writer.opening().0.unwrap().expected_next(0), Some(base));
            assert_eq!(writer.opening().1, Some(base));
            let first = writer
                .append(ts, "test".into(), serde_json::Value::Null)
                .unwrap();
            assert_eq!(first.seq, base);
            let old = writer.path.clone();
            let first_bytes = fs::read(&old).unwrap();
            writer.max_bytes = first_bytes.len() as u64;
            assert_eq!(
                writer
                    .append(ts, "test".into(), serde_json::Value::Null)
                    .unwrap()
                    .seq,
                base + 1
            );
            assert_eq!(fs::read(&old).unwrap(), first_bytes);
            let latest = writer.path.clone();
            assert_ne!(old, latest);
            let last_bytes = fs::read(&latest).unwrap();
            drop(writer);
            let mut writer = Writer::open(&path, Stream::Events, true).unwrap();
            assert_eq!(writer.opening().0.unwrap().expected_next(0), Some(base));
            writer.max_bytes = 1;
            let next = writer.append(ts, "test".into(), serde_json::Value::Null);
            if base + 1 == OrgSequence::MAX {
                assert!(matches!(next, Err(EventLogError::SequenceExhausted)));
                assert_eq!(segments(&path).unwrap().len(), 2);
            } else {
                assert_eq!(next.unwrap().seq, base + 2);
                assert_eq!(segments(&path).unwrap().len(), 3);
            }
            assert_eq!(fs::read(&latest).unwrap(), last_bytes);
        }
    }

    #[test]
    fn failed_prune_preparation_keeps_old_records_and_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let ts = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut writer =
            Writer::open(&Stream::Raw.directory(dir.path()), Stream::Raw, false).unwrap();
        writer
            .append(ts, "first".into(), serde_json::Value::Null)
            .unwrap();
        let old = writer.path.clone();
        let real = std::mem::replace(
            &mut writer.file,
            OpenOptions::new().write(true).open("/dev/null").unwrap(),
        );
        writer.prune(std::slice::from_ref(&old));
        assert!(old.exists(), "deleted newest after its sync failed");
        writer.file = real;
        assert_eq!(
            writer
                .append(ts, "second".into(), serde_json::Value::Null)
                .unwrap()
                .seq,
            2
        );
        let rows: Vec<_> = super::super::read_from(dir.path(), Stream::Raw, 0)
            .map(|row| row.unwrap().seq)
            .collect();
        assert_eq!(rows, [1, 2]);
    }

    #[test]
    fn stream_sync_policy_and_write_errors_are_observable() {
        let dir = tempfile::tempdir().unwrap();
        let ts = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        for stream in [Stream::Events, Stream::Raw] {
            let mut writer = Writer::open(&stream.directory(dir.path()), stream, false).unwrap();
            // Real Unix devices: /dev/full fails write; /dev/null accepts write
            // but rejects sync_data. Replace only the low-level I/O boundary.
            writer.file = OpenOptions::new().write(true).open("/dev/full").unwrap();
            let error = writer
                .append(ts, "full".into(), serde_json::Value::Null)
                .unwrap_err();
            assert!(error.to_string().contains("outcome unknown"), "{error}");
            assert!(!matches!(error, EventLogError::Io { .. }));
            assert_eq!(writer.next, Some(1));
            writer.file = OpenOptions::new().write(true).open("/dev/null").unwrap();
            let result = writer.append(ts, "sync".into(), serde_json::Value::Null);
            if stream == Stream::Events {
                let error = result.expect_err("events acknowledged without a successful sync");
                assert!(error.to_string().contains("outcome unknown"), "{error}");
                assert!(!matches!(error, EventLogError::Io { .. }));
                assert_eq!(writer.next, Some(1));
            } else {
                assert_eq!(result.unwrap().seq, 1, "raw attempted per-record sync");
                assert!(writer.close().is_err(), "raw close skipped sync");
            }
        }
    }
}
