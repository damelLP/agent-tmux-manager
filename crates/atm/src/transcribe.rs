//! Settings and upload command for speech-to-text.

use atm_core::paths::Paths;
use serde::Deserialize;
use std::{io, process::Command};

const CONFIG_FILE: &str = "config.toml";
const SET_URL: &str = "set url under [transcribe] in config.toml (see the README)";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    url: Option<String>,
    language: Option<String>,
    model: Option<String>,
}

/// Validated, literal values for the fixed Whisper request.
#[derive(Debug)]
pub struct Request {
    endpoint: String,
    language: Option<String>,
    model: Option<String>,
}

impl Request {
    /// Read `[transcribe]` from ATM's resolved settings file, ignoring other tables.
    pub fn load(paths: &Paths) -> Result<Self, String> {
        let text = match crate::config::read(&paths.config()) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(SET_URL.into()),
            Err(e) => return Err(config_fault(&e.to_string())),
        };
        let mut config: toml::Table =
            toml::from_str(&text).map_err(|e| config_fault(e.message()))?;
        let table = config.remove("transcribe").ok_or(SET_URL)?;
        if !table.is_table() {
            return Err(config_fault("transcribe must be a table"));
        }
        let config: Config = table
            .try_into()
            .map_err(|e: toml::de::Error| config_fault(e.message()))?;
        let url = config.url.ok_or(SET_URL)?;
        Ok(Self {
            endpoint: endpoint(&url)?,
            language: plain_value("language", config.language)?,
            model: plain_value("model", config.model)?,
        })
    }

    /// Build the upload without spawning it. Supply a WAV on stdin; curl writes the transcript to stdout.
    pub fn curl_command(&self) -> Command {
        let mut curl = Command::new("curl");
        curl.args([
            "-q", // First, so a curlrc cannot change the request.
            "--proto",
            "=http,https",
            "--globoff", // The address is not a list or range.
            "--noproxy", // Inherited proxy settings must not route the audio elsewhere.
            "*",
            "--fail",
            "--silent",
            "--show-error",
            "--max-time",
            "120",
            "--form",
            "file=@-;filename=speech.wav;type=audio/wav",
            "--form-string",
            "response_format=text",
        ]);
        // --form would interpret @ and < as files; the settings are always strings.
        for (key, value) in [("model", &self.model), ("language", &self.language)] {
            if let Some(value) = value {
                curl.arg("--form-string").arg(format!("{key}={value}"));
            }
        }
        curl.args(["--", &self.endpoint]);
        curl
    }
}

fn endpoint(url: &str) -> Result<String, String> {
    let (_, address) = url
        .split_once("://")
        .filter(|(scheme, _)| {
            scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
        })
        .ok_or_else(|| field_fault("url", "must start with http:// or https://"))?;
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(field_fault(
            "url",
            "must not contain whitespace or control characters",
        ));
    }
    let authority = address.split('/').next().unwrap_or_default();
    if authority.contains('@') || address.contains(['?', '#']) {
        return Err(field_fault(
            "url",
            "must not have credentials, a query or a fragment",
        ));
    }
    if !valid_authority(authority) {
        return Err(field_fault(
            "url",
            "needs a host and an optional valid port",
        ));
    }
    Ok(format!(
        "{}/v1/audio/transcriptions",
        url.trim_end_matches('/')
    ))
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

fn plain_value(key: &str, value: Option<String>) -> Result<Option<String>, String> {
    if value
        .as_ref()
        .is_some_and(|s| s.trim().is_empty() || s.chars().any(char::is_control))
    {
        return Err(field_fault(
            key,
            "must be a nonempty string without control characters",
        ));
    }
    Ok(value)
}

fn field_fault(key: &str, why: &str) -> String {
    config_fault(&format!("{key} under [transcribe] {why}"))
}

