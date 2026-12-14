#![allow(clippy::unwrap_used)]

#[allow(clippy::panic)]
mod support;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::{Command, Output};

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install-service.sh");
const CALLS: &str = "systemctl --user daemon-reload\n\
                     systemctl --user enable --now atmd.service\n\
                     loginctl enable-linger\n";

struct Setup {
    dir: tempfile::TempDir,
}

impl Setup {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let installed = dir.path().join(".local/bin");
        fs::create_dir(&bin).unwrap();
        fs::create_dir_all(&installed).unwrap();
        // PATH contains only these tools, so even a missing stub can't reach the real manager.
        for tool in ["chmod", "cmp", "ln", "mkdir", "mktemp", "mv", "rm"] {
            symlink(PathBuf::from("/usr/bin").join(tool), bin.join(tool)).unwrap();
        }
        for tool in ["systemctl", "loginctl"] {
            support::write_executable(
                &bin.join(tool),
                b"#!/bin/sh\nprintf '%s %s\n' \"${0##*/}\" \"$*\" >>\"$CALLS\"\n",
                0o755,
            );
        }
        support::write_executable(&installed.join("atmd"), b"#!/bin/sh\nexit 0\n", 0o755);
        Self { dir }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new("/bin/bash");
        cmd.arg(SCRIPT)
            .env_clear()
            .env("HOME", self.dir.path())
            .env("PATH", self.dir.path().join("bin"))
            .env("CALLS", self.calls());
        cmd
    }

    fn calls(&self) -> PathBuf {
        self.dir.path().join("calls")
    }

    fn unit(&self) -> PathBuf {
        self.dir.path().join(".config/systemd/user/atmd.service")
    }

    fn content(&self) -> String {
        let bin = self.dir.path().join(".local/bin");
        format!(
            "[Unit]\nDescription=ATM daemon\n\n\
             [Service]\nExecStart=\"{bin}/atmd\"\nEnvironment=\"PATH={bin}:/usr/local/bin:/usr/bin\"\n\
             Restart=on-failure\nKillMode=process\n\n[Install]\nWantedBy=default.target\n",
            bin = bin.display()
        )
    }
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn previews_without_writing_or_calling_the_manager_then_installs() {
    let setup = Setup::new();
    let plan = success(setup.command().arg("--dry-run").output().unwrap());
    assert!(plan.contains("mkdir -p"), "{plan}");
    assert!(
        plan.contains(&format!("Write {}:", setup.unit().display())),
        "{plan}"
    );
    assert!(plan.contains(&setup.content()), "{plan}");
    assert!(plan.ends_with(CALLS), "{plan}");
    assert!(!setup.dir.path().join(".config").exists());
    assert!(!setup.calls().exists());

    success(setup.command().output().unwrap());
    assert_eq!(fs::read_to_string(setup.unit()).unwrap(), setup.content());
    assert_eq!(fs::read_to_string(setup.calls()).unwrap(), CALLS);
    let repeat = success(setup.command().output().unwrap());
    assert!(repeat.contains("already matches"), "{repeat}");
}

#[test]
fn refuses_a_different_unit_without_force() {
    let setup = Setup::new();
    let unit = setup.unit();
    fs::create_dir_all(unit.parent().unwrap()).unwrap();
    fs::write(&unit, "my own unit\n").unwrap();

    let refused = setup.command().output().unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    assert!(String::from_utf8(refused.stderr)
        .unwrap()
        .contains("--force"));
    assert_eq!(fs::read_to_string(&unit).unwrap(), "my own unit\n");
    assert!(!setup.calls().exists());

    success(setup.command().arg("--force").output().unwrap());
    assert_eq!(fs::read_to_string(unit).unwrap(), setup.content());
    assert_eq!(fs::read_to_string(setup.calls()).unwrap(), CALLS);
}

#[test]
fn uses_xdg_config_and_quotes_custom_paths_for_systemd() {
    let setup = Setup::new();
    let xdg = setup.dir.path().join("cfg");
    let bin = setup.dir.path().join("tools %n");
    fs::create_dir(&bin).unwrap();
    support::copy_executable(&setup.dir.path().join(".local/bin/atmd"), &bin.join("atmd"));
    success(
        setup
            .command()
            .env("XDG_CONFIG_HOME", &xdg)
            .env("ATM_INSTALL_DIR", &bin)
            .output()
            .unwrap(),
    );
    let unit = fs::read_to_string(xdg.join("systemd/user/atmd.service")).unwrap();
    assert!(
        unit.contains(&format!(
            "ExecStart=\"{home}/tools %%n/atmd\"\n\
             Environment=\"PATH={home}/tools %%n:/usr/local/bin:/usr/bin\"\n",
            home = setup.dir.path().display()
        )),
        "{unit}"
    );
    assert!(!setup.unit().exists());
    assert_eq!(fs::read_to_string(setup.calls()).unwrap(), CALLS);
}

#[test]
fn adds_tool_folders_without_inheriting_the_whole_shell_path() {
    let setup = Setup::new();
    let home = setup.dir.path();
    let installed = home.join(".local/bin");
    let npm = home.join("npm bin");
    let invalid = home.join("can't use");
    let relative = home.join("relative");
    for dir in [&npm, &invalid, &relative] {
        fs::create_dir(dir).unwrap();
    }
    for (tool, dir) in [
        ("agy", &installed),
        ("pi", &npm),
        ("node", &npm),
        ("codex", &invalid),
        ("claude", &relative),
    ] {
        support::copy_executable(&installed.join("atmd"), &dir.join(tool));
    }
    let path = std::env::join_paths([
        home.join("bin"),
        installed.clone(),
        npm.clone(),
        invalid,
        PathBuf::from("relative"),
    ])
    .unwrap();
    let preview = success(
        setup
            .command()
            .current_dir(home)
            .env("PATH", path)
            .arg("--dry-run")
            .output()
            .unwrap(),
    );
    assert!(
        preview.contains(&format!(
            "Environment=\"PATH={}:{}:/usr/local/bin:/usr/bin\"\n",
            installed.display(),
            npm.display()
        )),
        "{preview}"
    );
    assert!(!setup.unit().exists());
    assert!(!setup.calls().exists());
}

#[test]
fn rejects_paths_that_cannot_be_used_in_the_unit() {
    let setup = Setup::new();
    for dir in ["/a:b", "/a\"b", "/a'b", "/a\\b", "/a\nb"] {
        let result = setup
            .command()
            .env("ATM_INSTALL_DIR", dir)
            .arg("--dry-run")
            .output()
            .unwrap();
        assert!(!result.status.success(), "{dir}: {result:?}");
    }
    assert!(!setup.unit().exists());
    assert!(!setup.calls().exists());
}
