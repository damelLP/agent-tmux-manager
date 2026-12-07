//! A dictation job owns the microphone process, the WAV and the transcription command. Nothing here sends a
//! message; the drawing thread receives progress, provisional text, and the final text or error.

use super::{feed::Update, scratch, wav};
use crate::transcribe::Request as DictationRequest;
use atm_core::paths::Paths;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

const NO_CURL: &str = "curl not found (dictation needs it)";
const NO_RECORDER: &str = "no recorder found (pw-record, parecord, arecord)";
const MAX_RECORDING: Duration = Duration::from_secs(5 * 60);
const PREVIEW_INTERVAL: Duration = Duration::from_secs(2);
const CHECK: Duration = Duration::from_millis(30);
const CLOSE_WAV: Duration = Duration::from_secs(2);
const MAX_TEXT: u64 = 1024 * 1024;

const RECORDERS: &[(&str, &[&str])] = &[
    (
        "pw-record",
        &["--rate", "16000", "--channels", "1", "--format", "s16"],
    ),
    (
        "parecord",
        &[
            "--rate=16000",
            "--channels=1",
            "--format=s16le",
            "--file-format=wav",
        ],
    ),
    (
        "arecord",
        &["-t", "wav", "-r", "16000", "-c", "1", "-f", "S16_LE"],
    ),
];

struct Job {
    id: u64,
    /// A message keeps the recording. Closing the channel drops either stage of the job.
    keep: Option<Sender<()>>,
    worker: JoinHandle<()>,
}

#[derive(Default)]
pub struct Jobs(Vec<Job>);

impl Jobs {
    pub fn start(
        &mut self,
        id: u64,
        paths: &Paths,
        path: Option<OsString>,
        updates: Sender<Update>,
    ) -> Result<(), String> {
        // Load once for this recording, including its previews and final pass.
        let request = DictationRequest::load(paths)?;
        self.0.retain(|job| !job.worker.is_finished());
        let (keep, requests) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("dictation".into())
            .spawn(move || {
                let result = scratch::folder().and_then(|dir| {
                    dictate(
                        &request,
                        path.as_deref(),
                        dir,
                        MAX_RECORDING,
                        &requests,
                        |progress| {
                            let update = match progress {
                                Progress::Preview(text) => Update::DictationPreview(id, text),
                                Progress::Finishing => Update::Transcribing(id),
                            };
                            let _ = updates.send(update);
                        },
                    )
                });
                let result = match result {
                    Ok(Some(text)) => Ok(text),
                    Ok(None) => return,
                    Err(why) => Err(why),
                };
                let _ = updates.send(Update::Dictated(id, result));
            })
            .map_err(|e| format!("cannot start dictation: {e}"))?;
        self.0.push(Job {
            id,
            keep: Some(keep),
            worker,
        });
        Ok(())
    }

    pub fn finish(&self, id: u64) {
        if let Some(keep) = self
            .0
            .iter()
            .find(|job| job.id == id)
            .and_then(|job| job.keep.as_ref())
        {
            let _ = keep.send(());
        }
    }

    pub fn cancel(&mut self, id: u64) {
        if let Some(job) = self.0.iter_mut().find(|job| job.id == id) {
            job.keep.take();
        }
    }

    /// Wait on shutdown only, before removing this part's scratch space.
    pub fn clear(&mut self) {
        for job in &mut self.0 {
            job.keep.take();
        }
        for job in self.0.drain(..) {
            let _ = job.worker.join();
        }
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        self.clear();
    }
}

/// A child in its own process group, so Escape also ends e.g. curl underneath the shell.
struct Process {
    child: Child,
    exited: bool,
}

