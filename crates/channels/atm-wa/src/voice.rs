use std::{
    env,
    ffi::OsString,
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use tokio::{io::AsyncWriteExt, process::Command};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscribeConfig {
    url: String,
    language: Option<String>,
    model: Option<String>,
}

impl TranscribeConfig {
    pub fn load_atm() -> Option<Self> {
        let path = shared_config_path();
        let reason = match Self::load(&path) {
            Ok(Some(config)) => return Some(config),
            Ok(None) => "no [transcribe] table".to_owned(),
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                "ATM config file is missing".to_owned()
            }
            Err(error) => format!("{error:#}"),
        };
        eprintln!(
            "atm-wa: voice notes off: {} ({path:?})",
            reason.lines().next().unwrap_or_default()
        );
        None
    }

    pub fn load(path: &Path) -> Result<Option<Self>> {
        let text = fs::read_to_string(path).context("read ATM config")?;
        Self::parse(&text)
    }

    fn parse(text: &str) -> Result<Option<Self>> {
        let mut settings: toml::Table = toml::from_str(text).context("invalid ATM TOML config")?;
        let Some(table) = settings.remove("transcribe") else {
            return Ok(None);
        };
        ensure!(table.is_table(), "[transcribe] must be a table with a url");
        let config: Self = table.try_into().context("invalid [transcribe] settings")?;
        validate_service_url("transcribe", &config.url)?;
        for (key, value) in [("language", &config.language), ("model", &config.model)] {
            ensure!(
                value.as_ref().is_none_or(
                    |value| !value.trim().is_empty() && !value.chars().any(char::is_control)
                ),
                "[transcribe].{key} must be a nonempty string without control characters"
            );
        }
        Ok(Some(config))
    }
}

pub fn shared_config_path() -> PathBuf {
    atm_config_path(
        env::var_os("ATM_CORE_HOME"),
        env::var_os("HOME"),
        env::var_os("XDG_CONFIG_HOME"),
    )
}

// Match ATM's Paths::resolve and Paths::config without linking atm-core.
fn atm_config_path(
    atm_core_home: Option<OsString>,
    home: Option<OsString>,
    xdg_config_home: Option<OsString>,
) -> PathBuf {
    if let Some(root) = atm_core_home.filter(|root| !root.is_empty()) {
        return PathBuf::from(root).join("config.toml");
    }
    let home = PathBuf::from(home.unwrap_or_default());
    let config_home = xdg_config_home
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let preferred = config_home.join("atm-core/config.toml");
    let state = home.join(".local/state/atm-core/config.toml");
    if preferred != state && matches!(preferred.try_exists(), Ok(false)) && state.exists() {
        return state;
    }
    preferred
}

// Keep URL acceptance in sync with ATM chat's endpoint/valid_authority checks.
pub fn validate_service_url(table: &str, url: &str) -> Result<()> {
    let (_, address) = url
        .split_once("://")
        .filter(|(scheme, _)| {
            scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
        })
        .with_context(|| format!("[{table}].url must start with http:// or https://"))?;
    ensure!(
        !url.chars().any(|ch| ch.is_whitespace() || ch.is_control()),
        "[{table}].url must not contain whitespace or control characters"
    );
    let authority = address.split('/').next().unwrap_or_default();
    ensure!(
        !authority.contains('@') && !address.contains(['?', '#']),
        "[{table}].url must not have credentials, a query or a fragment"
    );
    ensure!(
        valid_authority(authority),
        "[{table}].url needs a host and an optional valid port"
    );
    Ok(())
}

fn valid_authority(authority: &str) -> bool {
    let valid_port =
        |port: &str| port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok();
    if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((host, tail)) = bracketed.split_once(']') else {
            return false;
        };
        let ip = host.split('%').next().unwrap_or_default();
        return ip.parse::<std::net::Ipv6Addr>().is_ok()
            && (tail.is_empty() || tail.strip_prefix(':').is_some_and(valid_port));
    }
    let (host, port) = authority
        .split_once(':')
        .map_or((authority, None), |(host, port)| (host, Some(port)));
    !host.is_empty() && !host.contains(['[', ']', '\\']) && port.is_none_or(valid_port)
}

pub fn request(config: &TranscribeConfig) -> Command {
    multipart_request(config, "file=@-;filename=voice.ogg")
}

fn call_request(config: &TranscribeConfig) -> Command {
    multipart_request(config, "file=@-;filename=voice.wav")
}

pub fn curl() -> Command {
    let mut command = Command::new("curl");
    command.args([
        "-q",
        "-sS",
        "--fail",
        "--proto",
        "=http,https",
        "--globoff",
        "--noproxy",
        "*",
    ]);
    command
}

fn multipart_request(config: &TranscribeConfig, audio_part: &str) -> Command {
    let mut command = curl();
    command.args(["-F", audio_part, "--form-string", "response_format=text"]);
    if let Some(language) = &config.language {
        command
            .arg("--form-string")
            .arg(format!("language={language}"));
    }
    if let Some(model) = &config.model {
        command.arg("--form-string").arg(format!("model={model}"));
    }
    command.arg("--").arg(format!(
        "{}/v1/audio/transcriptions",
        config.url.trim_end_matches('/')
    ));
    command
}

