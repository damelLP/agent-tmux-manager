#![allow(clippy::unwrap_used)] // Integration test fixtures must fail loudly.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

const CONFIG: &str = r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
agent = "helper"
state_dir = "state"
atm = "./fake atm"
"#;

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("config.toml"), CONFIG).unwrap();
    let atm = dir.path().join("fake atm");
    fs::write(
        &atm,
        r#"#!/bin/sh
set -eu
cd "${0%/*}"
printf '%s\n' "$*" >> calls
if [ -e refuse ]; then
    printf '%s\n' 'person command refused' >&2
    exit 7
fi
if [ "$1" = history ]; then
    [ "$2 $3 $4 $5" = '--json --last 1 --' ]
    if [ "$#" = 7 ]; then recipient=$6; agent=$7
    else [ "$#" = 6 ]; recipient=@owner; agent=$6; fi
    tip=m42
    if [ -f tip ]; then read tip < tip; fi
    printf '{"id":"%s","from":"%s","to":"%s","body":"already in history"}\n' "$tip" "$agent" "$recipient"
fi
"#,
    )
    .unwrap();
    fs::set_permissions(atm, fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn person(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_atm-wa"))
        .current_dir(dir)
        .arg("person")
        .args(args)
        .output()
        .unwrap()
}

fn read_config(dir: &Path) -> toml::Table {
    let text = fs::read_to_string(dir.join("config.toml")).unwrap();
    toml::from_str(&text).unwrap()
}

#[test]
fn add_rebind_and_remove_call_atm_then_update_mapping() {
    let dir = fixture();
    let path = dir.path();
    let first = person(
        path,
        &["add", "friend", "+ 3 00", "--config", "config.toml"],
    );
    assert!(first.status.success(), "{first:?}");
    assert_eq!(read_config(path)["people"]["300"].as_str(), Some("friend"));
    assert_eq!(
        fs::read_to_string(path.join("state/history.friend.300@helper.cursor")).unwrap(),
        "m42\n"
    );
    assert!(person(path, &["add", "friend", "400"]).status.success());
    let config = read_config(path);
    assert_eq!(config["people"]["400"].as_str(), Some("friend"));
    assert!(config["people"].get("300").is_none());
    assert_eq!(config["atm"].as_str(), Some("./fake atm"));
    assert!(person(path, &["remove", "friend"]).status.success());
    assert!(read_config(path)["people"].as_table().unwrap().is_empty());
    assert_eq!(
        fs::read_to_string(path.join("calls")).unwrap(),
        concat!(
            "person add friend --reach helper\n",
            "history --json --last 1 -- @friend helper\n",
            "person add friend --reach helper\n",
            "history --json --last 1 -- @friend helper\n",
            "person remove friend\n"
        )
    );
}

#[test]
fn person_updates_keep_toml_comments_and_layout() {
    let dir = fixture();
    let path = dir.path();
    let config = path.join("config.toml");
    let original = r#"# Local bridge setup
atm       = './fake atm'  # Keep this relative to the config.
state_dir = 'state'

bot_number = '100'
owner      = '200'
owner_address = '@owner'  # My ATM login.
agent = 'helper'

[people]  # Guest routes.
# Separate household
'600' = 'other'  # Leave this formatting alone.
  '+ 3 00'  = 'friend'  # Use this person's current number.

# End of local settings.
"#;
    fs::write(&config, original).unwrap();
    let output = person(path, &["add", "friend", "400"]);
    assert!(output.status.success(), "{output:?}");
    let rebound = original.replace("'+ 3 00'", "400");
    assert_eq!(fs::read_to_string(&config).unwrap(), rebound);
    assert!(person(path, &["remove", "friend"]).status.success());
    assert_eq!(
        fs::read_to_string(config).unwrap(),
        rebound.replace(
            "  400  = 'friend'  # Use this person's current number.\n",
            ""
        )
    );
}

#[test]
fn rebinding_back_to_an_old_number_clears_every_cursor_for_that_person() {
    let dir = fixture();
    let path = dir.path();
    let state = path.join("state");
    let c300 = state.join("history.friend.300@helper.cursor");
    let c400 = state.join("history.friend.400@helper.cursor");
    let other = state.join("history.friend.other.600@helper.cursor");
    let owner = state.join("history.owner.200@helper.cursor");
    assert!(person(path, &["add", "friend", "300"]).status.success());
    for cursor in [&c300, &c400, &other, &owner] {
        fs::write(cursor, "m30\n").unwrap();
    }
    assert!(person(path, &["add", "friend", "300"]).status.success());
    assert!(c300.exists()); // unchanged binding
    assert!(person(path, &["add", "friend", "400"]).status.success());
    assert!(!c300.exists());
    assert_eq!(fs::read_to_string(&c400).unwrap(), "m42\n");
    fs::write(&c400, "m60\n").unwrap(); // replies on the new number
    fs::write(path.join("tip"), "m70\n").unwrap();
    assert!(person(path, &["add", "friend", "300"]).status.success());
    assert_eq!(read_config(path)["people"]["300"].as_str(), Some("friend"));
    assert_eq!(fs::read_to_string(&c300).unwrap(), "m70\n"); // don't replay replies meant for 400
    assert!(!c400.exists());
    fs::write(&c300, "m50\n").unwrap();
    assert!(person(path, &["remove", "friend"]).status.success());
    assert!(!c300.exists());
    assert!(other.exists());
    assert!(owner.exists());
}

#[test]
fn switching_guests_updates_atm_and_resets_the_cursor_even_when_switching_back() {
    let dir = fixture();
    let path = dir.path();
    let state = path.join("state");
    let default = state.join("history.friend.300@helper.cursor");
    let special = state.join("history.friend.300@specialist.cursor");
    assert!(
        person(path, &["add", "friend", "300", "--agent", "specialist"])
            .status
            .success()
    );
    assert_eq!(
        read_config(path)["agents"]["friend"].as_str(),
        Some("specialist")
    );
    assert_eq!(fs::read_to_string(&special).unwrap(), "m42\n");
    assert!(!default.exists());
    fs::write(&special, "m45\n").unwrap();
    assert!(person(path, &["add", "friend", "300"]).status.success());
    assert_eq!(
        read_config(path)["agents"]["friend"].as_str(),
        Some("specialist")
    );
    assert_eq!(fs::read_to_string(&special).unwrap(), "m45\n");

    fs::write(&default, "m50\n").unwrap(); // stale cursor from an earlier assignment
    fs::write(path.join("tip"), "m70\n").unwrap();
    assert!(
        person(path, &["set", "friend", "--agent", "default"])
            .status
            .success()
    );
    assert!(read_config(path)["agents"].get("friend").is_none());
    assert_eq!(fs::read_to_string(&default).unwrap(), "m70\n");
    assert!(!special.exists());

    fs::write(path.join("tip"), "m80\n").unwrap();
    assert!(
        person(path, &["set", "friend", "--agent", "specialist"])
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(&special).unwrap(), "m80\n");
    assert!(!default.exists());
    assert_eq!(
        fs::read_to_string(path.join("calls")).unwrap(),
        concat!(
            "person add friend --reach specialist\n",
            "history --json --last 1 -- @friend specialist\n",
            "person add friend --reach specialist\n",
            "person add friend --reach helper\n",
            "history --json --last 1 -- @friend helper\n",
            "person add friend --reach specialist\n",
            "history --json --last 1 -- @friend specialist\n",
        )
    );
    assert!(person(path, &["remove", "friend"]).status.success());
    assert!(read_config(path)["agents"].get("friend").is_none());
    assert!(!special.exists());
}

#[test]
fn setting_the_owner_edits_the_agent_without_calling_atm_person() {
    let dir = fixture();
    let path = dir.path();
    let file = path.join("config.toml");
    fs::write(
        &file,
        format!("{CONFIG}\n[agents]\nowner = 'old' # keep this comment\n"),
    )
    .unwrap();
    assert!(
        person(path, &["set", "owner", "--agent", "reviewer"])
            .status
            .success()
    );
    let text = fs::read_to_string(file).unwrap();
    assert!(
        text.contains("owner = \"reviewer\" # keep this comment"),
        "{text}"
    );
    assert_eq!(
        read_config(path)["agents"]["owner"].as_str(),
        Some("reviewer")
    );
    let override_cursor = path.join("state/history.owner.200@reviewer.cursor");
    assert_eq!(fs::read_to_string(&override_cursor).unwrap(), "m42\n");
    assert!(
        person(path, &["set", "owner", "--agent", "default"])
            .status
            .success()
    );
    assert!(read_config(path)["agents"].get("owner").is_none());
    assert!(!override_cursor.exists());
    assert_eq!(
        fs::read_to_string(path.join("calls")).unwrap(),
        concat!(
            "history --json --last 1 -- reviewer\n",
            "history --json --last 1 -- helper\n",
        )
    );
}

#[test]
fn atm_refusal_leaves_mapping_unchanged_and_local_conflicts_do_not_call_atm() {
    let dir = fixture();
    let path = dir.path();
    let config = path.join("config.toml");
    fs::write(
        &config,
        format!("{CONFIG}\n[people]\n\"300\" = \"friend\"\n"),
    )
    .unwrap();
    let original = fs::read_to_string(&config).unwrap();
    for args in [
        ["remove", "owner"].as_slice(),
        ["add", "owner", "700"].as_slice(),
        ["add", "other", "300"].as_slice(),
        ["add", "friend", "200"].as_slice(),
        ["set", "unmapped", "--agent", "helper"].as_slice(),
        ["set", "friend", "--agent", "../invalid"].as_slice(),
    ] {
        assert!(!person(path, args).status.success(), "{args:?}");
    }
    assert!(!path.join("calls").exists());
    fs::write(path.join("refuse"), "").unwrap();
    for args in [
        ["remove", "friend"].as_slice(),
        ["add", "friend", "400"].as_slice(),
        ["set", "friend", "--agent", "specialist"].as_slice(),
    ] {
        let output = person(path, args);
        assert!(!output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("person command refused"));
        assert_eq!(fs::read_to_string(&config).unwrap(), original);
    }
}
