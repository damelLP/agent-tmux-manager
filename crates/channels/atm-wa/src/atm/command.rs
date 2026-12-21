//! The bridge's ATM subprocess surface. Callers choose a typed operation, not argv.

use std::{
    io,
    path::Path,
    process::{ExitStatus, Output, Stdio},
};

use tokio::process::{Child, Command};

use super::{Conversation, MessageId, SendAttachment};

#[derive(Clone, Copy)]
pub(super) enum Call<'a> {
    // Running bridge (history snapshots are also used by the owner's CLI).
    Send {
        agent: &'a str,
        person: Option<&'a str>,
        sent_at: Option<u64>,
        attach: Option<SendAttachment<'a>>,
    },
    HistoryFile {
        id: MessageId,
        path: &'a str,
        out: &'a Path,
    },
    History {
        thread: Conversation<'a>,
        follow: bool,
    },
    SeatShow(&'a str),
    // Owner-invoked `atm-wa person` only.
    PersonAdd {
        name: &'a str,
        agent: &'a str,
    },
    PersonRemove(&'a str),
}

impl Call<'_> {
    fn command(self, atm: &Path) -> Command {
        let mut command = Command::new(atm);
        command.kill_on_drop(true);
        match self {
            Self::Send {
                agent,
                person,
                sent_at,
                attach,
            } => {
                command.arg("send");
                if let Some(person) = person {
                    command.args(["--as", person]);
                }
                if let Some(sent_at) = sent_at {
                    command.arg("--sent-at").arg(sent_at.to_string());
                }
                match attach {
                    Some(SendAttachment::File(file)) => {
                        command.arg("--attach-file").arg(file);
                    }
                    Some(SendAttachment::Picture(file)) => {
                        command.arg("--attach").arg(file);
                    }
                    None => (),
                }
                command
                    .args(["--", agent])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    // Match Clap's plain diagnostic even if the owner forces color.
                    .env_remove("CLICOLOR_FORCE")
                    .env("NO_COLOR", "1");
            }
            Self::HistoryFile { id, path, out } => {
                command
                    .args(["history", "file"])
                    .arg(id.to_string())
                    .arg(path)
                    .arg("--out")
                    .arg(out)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
            }
            Self::History { thread, follow } => {
                command.arg("history").stdin(Stdio::null());
                if follow {
                    // Let the bridge handle terminal Ctrl-C before stopping the follower.
                    command
                        .arg("--follow")
                        .process_group(0)
                        .stdout(Stdio::piped());
                } else {
                    command.stderr(Stdio::null());
                }
                command.args(["--json", "--last", if follow { "50" } else { "1" }, "--"]);
                if thread.guest {
                    command.arg(thread.recipient);
                }
                command.arg(thread.agent);
            }
            Self::SeatShow(agent) => {
                command
                    .args(["seat", "show", agent, "--json"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
            }
            Self::PersonAdd { name, agent } => {
                command
                    .args(["person", "add", name, "--reach", agent])
                    .stdin(Stdio::null());
            }
            Self::PersonRemove(name) => {
                command
                    .args(["person", "remove", name])
                    .stdin(Stdio::null());
            }
        }
        #[cfg(test)]
        self.assert_pinned_argv(&command);
        command
    }

    pub(super) fn spawn(self, atm: &Path) -> io::Result<Child> {
        self.command(atm).spawn()
    }

    pub(super) async fn output(self, atm: &Path) -> io::Result<Output> {
        self.command(atm).output().await
    }

    pub(super) async fn status(self, atm: &Path) -> io::Result<ExitStatus> {
        self.command(atm).status().await
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    fn os_args(args: Vec<&str>) -> Vec<&OsStr> {
        args.into_iter().map(OsStr::new).collect()
    }

    impl Call<'_> {
        // Exhaustive on purpose: a new operation must be reviewed and pinned here.
        pub(super) fn assert_pinned_argv(self, command: &Command) {
            let timestamp;
            let id_string;
            let expected = match self {
                // Running bridge (both actor types, with and without the timestamp).
                Self::Send {
                    agent,
                    person,
                    sent_at,
                    attach,
                } => {
                    timestamp = sent_at.map(|stamp| stamp.to_string());
                    let prefix = match (person, timestamp.as_deref()) {
                        (None, None) => vec!["send"],
                        (Some(person), None) => vec!["send", "--as", person],
                        (None, Some(stamp)) => vec!["send", "--sent-at", stamp],
                        (Some(person), Some(stamp)) => {
                            vec!["send", "--as", person, "--sent-at", stamp]
                        }
                    };
                    let mut expected = os_args(prefix);
                    match attach {
                        Some(SendAttachment::File(file)) => {
                            expected.extend([OsStr::new("--attach-file"), file.as_os_str()])
                        }
                        Some(SendAttachment::Picture(file)) => {
                            expected.extend([OsStr::new("--attach"), file.as_os_str()])
                        }
                        None => (),
                    }
                    expected.extend(["--", agent].map(OsStr::new));
                    expected
                }
                Self::HistoryFile { id, path, out } => {
                    id_string = id.to_string();
                    let mut expected = os_args(vec!["history", "file", &id_string, path, "--out"]);
                    expected.push(out.as_os_str());
                    expected
                }
                Self::History {
                    thread:
                        Conversation {
                            agent,
                            recipient,
                            guest,
                        },
                    follow,
                } => os_args(match (follow, guest) {
                    (false, false) => vec!["history", "--json", "--last", "1", "--", agent],
                    (false, true) => {
                        vec!["history", "--json", "--last", "1", "--", recipient, agent]
                    }
                    (true, false) => {
                        vec!["history", "--follow", "--json", "--last", "50", "--", agent]
                    }
                    (true, true) => vec![
                        "history", "--follow", "--json", "--last", "50", "--", recipient, agent,
                    ],
                }),
                Self::SeatShow(agent) => os_args(vec!["seat", "show", agent, "--json"]),
                // Additional invocations from the owner-invoked person CLI only.
                Self::PersonAdd { name, agent } => {
                    os_args(vec!["person", "add", name, "--reach", agent])
                }
                Self::PersonRemove(name) => os_args(vec!["person", "remove", name]),
            };
            assert_eq!(command.as_std().get_args().collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn pins_the_running_bridge_atm_argv() {
        let atm = Path::new("fake atm");
        let agent = "helper";
        for person in [None, Some("@friend")] {
            for sent_at in [None, Some(123)] {
                for attach in [
                    None,
                    Some(SendAttachment::File(Path::new("/staging/report one.pdf"))),
                    Some(SendAttachment::Picture(Path::new("/staging/photo.jpg"))),
                ] {
                    let _ = Call::Send {
                        agent,
                        person,
                        sent_at,
                        attach,
                    }
                    .command(atm);
                }
            }
        }
        let _ = Call::HistoryFile {
            id: MessageId::parse("m123").unwrap(),
            path: "~/work/file one.pdf",
            out: Path::new("/staging/download"),
        }
        .command(atm);
        for (guest, recipient) in [(false, "@owner"), (true, "@friend")] {
            let thread = Conversation {
                agent,
                recipient,
                guest,
            };
            for follow in [false, true] {
                let _ = Call::History { thread, follow }.command(atm);
            }
        }
        let _ = Call::SeatShow(agent).command(atm);
    }

    #[test]
    fn pins_the_owner_cli_atm_argv() {
        let atm = Path::new("fake atm");
        let _ = Call::PersonAdd {
            name: "friend",
            agent: "helper",
        }
        .command(atm);
        let _ = Call::PersonRemove("friend").command(atm);
        // A changed owner or guest route uses the already-pinned history snapshot.
    }
}