impl Process {
    fn start(command: &mut Command) -> io::Result<Self> {
        command.process_group(0);
        #[cfg(target_os = "linux")]
        let parent = std::process::id();
        // SAFETY: the pre-exec hook uses only async-signal-safe calls (prctl is a Linux syscall)
        // and constructs errors from errno.
        unsafe {
            command.pre_exec(move || {
                // A launcher may ignore or block SIGINT. The recorder must be able to handle it.
                if libc::signal(libc::SIGINT, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(io::Error::last_os_error());
                }
                let mut mask = std::mem::zeroed();
                libc::sigemptyset(&mut mask);
                libc::sigaddset(&mut mask, libc::SIGINT);
                if libc::sigprocmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut()) == -1 {
                    return Err(io::Error::last_os_error());
                }
                #[cfg(target_os = "linux")]
                {
                    // Closing a pane can kill atm without cleanup. Do not leave the direct child
                    // (in particular a recorder with the microphone open) running.
                    if libc::prctl(
                        libc::PR_SET_PDEATHSIG,
                        libc::SIGKILL as libc::c_ulong,
                        0 as libc::c_ulong,
                        0 as libc::c_ulong,
                        0 as libc::c_ulong,
                    ) == -1
                    {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::getppid() as u32 != parent {
                        return Err(io::Error::from_raw_os_error(libc::ESRCH));
                    }
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        Ok(Self {
            child,
            exited: false,
        })
    }

    fn signal(&self, signal: libc::c_int) {
        if !self.exited {
            // SAFETY: we signal only this child's group. Its unreaped PID cannot be reused.
            unsafe { libc::kill(-(self.child.id() as libc::pid_t), signal) };
        }
    }

    fn poll(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        self.exited = status.is_some();
        Ok(status)
    }

    fn interrupt(&mut self) -> io::Result<ExitStatus> {
        self.signal(libc::SIGINT);
        let until = Instant::now() + CLOSE_WAV;
        loop {
            if let Some(status) = self.poll()? {
                return Ok(status);
            }
            if Instant::now() >= until {
                return Err(io::Error::other("did not stop after the interrupt"));
            }
            thread::sleep(CHECK);
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if !self.exited {
            self.signal(libc::SIGKILL);
            let _ = self.child.wait();
        }
    }
}

fn with_path<'a>(cmd: &'a mut Command, path: Option<&OsStr>) -> &'a mut Command {
    if let Some(path) = path {
        cmd.env("PATH", path);
    }
    cmd
}

fn start_recorder(
    wav: &Path,
    path: Option<&OsStr>,
    err: &File,
) -> Result<(&'static str, Process), String> {
    for &(program, args) in RECORDERS {
        let mut cmd = Command::new(program);
        with_path(&mut cmd, path)
            .args(args)
            .arg(wav)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(
                err.try_clone()
                    .map_err(|e| format!("cannot capture recorder errors: {e}"))?,
            );
        match Process::start(&mut cmd) {
            Ok(child) => return Ok((program, child)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot run {program}: {e}")),
        }
    }
    Err(NO_RECORDER.into())
}

struct Preview {
    // Drop the command before unlinking the snapshot it is using.
    pass: Transcription,
    _snapshot: NamedTempFile,
    started: Instant,
}

impl Preview {
    fn start(
        request: &DictationRequest,
        path: Option<&OsStr>,
        recording: &Path,
        dir: &Path,
    ) -> Option<Self> {
        let snapshot = wav::snapshot(recording, dir).ok()?;
        let pass = Transcription::start(request, path, snapshot.path(), dir).ok()?;
        Some(Self {
            pass,
            _snapshot: snapshot,
            started: Instant::now(),
        })
    }
}

struct Previews {
    running: Option<Preview>,
    next_start: Instant,
}

impl Previews {
    fn new(started: Instant) -> Self {
        Self {
            running: None,
            next_start: started + PREVIEW_INTERVAL,
        }
    }

    /// One live upload at a time; a slow one skips intervals rather than queueing work.
    fn tick(&mut self, now: Instant, start: impl FnOnce() -> Option<Preview>) -> Option<String> {
        let text = if let Some(preview) = &mut self.running {
            match preview.pass.poll() {
                Ok(None) => return None,
                result => {
                    self.running = None;
                    result.ok().flatten()
                }
            }
        } else {
            None
        };
        if now >= self.next_start {
            self.running = start();
            self.next_start =
                self.running.as_ref().map_or(now, |pass| pass.started) + PREVIEW_INTERVAL;
        }
        text
    }
}

enum Progress {
    Preview(String),
    Finishing,
}

/// None means the job was cancelled. The WAV is unlinked on every exit.
fn dictate(
    upload: &DictationRequest,
    path: Option<&OsStr>,
    dir: &Path,
    limit: Duration,
    requests: &Receiver<()>,
    progress: impl Fn(Progress),
) -> Result<Option<String>, String> {
    let early = requests.try_recv();
    if early == Err(TryRecvError::Disconnected) {
        return Ok(None);
    }
    let wav = tempfile::Builder::new()
        .prefix("voice-")
        .suffix(".wav")
        .tempfile_in(dir)
        .map_err(|e| format!("cannot keep a recording: {e}"))?;
    let mut err =
        tempfile::tempfile_in(dir).map_err(|e| format!("cannot capture recorder errors: {e}"))?;
    let (program, mut child) = start_recorder(wav.path(), path, &err)?;
    let started = Instant::now();
    let until = started + limit;
    let mut previews = Previews::new(started);
    let mut request = early.map_err(|_| RecvTimeoutError::Timeout);
    let (status, interrupted) = loop {
        if request == Err(RecvTimeoutError::Disconnected) {
            drop(previews);
            let _ = child.interrupt();
            return Ok(None);
        }
        if let Some(status) = child
            .poll()
            .map_err(|e| format!("cannot wait for {program}: {e}"))?
        {
            drop(previews);
            break (status, false);
        }
        let now = Instant::now();
        if request.is_ok() || now >= until {
            drop(previews);
            progress(Progress::Finishing);
            break (
                child.interrupt().map_err(|e| format!("{program}: {e}"))?,
                true,
            );
        }
        if let Some(text) = previews.tick(now, || Preview::start(upload, path, wav.path(), dir)) {
            if Instant::now() < until {
                progress(Progress::Preview(text));
            }
        }
        request = requests.recv_timeout(CHECK.min(until.saturating_duration_since(Instant::now())));
    };
    // Some recorders report a nonzero status for an intentional interrupt even after closing a WAV.
    if !status.success() && !(interrupted && has_wav(wav.path())) {
        return Err(failure(&mut err, program, status));
    }
    if cancelled(requests) {
        return Ok(None);
    }
    if !interrupted {
        progress(Progress::Finishing);
    }
    transcribe(upload, path, wav.path(), dir, requests)
}

fn has_wav(path: &Path) -> bool {
    let mut header = [0; 12];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .is_ok()
        && &header[..4] == b"RIFF"
        && &header[8..] == b"WAVE"
}

fn cancelled(requests: &Receiver<()>) -> bool {
    loop {
        match requests.try_recv() {
            Ok(()) => continue,
            Err(TryRecvError::Disconnected) => return true,
            Err(TryRecvError::Empty) => return false,
        }
    }
}

struct Transcription {
    child: Process,
    out: File,
    err: File,
}

impl Transcription {
    fn start(
        request: &DictationRequest,
        path: Option<&OsStr>,
        wav: &Path,
        dir: &Path,
    ) -> Result<Self, String> {
        let mut curl = request.curl_command();
        let (out, err) = (|| {
            let audio = File::open(wav)?;
            let out = tempfile::tempfile_in(dir)?;
            let err = tempfile::tempfile_in(dir)?;
            with_path(&mut curl, path)
                .stdin(audio)
                .stdout(out.try_clone()?)
                .stderr(err.try_clone()?);
            Ok::<_, io::Error>((out, err))
        })()
        .map_err(|e| format!("cannot prepare dictation upload: {e}"))?;
        let child = Process::start(&mut curl).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                NO_CURL.into()
            } else {
                format!("cannot run curl: {e}")
            }
        })?;
        Ok(Self { child, out, err })
    }

    fn poll(&mut self) -> Result<Option<String>, String> {
        let Some(status) = self
            .child
            .poll()
            .map_err(|e| format!("cannot wait for transcriber: {e}"))?
        else {
            return Ok(None);
        };
        if !status.success() {
            return Err(failure(&mut self.err, "transcriber", status));
        }
        let mut text = String::new();
        self.out
            .rewind()
            .and_then(|()| (&mut self.out).take(MAX_TEXT + 1).read_to_string(&mut text))
            .map_err(|e| format!("cannot read transcript: {e}"))?;
        if text.len() as u64 > MAX_TEXT {
            return Err("transcript is too long".into());
        }
        let text = text.trim();
        if text.is_empty() {
            Err("heard nothing".into())
        } else {
            Ok(Some(text.to_owned()))
        }
    }
}

fn transcribe(
    request: &DictationRequest,
    path: Option<&OsStr>,
    wav: &Path,
    dir: &Path,
    requests: &Receiver<()>,
) -> Result<Option<String>, String> {
    let mut pass = Transcription::start(request, path, wav, dir)?;
    loop {
        if let Some(text) = pass.poll()? {
            return Ok(Some(text));
        }
        if requests.recv_timeout(CHECK) == Err(RecvTimeoutError::Disconnected) {
            return Ok(None);
        }
    }
}

fn failure(err: &mut File, program: &str, status: ExitStatus) -> String {
    let mut tail = Vec::new();
    if let Ok(len) = err.metadata().map(|m| m.len()) {
        let _ = err
            .seek(SeekFrom::Start(len.saturating_sub(4096)))
            .and_then(|_| err.take(4096).read_to_end(&mut tail));
    }
    let output = String::from_utf8_lossy(&tail);
    output
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map_or_else(|| format!("{program} failed: {status}"), str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::tmux::quote;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    struct Fake {
        _home: tempfile::TempDir,
        bin: PathBuf,
        scratch: PathBuf,
    }

    impl Fake {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let bin = home.path().join("bin");
            let scratch = home.path().join("chat scratch");
            fs::create_dir(&bin).unwrap();
            fs::create_dir(&scratch).unwrap();
            Self {
                _home: home,
                bin,
                scratch,
            }
        }

        fn recorder(&self, name: &str) {
            let args = self.bin.join("args");
            let marker = self.bin.join("interrupted");
            let script = format!(
                r#"#!/bin/sh
for file do :; done
marker={marker}
trap 'printf "RIFF\046\000\000\000WAVEfmt \020\000\000\000\001\000\001\000\200\076\000\000\000\175\000\000\002\000\020\000data\002\000\000\000\000\000" > "$file"; : > "$marker"; exit 130' INT
printf '%s\n' "$0" "$@" > {args}
while :; do /bin/sleep 1; done
"#,
                args = quote(args.to_str().unwrap()),
                marker = quote(marker.to_str().unwrap()),
            );
            let exe = self.bin.join(name);
            fs::write(&exe, script).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        }

        fn curl(&self, body: &str) {
            let exe = self.bin.join("curl");
            fs::write(&exe, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        }

        fn start(
            &self,
            request: DictationRequest,
            limit: Duration,
        ) -> (Sender<()>, JoinHandle<Result<Option<String>, String>>) {
            let (keep, requests) = mpsc::channel();
            let (bin, scratch) = (self.bin.clone(), self.scratch.clone());
            let worker = thread::spawn(move || {
                dictate(
                    &request,
                    Some(bin.as_os_str()),
                    &scratch,
                    limit,
                    &requests,
                    |_| {},
                )
            });
            (keep, worker)
        }

        fn wait_for(&self, marker: &str) {
            let until = Instant::now() + Duration::from_secs(4);
            while !self.bin.join(marker).exists() {
                assert!(Instant::now() < until, "the fake did not write {marker}");
                thread::sleep(CHECK);
            }
        }

        fn clean(&self) {
            assert_eq!(self.scratch.read_dir().unwrap().count(), 0);
        }
    }

    fn request(url: &str, fields: &str) -> DictationRequest {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.toml"),
            format!("[transcribe]\nurl = '{url}'\n{fields}"),
        )
        .unwrap();
        DictationRequest::load(&Paths::at(home.path())).unwrap()
    }

    fn local_request() -> DictationRequest {
        request("http://127.0.0.1:8000", "")
    }

    #[test]
    fn preview_cadence_uses_start_times_and_never_overlaps_a_slow_command() {
        let fake = Fake::new();
        let recording = fake.bin.join("growing.wav");
        let mut bytes = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0".to_vec();
        bytes.extend_from_slice(&[1, 0, 1, 0, 128, 62, 0, 0, 0, 125, 0, 0, 2, 0, 16, 0]);
        bytes.extend_from_slice(b"data\0\0\0\0\x01\x02");
        fs::write(&recording, bytes).unwrap();
        let release = fake.bin.join("release");
        let slow = format!(
            "while [ ! -e {} ]; do /bin/sleep .01; done; printf first",
            quote(release.to_str().unwrap()),
        );
        let origin = Instant::now();
        let at = |ms| origin + Duration::from_millis(ms);
        let start = |ms, script: &str| {
            fake.curl(script);
            let mut preview = Preview::start(
                &local_request(),
                Some(fake.bin.as_os_str()),
                &recording,
                &fake.scratch,
            )?;
            preview.started = at(ms);
            Some(preview)
        };
        let mut previews = Previews::new(origin);
        assert!(previews.tick(at(1_999), || panic!("before 2 s")).is_none());
        assert!(previews.tick(at(2_000), || start(2_000, &slow)).is_none());
        let first = previews
            .running
            .as_ref()
            .unwrap()
            ._snapshot
            .path()
            .to_path_buf();
        assert!(previews
            .tick(at(5_000), || panic!("first is still running"))
            .is_none());
        fs::write(release, "").unwrap();

        // Poll for the fixture's real replies, but keep the schedule on given times.
        let until = Instant::now() + Duration::from_secs(4);
        let mut second_started = false;
        loop {
            assert!(Instant::now() < until, "no first reply");
            if let Some(text) = previews.tick(at(5_000), || {
                second_started = true;
                start(5_000, "printf second")
            }) {
                assert_eq!(text, "first");
                break;
            }
            thread::sleep(CHECK);
        }
        assert!(second_started && !first.exists());
        loop {
            assert!(Instant::now() < until, "no second reply");
            if let Some(text) =
                previews.tick(at(6_999), || panic!("less than 2 s since second start"))
            {
                assert_eq!(text, "second");
                break;
            }
            thread::sleep(CHECK);
        }
        fake.clean();
        assert!(previews
            .tick(at(7_000), || start(7_000, "echo failed >&2; exit 1"))
            .is_none());
        assert!(previews.running.is_some());
        while previews.running.is_some() {
            assert!(Instant::now() < until, "failed command did not finish");
            assert!(previews
                .tick(at(7_001), || panic!("no third retry yet"))
                .is_none());
            thread::sleep(CHECK);
        }
        fake.clean();
    }

    #[test]
    fn keep_interrupts_the_first_recorder_and_supplies_audio_on_curl_stdin() {
        let fake = Fake::new();
        for name in ["pw-record", "parecord", "arecord"] {
            fake.recorder(name);
        }
        fake.curl(r#"set -e; [ "$(/usr/bin/wc -c)" -eq 46 ]; printf '  spoken words \n'"#);
        let (keep, worker) = fake.start(local_request(), MAX_RECORDING);
        fake.wait_for("args");
        keep.send(()).unwrap();
        assert_eq!(
            worker.join().unwrap().unwrap().as_deref(),
            Some("spoken words")
        );
        let args = fs::read_to_string(fake.bin.join("args")).unwrap();
        let args: Vec<_> = args.lines().collect();
        assert!(args[0].ends_with("/pw-record"));
        assert_eq!(
            &args[1..7],
            &["--rate", "16000", "--channels", "1", "--format", "s16"]
        );
        assert!(args[7].starts_with(fake.scratch.to_str().unwrap()) && args[7].ends_with(".wav"));
        assert!(fake.bin.join("interrupted").exists());
        fake.clean();
    }

    #[test]
    fn a_recording_at_the_limit_is_kept_without_a_key() {
        let fake = Fake::new();
        fake.recorder("parecord");
        fake.curl("printf automatic");
        let (_keep, worker) = fake.start(local_request(), Duration::from_millis(500));
        assert_eq!(
            worker.join().unwrap().unwrap().as_deref(),
            Some("automatic")
        );
        assert!(fake.bin.join("interrupted").exists());
        let args = fs::read_to_string(fake.bin.join("args")).unwrap();
        assert!(args.lines().next().unwrap().ends_with("/parecord"));
        assert!(args.contains("--rate=16000\n--channels=1\n--format=s16le\n--file-format=wav\n"));
        fake.clean();
    }

    #[test]
    fn dictation_requires_a_recorder() {
        let fake = Fake::new();
        let (_keep, worker) = fake.start(local_request(), MAX_RECORDING);
        assert_eq!(worker.join().unwrap().unwrap_err(), NO_RECORDER);
        fake.clean();
    }

    #[test]
    fn changing_config_toml_changes_the_next_dictation() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let fake = Fake::new();
        fake.recorder("pw-record");
        fake.curl(r#"for last do :; done; printf '%s' "$last""#);
        for host in ["first", "second"] {
            fs::write(&config, format!("[transcribe]\nurl = 'http://{host}'")).unwrap();
            let (keep, worker) = fake.start(
                DictationRequest::load(&Paths::at(dir.path())).unwrap(),
                MAX_RECORDING,
            );
            fake.wait_for("args");
            keep.send(()).unwrap();
            assert_eq!(
                worker.join().unwrap().unwrap(),
                Some(format!("http://{host}/v1/audio/transcriptions"))
            );
            fs::remove_file(fake.bin.join("args")).unwrap();
        }
        fake.clean();
    }

    #[test]
    fn a_missing_curl_has_its_own_fault() {
        let fake = Fake::new();
        fake.recorder("pw-record");
        let (keep, worker) = fake.start(local_request(), MAX_RECORDING);
        fake.wait_for("args");
        keep.send(()).unwrap();
        assert_eq!(worker.join().unwrap().unwrap_err(), NO_CURL);
        fake.clean();
    }

    #[test]
    fn curl_sends_the_wave_and_literal_form_fields_to_a_loopback_server() {
        match Command::new("curl")
            .args(["-q", "--version"])
            .stdout(Stdio::null())
            .status()
        {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            result => assert!(result.expect("start curl").success()),
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let r = request(
            &format!("http://{}", listener.local_addr().unwrap()),
            "model = '@a model \"name\"'\nlanguage = '<en'",
        );
        let audio = b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data\x02\0\0\0\x01\x02";
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, "POST /v1/audio/transcriptions HTTP/1.1\r\n");
            let mut length = None;
            let mut multipart = false;
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                let (key, value) = line.split_once(':').unwrap();
                if key.eq_ignore_ascii_case("Content-Length") {
                    length = Some(value.trim().parse().unwrap());
                }
                if key.eq_ignore_ascii_case("Content-Type") {
                    multipart = value.trim().starts_with("multipart/form-data;");
                }
            }
            assert!(multipart);
            let mut body = vec![0; length.expect("Content-Length")];
            reader.read_exact(&mut body).unwrap();
            assert!(body.windows(audio.len()).any(|bytes| bytes == audio));
            let body = String::from_utf8_lossy(&body);
            for field in [
                "name=\"file\"; filename=\"speech.wav\"\r\nContent-Type: audio/wav",
                "name=\"response_format\"\r\n\r\ntext\r\n",
                "name=\"model\"\r\n\r\n@a model \"name\"\r\n",
                "name=\"language\"\r\n\r\n<en\r\n",
            ] {
                assert!(body.contains(field), "missing multipart field {field:?}");
            }
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 19\r\nConnection: close\r\n\r\n  loopback heard! \n").unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("private.wav");
        fs::write(&wav, audio).unwrap();
        let (_keep, requests) = mpsc::channel();
        assert_eq!(
            transcribe(&r, None, &wav, dir.path(), &requests)
                .unwrap()
                .as_deref(),
            Some("loopback heard!")
        );
        server.join().unwrap();
    }

    #[test]
    fn transcriber_reports_empty_text_or_its_last_error_line() {
        for (script, why) in [
            ("printf '  '", "heard nothing"),
            ("printf 'first\\nreason\\n' >&2; exit 9", "reason"),
        ] {
            let fake = Fake::new();
            fake.recorder("arecord");
            fake.curl(script);
            let (keep, worker) = fake.start(local_request(), MAX_RECORDING);
            fake.wait_for("args");
            keep.send(()).unwrap();
            assert_eq!(worker.join().unwrap().unwrap_err(), why);
            fake.clean();
        }
    }

    #[test]
    fn cancelling_either_stage_discards_the_recording() {
        for transcribing in [false, true] {
            let fake = Fake::new();
            fake.recorder("pw-record");
            let marker = fake.bin.join("transcribing");
            fake.curl(&format!(
                ": > {}; /bin/sleep 10; printf late",
                quote(marker.to_str().unwrap())
            ));
            let (keep, worker) = fake.start(local_request(), MAX_RECORDING);
            fake.wait_for("args");
            if transcribing {
                keep.send(()).unwrap();
                fake.wait_for("transcribing");
            }
            let start = Instant::now();
            drop(keep);
            assert_eq!(worker.join().unwrap().unwrap(), None);
            assert!(start.elapsed() < Duration::from_secs(4));
            assert!(fake.bin.join("interrupted").exists());
            assert_eq!(marker.exists(), transcribing);
            fake.clean();
        }
    }
}
