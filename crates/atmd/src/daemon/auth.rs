//! Who opened an RPC connection, and what an agent caller may do. A person may do all of it.
//! A turn started from a paired install loses manage access to other seats, may not change schedules,
//! and may not send to a third install. This is a property of the turn, not the caller's grants.
//!
//! An agent is held to three rules. They answer different questions, so each is its own function and none is
//! built from another: what holds for one does not follow for the next.
//!
//! - **Start** ([`Caller::authorize_start`]): what a new agent may be given. No more than the caller has itself
//!   (sandbox design, goal 7). The caller's record bounds the grants resolved for the start, in `start` and in
//!   the seat commands, through `atm_sandbox`. A seated manager may start seats below it, or any seat if it has no lead.
//! - **Stop and interrupt** ([`Caller::authorize_stop`], [`Caller::authorize_interrupt`]): who may manage a
//!   running agent. A person can manage anyone; a `manage` agent can manage seats below it and throwaways it
//!   or those seats started. An agent can always stop itself.
//! - **Read** ([`Caller::authorize_read`]): what a trace may show its reader. Bounded, since a trace shows what the
//!   target's tools read.
//!
//! Schedules have their own rule, with the scheduler: a seat changes its own, and a `manage` seat can also
//! change those below it.

use super::{
    agent::{AgentRun, Live, TurnOrigin},
    refused, Daemon,
};
use crate::seats::SeatStore;
use atm_core::{
    address::Address,
    id::ValidId,
    registry::{Record, Starter},
};
use atm_protocol::WireError;
use std::sync::PoisonError;

#[derive(Debug)]
pub enum Caller {
    Person(ValidId),
    /// The verified run record, and why the caller is fenced, if it is.
    Agent(Box<Record>, Option<Fence>),
}

#[derive(Debug)]
pub enum Fence {
    ReceivedFrom(ValidId),
    NoLiveRun,
}

impl Caller {
    pub fn address(&self) -> Address {
        match self {
            Self::Person(name) => Address::Person(name.to_string()),
            Self::Agent(record, _) => Address::Agent(record.id.to_string()),
        }
    }

    pub(super) fn can_manage(&self) -> bool {
        match self {
            Self::Person(_) => true,
            Self::Agent(record, peer) => peer.is_none() && manage_granted(record),
        }
    }

    /// Managers ordinarily see all schedules. A fenced manager must explicitly ask for its own seat.
    pub(super) fn authorize_schedule_list(&self, requested: Option<&str>) -> Result<(), WireError> {
        if let Self::Agent(record, Some(fence)) = self {
            if manage_granted(record)
                && !record
                    .seat
                    .as_ref()
                    .is_some_and(|own| requested == Some(own.as_str()))
            {
                return Err(fenced(fence));
            }
        }
        Ok(())
    }

    /// The list has already determined this request names schedules outside the caller's own seat.
    pub(super) fn other_schedules_refusal(&self) -> WireError {
        match self {
            Self::Agent(record, Some(peer)) if manage_granted(record) => fenced(peer),
            _ => refused("a seat sees only its own schedules"),
        }
    }

    pub(super) fn authorize_schedule_change(&self) -> Result<(), WireError> {
        match self {
            Self::Agent(_, Some(peer)) => Err(fenced(peer)),
            _ => Ok(()),
        }
    }

    pub(super) fn authorize_send(&self, to: &Address) -> Result<(), WireError> {
        match (self, to) {
            (Self::Agent(_, Some(fence)), Address::Remote(to)) => match fence {
                Fence::ReceivedFrom(peer) if to.peer() == peer.as_str() => Ok(()),
                _ => Err(fenced(fence)),
            },
            _ => Ok(()),
        }
    }

    /// A person (`None`), or the record of a `manage` agent, which bounds what it starts and what seats it makes.
    pub(super) fn manager(&self, what: &str) -> Result<Option<&Record>, WireError> {
        match self {
            Self::Person(_) => Ok(None),
            Self::Agent(record, None) if manage_granted(record) => Ok(Some(record)),
            Self::Agent(record, Some(peer)) if manage_granted(record) => Err(fenced(peer)),
            Self::Agent(record, _) => Err(refused(format!(
                "{} is not allowed to manage {what}",
                record.id
            ))),
        }
    }

