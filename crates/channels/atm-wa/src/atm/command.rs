//! The bridge's ATM subprocess surface. Callers choose a typed operation, not argv.

use std::{
    io,
    path::Path,
    process::{Output, Stdio},
};

use tokio::process::{Child, Command};

use super::Conversation;

#[derive(Clone, Copy)]
pub(super) enum Call<'a> {
    // Running bridge (history snapshots are also used by the owner's CLI).
    Send {
        agent: &'a str,
        person: Option<&'a str>,
        sent_at: Option<u64>,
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
            } => {
                command.arg("send");
                if let Some(person) = person {
                    command.args(["--as", person]);
                }
                if let Some(sent_at) = sent_at {
                    command.arg("--sent-at").arg(sent_at.to_string());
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
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Call<'_> {
        // Exhaustive on purpose: a new operation must be reviewed and pinned here.
        pub(super) fn assert_pinned_argv(self, command: &Command) {
            let timestamp;
            let expected = match self {
                // Running bridge (both actor types, with and without the timestamp).
                Self::Send {
                    agent,
                    person,
                    sent_at,
                } => {
                    timestamp = sent_at.map(|stamp| stamp.to_string());
                    match (person, timestamp.as_deref()) {
                        (None, None) => vec!["send", "--", agent],
                        (Some(person), None) => vec!["send", "--as", person, "--", agent],
                        (None, Some(stamp)) => vec!["send", "--sent-at", stamp, "--", agent],
                        (Some(person), Some(stamp)) => {
                            vec!["send", "--as", person, "--sent-at", stamp, "--", agent]
                        }
                    }
                }
                Self::History {
                    thread:
                        Conversation {
                            agent,
                            recipient,
                            guest,
                        },
                    follow,
                } => match (follow, guest) {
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
                },
                Self::SeatShow(agent) => vec!["seat", "show", agent, "--json"],
                // Additional invocations from the owner-invoked person CLI only.
                Self::PersonAdd { name, agent } => vec!["person", "add", name, "--reach", agent],
                Self::PersonRemove(name) => vec!["person", "remove", name],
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
                let _ = Call::Send {
                    agent,
                    person,
                    sent_at,
                }
                .command(atm);
            }
        }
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