pub async fn relay(
    seconds: u32,
    command: Command,
    download: impl Future<Output = Result<Vec<u8>>>,
) -> String {
    let duration = format!("{}:{:02}", seconds / 60, seconds % 60);
    let result = async {
        let audio = download.await.context("download WhatsApp voice note")?;
        let text = transcribe(command, &audio).await?;
        ensure!(!text.is_empty(), "empty transcript");
        Ok(text)
    }
    .await;
    match result {
        Ok(text) => format!("[voice note {duration}] {text}"),
        Err(error) => {
            eprintln!("atm-wa: could not transcribe WhatsApp voice note: {error:#}");
            format!("[voice note {duration}, could not transcribe]")
        }
    }
}

pub async fn transcribe_call(config: Option<&TranscribeConfig>, wav: &[u8]) -> Result<String> {
    let config = config.context("no valid [transcribe] in ATM's config.toml")?;
    tokio::time::timeout(
        Duration::from_secs(30),
        transcribe(call_request(config), wav),
    )
    .await
    .context("call transcription timed out")?
}

async fn transcribe(mut command: Command, audio: &[u8]) -> Result<String> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("start transcribe command")?;
    let mut stdin = child
        .stdin
        .take()
        .context("missing transcribe stdin pipe")?;
    // Drain output while writing audio in case the command fills a pipe before reading.
    let (written, output) = tokio::join!(
        async move { stdin.write_all(audio).await },
        child.wait_with_output(),
    );
    let output = output.context("wait for transcribe command")?;
    if let Some(line) = String::from_utf8_lossy(&output.stderr).lines().next() {
        eprintln!("atm-wa: transcribe stderr: {line}");
    }
    ensure!(
        output.status.success(),
        "transcribe command failed ({})",
        output.status
    );
    written.context("write audio to transcribe command")?;
    let text = str::from_utf8(&output.stdout)
        .context("transcript was not UTF-8")?
        .trim();
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_atm_override_xdg_and_legacy_paths_like_atm_chat() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let home = || Some(root.as_os_str().to_owned());
        let legacy = root.join(".local/state/atm-core/config.toml");
        let default = root.join(".config/atm-core/config.toml");
        let xdg = root.join("settings");
        let xdg_file = xdg.join("atm-core/config.toml");
        let override_root = root.join("isolated");
        let override_arg = || Some(override_root.clone().into_os_string());
        let xdg_arg = || Some(xdg.clone().into_os_string());
        assert_eq!(atm_config_path(None, home(), None), default);
        assert_eq!(atm_config_path(None, home(), xdg_arg()), xdg_file);
        assert!(TranscribeConfig::load(&default).is_err());

        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, "[transcribe]\nurl = 'http://whisper.example'").unwrap();
        assert_eq!(atm_config_path(None, home(), None), legacy);
        assert_eq!(atm_config_path(None, home(), xdg_arg()), legacy);
        assert_eq!(
            atm_config_path(override_arg(), home(), xdg_arg()),
            override_root.join("config.toml")
        );
        assert!(
            TranscribeConfig::load(&atm_config_path(override_arg(), home(), xdg_arg())).is_err()
        );

        fs::create_dir_all(default.parent().unwrap()).unwrap();
        fs::write(&default, "[other]\nvalue = true").unwrap();
        assert_eq!(
            atm_config_path(Some(OsString::new()), home(), Some("relative".into())),
            default
        );
        assert!(
            TranscribeConfig::load(&atm_config_path(None, home(), None))
                .unwrap()
                .is_none()
        );
        fs::create_dir_all(xdg_file.parent().unwrap()).unwrap();
        fs::write(&xdg_file, "[transcribe]\nurl = 'file:///voice.ogg'").unwrap();
        assert_eq!(atm_config_path(None, home(), xdg_arg()), xdg_file);
        assert!(TranscribeConfig::load(&atm_config_path(None, home(), xdg_arg())).is_err());
    }

    #[test]
    fn only_reads_the_shared_transcribe_table_and_rejects_malformed_settings() {
        assert!(
            TranscribeConfig::parse("[other]\ntranscribe = ['ignored']")
                .unwrap()
                .is_none()
        );
        let settings = TranscribeConfig::parse(
            r#"
url = 'ignored'
[other]
transcribe = ['ignored']
[transcribe]
url = 'https://whisper.example:8787/'
language = 'en'
model = 'whisper-1'
"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(settings.url, "https://whisper.example:8787/");
        assert_eq!(settings.language.as_deref(), Some("en"));
        assert_eq!(settings.model.as_deref(), Some("whisper-1"));
        let minimal = "[transcribe]\nurl = 'http://whisper.example'";
        let settings = TranscribeConfig::parse(minimal).unwrap().unwrap();
        assert!(settings.language.is_none() && settings.model.is_none());
        for invalid in [
            "transcribe = ['old-command']",
            "[transcribe]",
            "[transcribe]\nurl = 42",
            "[transcribe]\nurl = '",
        ] {
            assert!(TranscribeConfig::parse(invalid).is_err(), "{invalid}");
        }
        for invalid in [
            "language = ''",
            "model = '  '",
            r#"model = "one\ntwo""#,
            "command = 'old-command'",
        ] {
            assert!(
                TranscribeConfig::parse(&format!("{minimal}\n{invalid}")).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn transcribe_url_matches_atm_chat() {
        for good in [
            "https://whisper.example:8787/base/",
            "http://whisper.example:8787/",
            "HTTP://LOCALHOST/base@path",
            "http://192.0.2.1",
            "http://[2001:db8::1]:8787/",
            "http://[fe80::1%25test]:8787/",
        ] {
            let settings = TranscribeConfig::parse(&format!("[transcribe]\nurl = '{good}'"))
                .unwrap_or_else(|error| panic!("{good}: {error:#}"))
                .unwrap();
            assert_eq!(settings.url, good);
        }
        for bad in [
            "whisper.example",
            "file:///voice.ogg",
            "ftp://whisper.example",
            "https:/whisper.example",
            "http://",
            "https:///whisper.example",
            "http://:8787",
            "http://whisper.example:70000",
            "http://whisper.example:",
            "http://[::z]:8787",
            "https://whisper.example/a b",
            "https://name:password@whisper.example",
            "https://name@whisper.example",
            "https://@whisper.example",
            "https://whisper.example?language=en",
            "https://whisper.example?",
            "https://whisper.example#x",
            "https://whisper.example#",
            "https://whisper.example\\path",
        ] {
            let error = TranscribeConfig::parse(&format!("[transcribe]\nurl = '{bad}'"))
                .expect_err("invalid URL must fail");
            assert!(format!("{error:#}").contains("[transcribe].url"), "{bad:?}");
        }
    }

    #[test]
    fn curl_request_has_fixed_args_and_only_includes_configured_fields_as_literals() {
        let fixed = [
            "-q",
            "-sS",
            "--fail",
            "--proto",
            "=http,https",
            "--globoff",
            "--noproxy",
            "*",
            "-F",
            "file=@-;filename=voice.ogg",
            "--form-string",
            "response_format=text",
        ];
        for (language, model, extra) in [
            (None, None, &[][..]),
            (
                Some("@literal;type=text/plain"),
                None,
                &["--form-string", "language=@literal;type=text/plain"][..],
            ),
            (
                None,
                Some("<model name"),
                &["--form-string", "model=<model name"][..],
            ),
            (
                Some("en"),
                Some("whisper-1"),
                &[
                    "--form-string",
                    "language=en",
                    "--form-string",
                    "model=whisper-1",
                ][..],
            ),
        ] {
            let request = request(&TranscribeConfig {
                url: "https://whisper.example:8787/base/".into(),
                language: language.map(str::to_owned),
                model: model.map(str::to_owned),
            });
            let command = request.as_std();
            assert_eq!(command.get_program(), "curl");
            let mut expected = fixed.to_vec();
            expected.extend_from_slice(extra);
            expected.extend([
                "--",
                "https://whisper.example:8787/base/v1/audio/transcriptions",
            ]);
            assert_eq!(command.get_args().collect::<Vec<_>>(), expected);
        }
    }

    #[tokio::test]
    async fn call_uses_wav_and_reports_missing_configuration() {
        let config = TranscribeConfig::parse("[transcribe]\nurl = 'https://whisper.example'")
            .unwrap()
            .unwrap();
        let ogg = request(&config);
        let wav = call_request(&config);
        let mut expected: Vec<_> = ogg.as_std().get_args().collect();
        let part = expected
            .iter_mut()
            .find(|arg| **arg == "file=@-;filename=voice.ogg")
            .unwrap();
        *part = std::ffi::OsStr::new("file=@-;filename=voice.wav");
        assert_eq!(wav.as_std().get_args().collect::<Vec<_>>(), expected);
        assert!(transcribe_call(None, b"RIFF").await.is_err());
    }

    #[tokio::test]
    async fn formats_transcripts_and_reports_command_failures() {
        let _guard = crate::PROCESS_TEST_LOCK.lock().await;
        let run = async |script| {
            let mut command = Command::new("sh");
            command.args(["-c", script, "fake-curl"]);
            relay(67, command, async { Ok(b"fake Ogg bytes\n".to_vec()) }).await
        };
        assert_eq!(
            run(r#"IFS= read -r audio && [ "$audio" = 'fake Ogg bytes' ] && printf '  A transcript.\n'"#).await,
            "[voice note 1:07] A transcript."
        );
        let failed = "[voice note 1:07, could not transcribe]";
        assert_eq!(
            run("printf 'first diagnostic\\nsecond diagnostic\\n' >&2; printf 'ignored'; exit 7")
                .await,
            failed
        );
        assert_eq!(run("printf ' \\n\\t'").await, failed);

        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-transcriber");
        assert_eq!(
            relay(67, Command::new(missing), async { Ok(vec![0]) }).await,
            failed
        );
    }
}
