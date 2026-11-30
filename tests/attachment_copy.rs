//! Owner-addressed CLI attachments against a private RPC peer (no delivery).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{json, Value};
use std::{
    ffi::CString,
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::{tempdir, TempDir};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
    process::Command,
    time::timeout,
};

struct Rig(TempDir);

impl Rig {
    fn new() -> Self {
        Self(tempdir().unwrap())
    }

    fn root(&self) -> PathBuf {
        self.0.path().join(".data/atm-chat/shared")
    }

    async fn request(&self, method: &str, args: &[&str]) -> (Value, String) {
        let socket_dir = tempdir().unwrap();
        let socket = socket_dir.path().join("rpc.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let peer = async {
            let (mut read, mut write) = loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, write) = stream.into_split();
                let mut read = BufReader::new(read);
                let mut hello = String::new();
                if read.read_line(&mut hello).await.unwrap() != 0 {
                    assert_eq!(
                        serde_json::from_str::<Value>(&hello).unwrap()["type"],
                        "connect"
                    );
                    break (read, write);
                } // Empty connection is the startup probe.
            };
            let hello = json!({"type":"connected","protocol_version":{"major":1,"minor":1},"client_id":"test","methods":[method]});
            write
                .write_all(format!("{hello}\n").as_bytes())
                .await
                .unwrap();
            let mut line = String::new();
            assert_ne!(read.read_line(&mut line).await.unwrap(), 0);
            let request = serde_json::from_str::<Value>(&line).unwrap();
            assert_eq!(request["method"], method);
            let result = match method {
                "channel.post" => {
                    json!({"seq":17,"post_id":"m17","channel":"demo","thread":null,"mentions":[],"woke":[],"unavailable":[],"route":"none","unresolved":[]})
                }
                "msg.send" => json!({"message_id":"m17"}),
                "channel.edit" | "channel.remove" => json!({"seq":18,"post_id":"m17"}),
                _ => panic!("unexpected method {method}"),
            };
            let reply = json!({"type":"response","id":request["id"],"result":result});
            write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            (request["params"].clone(), result)
        };
        let mut cli = Command::new(env!("CARGO_BIN_EXE_atm"));
        let cli = cli
            .args(args)
            .args(["--format", "json"])
            .current_dir(self.0.path())
            .env_clear()
            .env("HOME", self.0.path())
            .env("XDG_DATA_HOME", self.0.path().join(".data"))
            .env("XDG_CONFIG_HOME", self.0.path().join("config"))
            .env("ATM_STATE_DIR", self.0.path().join("state"))
            .env("ATM_SOCKET", socket)
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .kill_on_drop(true);
        let (output, (params, result)) = timeout(Duration::from_secs(60), async {
            tokio::join!(cli.output(), peer)
        })
        .await
        .expect("CLI and private RPC peer must finish");
        let output = output.unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            result
        );
        (params, String::from_utf8(output.stderr).unwrap())
    }
}

// Break: no rewrite, a live reference instead of a snapshot, predictable clobber,
// publication outside the opted-in subtree, overbroad export, or public permissions.
#[tokio::test]
async fn owner_post_rewrites_only_the_named_file_to_a_private_snapshot() {
    let rig = Rig::new();
    let root = rig.root();
    fs::create_dir_all(&root).unwrap();
    let dir = rig.0.path().join(".private");
    fs::create_dir(&dir).unwrap();
    let leaf = dir.join(".build notes.MD");
    fs::write(&leaf, b"first snapshot\n").unwrap();
    fs::write(dir.join("neighbor.md"), b"not attached").unwrap();
    let args = [
        "post",
        "--to",
        "owner",
        "--body",
        "report",
        "--attach",
        ".private/.build notes.MD",
    ];
    let (first, err) = rig.request("channel.post", &args).await;
    assert!(err.is_empty(), "{err}");
    assert_eq!(first["to"], "owner");
    let copy = Path::new(first["attachments"][0].as_str().unwrap());
    assert!(copy.starts_with(&root) && copy.is_absolute(), "{copy:?}");
    assert_eq!(copy.file_name().unwrap(), "build_notes.MD");
    let parent = copy.parent().unwrap();
    let (millis, nonce) = parent
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .split_once('-')
        .unwrap();
    assert!(millis.parse::<u64>().unwrap() > 0 && !nonce.is_empty());
    assert_eq!(
        fs::metadata(parent).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(copy).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read_dir(parent).unwrap().count(), 1);
    fs::write(&leaf, b"second snapshot\n").unwrap();
    let (second, _) = rig.request("channel.post", &args).await;
    let next = Path::new(second["attachments"][0].as_str().unwrap());
    assert_ne!(copy, next);
    fs::remove_file(leaf).unwrap();
    assert_eq!(fs::read(copy).unwrap(), b"first snapshot\n");
    assert_eq!(fs::read(next).unwrap(), b"second snapshot\n");
}

