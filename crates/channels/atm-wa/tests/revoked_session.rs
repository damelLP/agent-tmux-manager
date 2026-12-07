use std::{
    fs::{self, DirBuilder},
    os::unix::fs::DirBuilderExt,
    process::Command,
};

#[test]
fn revoked_session_exits_nonzero_with_only_the_pairing_instruction() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    DirBuilder::new().mode(0o700).create(&state).unwrap();
    let filename = "owner's $config.toml";
    fs::write(
        dir.path().join(filename),
        r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
allow = ["200"]
agent = "helper"
state_dir = "state"
atm = "atm"
"#,
    )
    .unwrap();
    fs::write(
        dir.path().join("config.toml"),
        "[transcribe]\nurl = 'https://whisper.example'",
    )
    .unwrap();
    let config_dir = dir.path().to_str().unwrap().replace('\'', "'\\''");
    let expected = format!(
        "atm-wa: needs pairing: WhatsApp unlinked this bridge. Run: atm channel stop whatsapp; atm-wa pair --config '{config_dir}/owner'\\''s $config.toml'; atm channel start whatsapp\n"
    );
    for marker in ["", "awaiting successful pairing\n"] {
        fs::write(state.join("needs-pairing"), marker).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_atm-wa"))
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .env("ATM_CORE_HOME", dir.path())
            .env_remove("XDG_CONFIG_HOME")
            .args(["run", "--config", filename])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, expected.as_bytes());
        assert!(!state.join("session.db").exists());
    }
}
