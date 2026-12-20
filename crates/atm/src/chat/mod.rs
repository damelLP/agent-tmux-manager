//! `atm chat`: agents, profile, talk and trace, each a program in its own tmux pane. They share the selected
//! agent through tmux. Everything shown comes from the daemon's socket.

pub(crate) mod agents;
mod app;
mod choices;
mod command;
mod copy;
mod emoji;
mod feed;
mod keys;
mod links;
pub(crate) mod markdown;
mod name_popup;
mod nvim;
mod panes;
mod picker;
mod picture;
mod profile;
mod run;
mod scratch;
mod seat_create;
mod seat_edit;
mod talk;
mod text;
mod tmux;
mod trace;
mod usage;
mod voice;
mod wav;

#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod replay;

pub use app::Kind;
pub use choices::run as choose;
pub(crate) use links::address as bare_address;
pub use name_popup::run as name_seat;
pub use panes::{focus, run_named, BUILT_IN};
pub use run::{layout, new_chat, part, person_only};
pub use text::{clock, elapsed, messages, now_ms, size};

use atm_protocol::{PeerHold, StatusLine, Work};

/// `atm status`'s line for a tmux status bar: `◐ 3 working  ● 1 blocked on you`.
pub fn status_line(status: &StatusLine) -> String {
    let working = status
        .agents
        .iter()
        .filter(|a| matches!(a.work, Work::Working { .. }))
        .count();
    let blocked = status
        .agents
        .iter()
        .filter(|a| !a.blocked.is_empty())
        .count()
        + status
            .peer_owed
            .values()
            .filter(|peer| !peer.blocked.is_empty())
            .count();
    let mut line = format!("◐ {working} working  ● {blocked} blocked on you");
    for (peer, hold) in &status.peer_holds {
        let reason = match hold {
            PeerHold::Starting { recipient } => format!("{recipient} is being started"),
            PeerHold::AtPeer => "delivery held at the peer".to_owned(),
            PeerHold::Unreachable { .. } => "unreachable".to_owned(),
            PeerHold::Unsupported => "does not take messages yet".to_owned(),
            PeerHold::LocalFailure => "delivery held by a local error".to_owned(),
            PeerHold::Unknown => "unknown delivery state (update atm)".to_owned(),
        };
        line.push_str(&format!("  {peer}: {reason}"));
    }
    for (from, owed) in &status.peer_owed {
        if owed.unseen > 0 {
            line.push_str(&format!("  {from}: {} unseen", owed.unseen));
        } else if !owed.blocked.is_empty() {
            line.push_str(&format!("  {from}: waiting on you"));
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use atm_protocol::{AgentStatus, PeerOwed};

    #[test]
    fn status_line_shows_holds_before_remote_sender_counts() {
        let status = StatusLine {
            peer_owed: [(
                "coder@south".into(),
                PeerOwed {
                    unseen: 1,
                    blocked: vec![],
                },
            )]
            .into(),
            peer_holds: [("south".into(), PeerHold::AtPeer)].into(),
            ..StatusLine::default()
        };
        assert_eq!(
            status_line(&status),
            "◐ 0 working  ● 0 blocked on you  south: delivery held at the peer  coder@south: 1 unseen"
        );
    }

    #[test]
    fn status_line_counts_working_and_blocked() {
        let agent = |id: &str, work: Work, blocked: Vec<String>| AgentStatus {
            id: id.into(),
            harness: "pi".into(),
            model: None,
            dir: None,
            summary: String::new(),
            work,
            context: None,
            context_tokens: None,
            context_window: None,
            interrupt: true,
            hold: None,
            blocked,
            unseen: 0,
            untaken: Vec::new(),
            lead: None,
            manage: false,
        };
        let busy = || Work::Working {
            since: 0,
            step: None,
            message: None,
            from: None,
            schedule: None,
        };
        let line = StatusLine {
            agents: vec![
                agent("a", busy(), vec![]),
                agent("b", busy(), vec!["m1".into(), "m2".into()]),
                agent("c", Work::Idle, vec![]),
            ],
            ..StatusLine::default()
        };
        assert_eq!(status_line(&line), "◐ 2 working  ● 1 blocked on you");
        assert_eq!(
            status_line(&StatusLine::default()),
            "◐ 0 working  ● 0 blocked on you"
        );
    }
}
