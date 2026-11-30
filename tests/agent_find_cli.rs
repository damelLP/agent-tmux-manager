//! Exercise the real CLI over a private Unix socket. No daemon or tmux starts.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "support/executable.rs"]
mod executable;

use serde_json::{json, Value};
use std::{path::Path, process::Output, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    process::Command,
    time::timeout,
};

const LIMIT: Duration = Duration::from_secs(60);

fn command(bin: &Path, dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(bin);
    command
        .env_clear()
        .args(["agent", "find"])
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("PATH", dir)
        .env("TMPDIR", dir)
        .env("XDG_STATE_HOME", dir.join("xdg"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("ATM_STATE_DIR", dir.join("state"))
        .env("ATM_SOCKET", dir.join("find.sock"))
        .env("TMUX_TMPDIR", dir.join("tmux"))
        .env("TMUX_PANE", "%19")
        .kill_on_drop(true);
    command
}

async fn run(command: &mut Command) -> Output {
    timeout(LIMIT, command.output())
        .await
        .expect("bounded CLI")
        .unwrap()
}

fn stdout(output: Output, expected: &str) {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
}

async fn exchange(name: &str, format: &str, advertised: bool, reply: Option<Value>) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(dir.path().join("find.sock")).unwrap();
    let expected = json!({"protocol_version":{"major":1,"minor":1},"type":"request","id":"r1",
        "method":"agent.find","params":{"name":name},"from_pane":"%19"});
    let mut cmd = command(
        Path::new(env!("CARGO_BIN_EXE_atm")),
        dir.path(),
        &[name, "--format", format],
    );
    let watch_cli = async {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let connect: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(connect["type"], "connect");
        let methods = if advertised {
            vec!["agent.find", "agent.list", "peer.seats"]
        } else {
            vec!["agent.list", "peer.seats"]
        };
        let hello = json!({"type":"connected", "protocol_version":{"major":1,"minor":1},"client_id":"find-fixture","methods":methods});
        write
            .write_all(format!("{hello}\n").as_bytes())
            .await
            .unwrap();
        if advertised {
            let request: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request, expected);
            if let Some(payload) = reply {
                if payload.is_null() {
                    return; // Simulate a daemon disappearing before its reply.
                }
                let mut envelope =
                    json!({"type":"response", "protocol_version":{"major":1,"minor":1},"id":"r1"});
                envelope
                    .as_object_mut()
                    .unwrap()
                    .extend(payload.as_object().unwrap().clone());
                write
                    .write_all(format!("{envelope}\n").as_bytes())
                    .await
                    .unwrap();
            }
        }
        // With no reply, keep the live socket open to test the actual deadline.
        assert_eq!(
            lines.next_line().await.unwrap(),
            None,
            "second request on first connection"
        );
    };
    let result = {
        let mut peer = std::pin::pin!(watch_cli);
        let mut output = std::pin::pin!(run(&mut cmd));
        tokio::select! {
            biased;
            () = &mut peer => output.await,
            result = &mut output => {
                // For the stock red, report the CLI parse rejection immediately.
                assert!(result.status.success(), "CLI failed before exchange: {result:?}");
                timeout(LIMIT, peer).await.expect("expected exactly one lookup exchange");
                result
            }
        }
    };
    // After exit, check the kernel queue directly (including the early EOF case).
    let pending = listener.into_std().unwrap().accept();
    assert!(
        matches!(&pending, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "fallback opened another connection (expected WouldBlock): {pending:?}"
    );
    result
}

#[tokio::test]
async fn find_displays_local_and_remote_identically() {
    for name in ["same/local", "same/remote"] {
        stdout(
            exchange(
                name,
                "text",
                true,
                Some(json!({"result":{"status":"found"}})),
            )
            .await,
            &format!("{name}\n"),
        );
        stdout(
            exchange(
                name,
                "json",
                true,
                Some(json!({"result":{"status":"found"}})),
            )
            .await,
            "{\"status\":\"found\"}\n",
        );
    }
}

#[tokio::test]
async fn find_prints_each_nonselection() {
    for (status, text) in [
        ("not_found", "not found\n"),
        ("ambiguous", "ambiguous\n"),
        ("unavailable", "unavailable\n"),
    ] {
        for (format, expected) in [
            ("text", text.to_owned()),
            ("json", format!("{{\"status\":\"{status}\"}}\n")),
        ] {
            stdout(
                exchange(
                    "same/worker",
                    format,
                    true,
                    Some(json!({"result":{"status":status}})),
                )
                .await,
                &expected,
            );
        }
    }
}

#[tokio::test]
async fn find_never_starts_or_falls_back() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("atm");
    executable::copy(env!("CARGO_BIN_EXE_atm"), &bin);
    let canary = dir.path().join("atmd");
    executable::write(
        &canary,
        "#!/bin/sh\nprintf started > ./atmd-started\nexit 78\n",
        0o700,
    );
    stdout(
        run(&mut command(&bin, dir.path(), &["same/worker"])).await,
        "unavailable\n",
    );
    for artifact in ["atmd-started", "state", "find.sock"] {
        assert!(
            !dir.path().join(artifact).exists(),
            "lookup created {artifact}"
        );
    }
    stdout(
        exchange("same/worker", "text", false, None).await,
        "unavailable\n",
    );
    for malformed in [
        json!({"result":{"status":"local"}}),
        json!({"result":{"status":"found", "host":"machine-name"}}),
        json!({"error":{"code":"unavailable", "message":"internal socket /secret/path"}}),
    ] {
        stdout(
            exchange("same/worker", "text", true, Some(malformed)).await,
            "unavailable\n",
        );
    }
    stdout(
        exchange("same/worker", "text", true, Some(Value::Null)).await,
        "unavailable\n",
    );
    stdout(
        exchange("same/worker", "text", true, None).await,
        "unavailable\n",
    );
}

#[tokio::test]
async fn find_rejects_nonexact_names_and_options_before_io() {
    let dir = tempfile::tempdir().unwrap();
    let listener = std::os::unix::net::UnixListener::bind(dir.path().join("find.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    for args in [
        ["worker"].as_slice(),
        &["beta:same/worker"],
        &["same/owner"],
        &["same/worker", "--project-root", "/somewhere"],
    ] {
        let out = run(&mut command(
            Path::new(env!("CARGO_BIN_EXE_atm")),
            dir.path(),
            args,
        ))
        .await;
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        assert!(!String::from_utf8(out.stderr)
            .unwrap()
            .contains("unrecognized subcommand 'find'"));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}