// Break: any non-owner or code/qualified mention becomes an implicit export,
// or the legacy direct send and explicit channel forms fail to copy.
#[tokio::test]
async fn copying_requires_explicit_owner_addressing() {
    let rig = Rig::new();
    fs::create_dir_all(rig.root()).unwrap();
    fs::write(rig.0.path().join("note.md"), "fixture").unwrap();
    for (method, mut args, should_copy) in [
        (
            "channel.post",
            vec![
                "post",
                "--channel",
                "demo",
                "--body",
                "report",
                "--tag",
                "owner",
            ],
            true,
        ),
        (
            "channel.post",
            vec!["post", "--channel", "demo", "--body", "For @owner."],
            true,
        ),
        (
            "channel.post",
            vec!["post", "--channel", "demo", "--body", "`@owner` only"],
            false,
        ),
        (
            "channel.post",
            vec!["post", "--channel", "demo", "--body", "~~~\n@owner\n~~~"],
            false,
        ),
        (
            "channel.post",
            vec!["post", "--channel", "demo", "--body", "For @demo/owner"],
            false,
        ),
        (
            "channel.post",
            vec!["post", "--channel", "demo", "--body", "project post"],
            false,
        ),
        (
            "channel.post",
            vec!["post", "--reply", "m5", "--body", "untagged reply"],
            false,
        ),
        (
            "channel.post",
            vec!["post", "--to", "demo/worker", "--body", "direct note"],
            false,
        ),
        (
            "msg.send",
            vec!["msg", "send", "--to", "owner", "--body", "legacy"],
            true,
        ),
        (
            "msg.send",
            vec!["msg", "send", "--to", "demo/worker", "--body", "For @owner"],
            false,
        ),
    ] {
        args.extend(["--attach", "note.md"]);
        let before = fs::read_dir(rig.root()).unwrap().count();
        let (params, err) = rig.request(method, &args).await;
        assert!(err.is_empty(), "{args:?}: {err}");
        let sent = Path::new(params["attachments"][0].as_str().unwrap());
        if should_copy {
            assert!(sent.starts_with(rig.root()), "{args:?}: {sent:?}");
            assert_eq!(fs::read(sent).unwrap(), b"fixture");
        } else {
            assert_eq!(sent, Path::new("note.md"), "{args:?}");
        }
        assert_eq!(
            fs::read_dir(rig.root()).unwrap().count(),
            before + usize::from(should_copy),
            "{args:?}"
        );
    }
    for (method, args) in [
        (
            "channel.edit",
            vec!["post", "--edit", "m17", "--body", "For @owner"],
        ),
        ("channel.remove", vec!["post", "--remove", "m17"]),
    ] {
        let (params, _) = rig.request(method, &args).await;
        assert_eq!(params["post"], "m17");
        assert!(params.get("attachments").is_none());
    }
}