    /// Start. `Some` is the caller's record, which bounds the start. Only a person can supply raw harness ARGS.
    pub(super) fn authorize_start(&self, args: &[String]) -> Result<Option<&Record>, WireError> {
        let manager = self.manager("agents")?;
        if manager.is_some() && !args.is_empty() {
            return Err(refused(
                "agent callers cannot pass raw harness arguments; use --model and --effort instead",
            ));
        }
        Ok(manager)
    }

    /// An agent can always stop itself, even without `manage`.
    pub(super) fn authorize_stop(&self, d: &Daemon, target: &Record) -> Result<(), WireError> {
        if matches!(self, Self::Agent(record, _) if record.id == target.id) {
            return Ok(());
        }
        self.manager("agents")?;
        self.authorize_control(d, target)
    }

    /// Restart cannot shed the current turn's fence by replacing the caller's run.
    pub(super) fn authorize_restart(&self, d: &Daemon, target: &Record) -> Result<(), WireError> {
        if let Self::Agent(record, Some(fence)) = self {
            if record.id == target.id {
                return Err(fenced(fence));
            }
        }
        self.authorize_stop(d, target)
    }

    /// An agent cannot interrupt its own turn. Managing anyone else follows the same tree as stop.
    pub(super) fn authorize_interrupt(&self, d: &Daemon, target: &Record) -> Result<(), WireError> {
        match self {
            Self::Agent(record, _) if !manage_granted(record) => Err(refused(
                "only a person or a manage agent can interrupt an agent",
            )),
            Self::Agent(_, Some(peer)) => Err(fenced(peer)),
            _ => self.authorize_control(d, target),
        }
    }

    /// The caller is already a manager. Only legacy throwaways lack the information needed for scoped control.
    fn authorize_control(&self, d: &Daemon, target: &Record) -> Result<(), WireError> {
        let Self::Agent(manager, _) = self else {
            return Ok(());
        };
        let _tree = d.lock_seat_tree();
        let seats = SeatStore::new(d.config().paths.clone());
        let allowed = match (&target.seat, &target.started_by) {
            // A seated target has a lead chain regardless of when or by whom it started.
            (Some(seat), _) => manager
                .seat
                .as_ref()
                .is_some_and(|own| seats.is_above(own, seat)),
            (None, None) => true,
            (None, Some(Starter::Agent { id, seat: None })) => &manager.id == id,
            (
                None,
                Some(Starter::Agent {
                    seat: Some(seat), ..
                }),
            ) => manager
                .seat
                .as_ref()
                .is_some_and(|own| own == seat || seats.is_above(own, seat)),
            (None, Some(Starter::Person)) => {
                return Err(refused(format!(
                    "{} has no seat and was not started by an agent",
                    target.id
                )));
            }
        };
        allowed
            .then_some(())
            .ok_or_else(|| refused(format!("{} is not below you", target.id)))
    }

    /// Read `target`'s trace and its tool results: a person, or a `manage` agent for which all a trace can show
    /// is [`within`] what it may read itself.
    pub(super) fn authorize_read(&self, target: &Record) -> Result<(), WireError> {
        let Self::Agent(manager, peer) = self else {
            return Ok(());
        };
        if !manage_granted(manager) {
            return Err(refused(
                "only a person or a manage agent can read another agent's trace",
            ));
        }
        if let Some(peer) = peer.as_ref().filter(|_| manager.id != target.id) {
            return Err(fenced(peer));
        }
        if manager.unboxed {
            return Ok(());
        }
        if target.unboxed {
            return Err(refused(format!(
                "you cannot read {}'s unboxed trace",
                target.id
            )));
        }
        within(manager, target)
            .map_err(|why| refused(format!("you cannot read {}'s trace: {why}", target.id)))
    }

    /// Status in full (folder, sender, hold, context) of every agent: a person, or a `manage` agent. Every other
    /// agent sees of its peers only what `atm list` prints (interaction design, goal 9).
    pub(super) fn sees_full_status(&self) -> bool {
        self.can_manage()
    }

    /// Only a full agent stream needs a live guard; a reduced stream does not gain fields.
    pub(super) fn status_run(&self, d: &Daemon) -> Result<Option<AgentRun>, WireError> {
        match self {
            Self::Agent(record, None) if manage_granted(record) => match verified_run(d, record) {
                Some(run) => Ok(Some(run)),
                None if cannot_receive(record) => Ok(None),
                None => Err(fenced(&Fence::NoLiveRun)),
            },
            _ => Ok(None),
        }
    }
}

