#![allow(clippy::unwrap_used)] // Integration test fixtures must fail loudly.

use std::{fs, path::Path, process::Command};

const BRIDGE: &str = r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "atm"
"#;

fn startup_logs(home: &Path, override_dir: Option<&Path>) -> Vec<String> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_atm-wa"));
    command
        .current_dir(home)
        .env("HOME", home)
        .env_remove("ATM_CORE_HOME")
        .env_remove("XDG_CONFIG_HOME");
    if let Some(path) = override_dir {
        command.env("ATM_CORE_HOME", path);
    }
    let output = command
        .args(["run", "--config", "bridge.toml"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    let mut logs: Vec<_> = stderr.lines().map(str::to_owned).collect();
    // The deliberately unpaired bridge must continue to its normal session check.
    assert_eq!(
        logs.pop().as_deref(),
        Some("atm-wa: no session.db; run atm-wa pair first"),
        "{stderr}"
    );
    logs
}

#[test]
fn broken_or_absent_atm_transcription_only_disables_voice() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    fs::write(home.join("bridge.toml"), BRIDGE).unwrap();
    let preferred = home.join(".config/atm-core/config.toml");
    fs::create_dir_all(preferred.parent().unwrap()).unwrap();
    let check = |reason| {
        let logs = startup_logs(home, None);
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert!(logs[0].starts_with("atm-wa: voice notes off: "), "{logs:?}");
        assert!(logs[0].contains(reason), "{logs:?}");
        assert!(logs[0].contains(".config/atm-core/config.toml"), "{logs:?}");
    };
    check("ATM config file is missing");
    for (text, reason) in [
        ("[other]\nvalue = true", "no [transcribe] table"),
        (
            "transcribe = ['old-command']",
            "[transcribe] must be a table",
        ),
        ("[transcribe]\nlanguage = 'en'", "missing field `url`"),
        (
            "[transcribe]\nurl = 'file:///voice.ogg'",
            "must start with http:// or https://",
        ),
        ("[transcribe]\nurl = '", "invalid ATM TOML config"),
    ] {
        fs::write(&preferred, text).unwrap();
        check(reason);
    }
    let logs = startup_logs(home, Some(&home.join("isolated")));
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert!(
        logs[0].contains("ATM config file is missing") && logs[0].contains("isolated/config.toml"),
        "{logs:?}"
    );

    fs::remove_file(&preferred).unwrap();
    fs::create_dir(&preferred).unwrap();
    check("read ATM config");
}

#[test]
fn legacy_channel_transcribe_settings_only_warn_once() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let preferred = home.join(".config/atm-core/config.toml");
    fs::create_dir_all(preferred.parent().unwrap()).unwrap();
    fs::write(preferred, "[transcribe]\nurl = 'http://whisper.example'").unwrap();
    for legacy in [
        "transcribe = ['old-command']",
        "[transcribe]\nurl = 'file:///voice.ogg'",
    ] {
        fs::write(home.join("bridge.toml"), format!("{BRIDGE}\n{legacy}")).unwrap();
        assert_eq!(
            startup_logs(home, None),
            ["atm-wa: warning: transcribe moved to [transcribe] in atm's config.toml; ignoring"]
        );
    }
}