fn config_fault(why: &str) -> String {
    format!("{CONFIG_FILE}: {}", why.lines().next().unwrap_or(why))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rejects_a_config_fifo_without_waiting() {
        let error = crate::config::with_config_fifo(|paths| Request::load(paths).unwrap_err());
        assert_eq!(error, "config.toml: it must be a regular file");
    }

    #[test]
    fn reads_only_the_transcribe_table() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(CONFIG_FILE),
            r#"
url = 'ignored'
[another-table]
model = false
[chat]
transcribe = 'not used'
[chat.dictation]
url = 'not used either'
[transcribe]
url = 'http://localhost:8000/'
language = 'en'
model = 'large-v3'
"#,
        )
        .unwrap();
        let result = Request::load(&Paths::at(dir.path())).unwrap();
        assert_eq!(
            result.endpoint,
            "http://localhost:8000/v1/audio/transcriptions"
        );
        assert_eq!(result.language.as_deref(), Some("en"));
        assert_eq!(result.model.as_deref(), Some("large-v3"));
    }

    #[test]
    fn reads_xdg_settings_in_preference_to_the_state_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let xdg = dir.path().join("xdg");
        let preferred = xdg.join("atm-core/config.toml");
        let paths = Paths::resolve(
            None,
            Some(home.into_os_string()),
            Some(xdg.into_os_string()),
        );
        fs::create_dir_all(&paths.root).unwrap();
        fs::write(
            paths.root.join(CONFIG_FILE),
            "[transcribe]\nurl = 'http://state'\n",
        )
        .unwrap();
        assert_eq!(
            Request::load(&paths).unwrap().endpoint,
            "http://state/v1/audio/transcriptions"
        );
        fs::create_dir_all(preferred.parent().unwrap()).unwrap();
        fs::write(&preferred, "[transcribe]\nurl = 'http://xdg'\n").unwrap();
        assert_eq!(
            Request::load(&paths).unwrap().endpoint,
            "http://xdg/v1/audio/transcriptions"
        );
    }

    #[test]
    fn missing_url_names_the_config_table() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        assert_eq!(
            Request::load(&paths).unwrap_err(),
            "set url under [transcribe] in config.toml (see the README)"
        );
        for contents in [
            "[other]\nenabled = true\n",
            "[chat.dictation]\nurl = 'http://localhost'",
            "[transcribe]\nlanguage = 'en'",
        ] {
            fs::write(dir.path().join(CONFIG_FILE), contents).unwrap();
            assert_eq!(Request::load(&paths).unwrap_err(), SET_URL);
        }
    }

    #[test]
    fn config_faults_show_the_first_line_of_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let config = paths.config();
        for (text, reason) in [
            (
                "transcribe = ['http://localhost', 'en', 'large-v3']",
                "transcribe must be a table",
            ),
            ("[transcribe]\nlang = 'en'", "unknown field `lang`"),
            ("[transcribe]\nurl = '", "invalid literal string"),
            ("[transcribe]\nurl = 123", "invalid type"),
            (
                "[transcribe]\nurl = 'http://localhost'\nmodel = false",
                "invalid type",
            ),
            (
                "[transcribe]\nurl = 'http://localhost'\nlanguage = ''",
                "language under [transcribe] must be a nonempty string",
            ),
            (
                "[transcribe]\nurl = 'http://localhost'\nmodel = \"a\\nb\"",
                "model under [transcribe] must be a nonempty string",
            ),
        ] {
            fs::write(&config, text).unwrap();
            let why = Request::load(&paths).unwrap_err();
            assert!(
                why.starts_with("config.toml: ") && why.contains(reason) && !why.contains('\n'),
                "{why}"
            );
        }
    }

    #[test]
    fn url_is_an_http_base_with_one_joining_slash() {
        for url in [
            "file:///tmp/wav",
            "localhost:8000",
            "http://",
            "http:///",
            "https://host/a b",
            "http://hos\tt",
            "http://host/\u{7f}",
            "http://host?query=1",
            "https://host/#frag",
            "http://:8000",
            "http://[]:8000",
            "http://[::z]:8000",
            "http://host:abc",
            "http://host:65536",
            "http://user@host",
            "https://user:pass@host/base",
            "https://@host",
        ] {
            assert!(
                endpoint(url)
                    .unwrap_err()
                    .starts_with("config.toml: url under [transcribe] "),
                "{url:?}"
            );
        }
        for base in [
            "https://localhost:8000/base",
            "http://[::1]:8000",
            "HTTP://localhost/base@path",
        ] {
            for suffix in ["", "/", "///"] {
                assert_eq!(
                    endpoint(&format!("{base}{suffix}")).unwrap(),
                    format!("{base}/v1/audio/transcriptions")
                );
            }
        }
    }

    #[test]
    fn curl_command_has_fixed_args_and_literal_optional_fields() {
        let mut r = Request {
            endpoint: endpoint("http://localhost:8000").unwrap(),
            language: None,
            model: None,
        };
        let common = [
            "-q",
            "--proto",
            "=http,https",
            "--globoff",
            "--noproxy",
            "*",
            "--fail",
            "--silent",
            "--show-error",
            "--max-time",
            "120",
            "--form",
            "file=@-;filename=speech.wav;type=audio/wav",
            "--form-string",
            "response_format=text",
        ];
        let check = |request: &Request, fields: &[&str]| {
            let command = request.curl_command();
            assert_eq!(command.get_program(), "curl");
            assert_eq!(
                command.get_args().collect::<Vec<_>>(),
                [common.as_slice(), fields, &["--", &request.endpoint]].concat()
            );
        };
        check(&r, &[]);
        for value in ["@a file", "<path", "-option", "with spaces", "a'\"b"] {
            let model = format!("model={value}");
            let language = format!("language={value}");
            r.model = plain_value("model", Some(value.into())).unwrap();
            check(&r, &["--form-string", &model]);
            r.language = plain_value("language", Some(value.into())).unwrap();
            check(&r, &["--form-string", &model, "--form-string", &language]);
            r.model = None;
            check(&r, &["--form-string", &language]);
            r.language = None;
        }
    }
}