// Break: special, symlink, over-cap or inconsistent-length inputs get exported,
// or a rejected slot changes the good neighbour or result. Exit is the FIFO fence.
#[tokio::test]
async fn failed_sources_keep_the_original_slots_and_do_not_stop_the_post() {
    let rig = Rig::new();
    let cwd = rig.0.path();
    fs::create_dir_all(rig.root()).unwrap();
    let fifo = CString::new(cwd.join("pipe").as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: the CString stores a live, NUL-terminated path to a private fixture.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    fs::create_dir(cwd.join("directory")).unwrap();
    fs::write(cwd.join("good.md"), "good").unwrap();
    symlink(cwd.join("good.md"), cwd.join("symlink")).unwrap();
    fs::File::create(cwd.join("oversize"))
        .unwrap()
        .set_len(32 * 1024 * 1024 + 1)
        .unwrap();
    let (params, err) = rig
        .request(
            "msg.send",
            &[
                "msg",
                "send",
                "--to",
                "owner",
                "--body",
                "files",
                "--attach",
                "pipe",
                "--attach",
                "good.md",
                "--attach",
                "directory",
                "--attach",
                "symlink",
                "--attach",
                "oversize",
                "--attach",
                "/proc/self/status",
            ],
        )
        .await;
    let sent = params["attachments"].as_array().unwrap();
    assert_eq!(sent.len(), 6);
    assert_eq!(sent[0], "pipe");
    assert_eq!(
        sent[2..],
        [
            json!("directory"),
            json!("symlink"),
            json!("oversize"),
            json!("/proc/self/status")
        ]
    );
    let copy = Path::new(sent[1].as_str().unwrap());
    assert!(copy.starts_with(rig.root()), "{copy:?}");
    assert_eq!(fs::read(copy).unwrap(), b"good");
    assert_eq!(fs::read_dir(rig.root()).unwrap().count(), 1);
    assert_eq!(err.lines().count(), 5, "{err}");
    assert!(
        err.lines().any(|line| line.contains("/proc/self/status")
            && line.contains("source changed during copy")),
        "{err}"
    );
}

// Break: rewriting an attachment or creating a snapshot through a data-home alias.
#[tokio::test]
async fn symlinked_data_home_keeps_the_attachment_and_warns_once() {
    let rig = Rig::new();
    let dir = rig.0.path();
    let data = dir.join("data-target");
    let shared = data.join("atm-chat/shared");
    fs::create_dir_all(&shared).unwrap();
    symlink(&data, dir.join(".data")).unwrap();
    fs::write(dir.join("note.md"), "fixture").unwrap();
    let (params, err) = rig
        .request(
            "msg.send",
            &[
                "msg", "send", "--to", "owner", "--body", "files", "--attach", "note.md",
            ],
        )
        .await;
    assert_eq!(params["attachments"], json!(["note.md"]));
    assert_eq!(fs::read_dir(&shared).unwrap().count(), 0);
    assert_eq!(
        err.lines().collect::<Vec<_>>(),
        ["warning: attachment copy: shared directory must be canonical"]
    );
}

// Break: creating opt-in state implicitly or copying a previously shared path.
#[tokio::test]
async fn absent_or_already_shared_never_copies() {
    let rig = Rig::new();
    fs::write(rig.0.path().join("note.md"), "fixture").unwrap();
    let (params, err) = rig
        .request(
            "msg.send",
            &[
                "msg", "send", "--to", "owner", "--body", "files", "--attach", "note.md",
            ],
        )
        .await;
    assert_eq!(params["attachments"], json!(["note.md"]));
    assert!(err.is_empty() && !rig.root().exists());
    fs::create_dir_all(rig.root()).unwrap();
    let already = rig.root().join("existing.md");
    fs::write(&already, "already shared").unwrap();
    let (params, err) = rig
        .request(
            "channel.post",
            &[
                "post",
                "--to",
                "owner",
                "--body",
                "files",
                "--attach",
                already.to_str().unwrap(),
            ],
        )
        .await;
    assert_eq!(params["attachments"], json!([already]));
    assert_eq!(fs::read_dir(rig.root()).unwrap().count(), 1);
    assert!(err.is_empty());
}

// Break: a lexical prefix alone mistakes a path to an adjacent source for a
// file already in the share. This is a sender-side path, not an HTTP request.
#[tokio::test]
async fn source_beside_share_is_copied_even_with_shared_prefix() {
    let rig = Rig::new();
    let root = rig.root();
    fs::create_dir_all(&root).unwrap();
    let path = root.join("../notes.md");
    fs::write(&path, b"adjacent source").unwrap();
    let (params, err) = rig
        .request(
            "msg.send",
            &[
                "msg",
                "send",
                "--to",
                "owner",
                "--body",
                "notes",
                "--attach",
                path.to_str().unwrap(),
            ],
        )
        .await;
    assert!(err.is_empty(), "{err}");
    let sent = Path::new(params["attachments"][0].as_str().unwrap());
    assert_ne!(sent, path);
    assert!(sent.starts_with(&root));
    assert_eq!(fs::read(sent).unwrap(), b"adjacent source");
}