fn verified_run(d: &Daemon, record: &Record) -> Option<AgentRun> {
    d.router()
        .agent(&record.id)
        .filter(|run| run.run() == record.launcher)
}

/// Only an intrinsically dialectless harness is exempt. A live launcher may outlast a daemon
/// which supported a now-disabled or unknown harness, and may still be processing a received turn.
fn cannot_receive(record: &Record) -> bool {
    matches!(
        atm_core::harness::Harness::parse(&record.harness),
        Ok(atm_core::harness::Harness::Codex)
    )
}

fn live_fence(live: &Live) -> Option<Fence> {
    if live.gone {
        return Some(Fence::NoLiveRun);
    }
    match &live.origin {
        TurnOrigin::Local => None,
        TurnOrigin::Unknown => Some(Fence::NoLiveRun),
        TurnOrigin::Received(peer) => Some(Fence::ReceivedFrom(peer.clone())),
    }
}

/// The current fence of the verified launcher, not a later generation with the same seat name.
/// It tracks received wakes, not data the agent chose to read itself (for example through history).
pub(super) fn agent_fence(d: &Daemon, record: &Record) -> Option<Fence> {
    let Some(run) = verified_run(d, record) else {
        return (!cannot_receive(record)).then_some(Fence::NoLiveRun);
    };
    let live = run.live().lock().unwrap_or_else(PoisonError::into_inner);
    live_fence(&live)
}

/// Capture at stream open, then require the same revision even after a fenced turn has ended.
pub(super) fn status_revision(live: &Live, expected: Option<u64>) -> Result<u64, WireError> {
    if let Some(fence) = live_fence(live) {
        return Err(fenced(&fence));
    }
    let revision = live.last_remote_turn.as_ref().map_or(0, |(n, _)| *n);
    if let Some((_, peer)) = live
        .last_remote_turn
        .as_ref()
        .filter(|_| expected.is_some_and(|old| old != revision))
    {
        return Err(fenced(&Fence::ReceivedFrom(peer.clone())));
    }
    Ok(revision)
}

fn manage_granted(record: &Record) -> bool {
    record.manage && record.grants.manage
}

fn fenced(fence: &Fence) -> WireError {
    match fence {
        Fence::ReceivedFrom(peer) => refused(format!(
            "this turn was started by a message from another atm install (`{peer}`), so atm refuses managing commands in it; \
             if your own owner or lead wants this done, they can ask you in a message of their own"
        )),
        Fence::NoLiveRun => refused("atm cannot verify this run's turn, so it refuses managing commands in it"),
    }
}

/// Whether all a trace can show of `target` is within what `manager` may read itself. Its grants bound the folders,
/// but not what the box mounts for a seat (its own notes and skills, private to it) nor what its MCPs return,
/// which no grant bounds: a manager reads an agent with no seat, or one in its own seat, whose MCPs it has too
/// *(chief, m700272)*. Nor its harness login folder, mounted in every box: a manager reads an agent whose login is
/// its own, the same harness with the same folder *(chief, m701486)*.
fn within(manager: &Record, target: &Record) -> Result<(), String> {
    // The target's *unmounted* login grants do not appear in its trace.
    let mut visible = target.grants.clone();
    visible.logins = None;
    atm_sandbox::check_subgrant(&manager.grants, &visible).map_err(|e| e.to_string())?;
    let login = |record: &Record| (record.grants.harness, record.grants.custom_auth_dir.clone());
    if login(target) != login(manager)
        || matches!((&manager.grants.active_login,&target.grants.active_login),(Some(a),Some(b)) if a!=b)
    {
        return Err(
            "it signs in with another harness login than yours, whose files a trace can show"
                .into(),
        );
    }
    if let Some(seat) = target
        .seat
        .as_ref()
        .filter(|seat| manager.seat.as_ref() != Some(*seat))
    {
        return Err(format!(
            "it sits in seat {seat}, whose own files and MCPs a trace can show"
        ));
    }
    match target.mcps.iter().find(|mcp| !manager.mcps.contains(mcp)) {
        Some(mcp) => Err(format!("it uses MCP {mcp}, which you do not")),
        None => Ok(()),
    }
}
