//! A held spell counts time with work to deliver and no delivery progress.

use super::{delivery, FiringNotice, Worker};
use crate::{
    daemon::watch,
    incident::{Incident, Kind},
    procid::own_login,
};
use atm_core::{address::Address, id::MessageId};
use serde::{Deserialize, Serialize};
use std::io;

pub(super) const HELD_MS: u64 = 15 * 60 * 1_000;
const RETRY_MS: u64 = 60 * 1_000;

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(super) struct Spell {
    since: u64,
    noticed: bool,
}

impl Worker {
    pub(super) fn delivery_progress(&mut self) {
        self.state.held = None;
        self.delivery_refusal = None;
        self.held_retry_at = 0;
    }

    fn is_held_candidate(&self, id: MessageId) -> bool {
        match self.ctx.store.held_candidate(id) {
            Some(false) => true,
            Some(true) => self
                .ctx
                .store
                .get(&id)
                .is_some_and(|m| self.ctx.firings.wanted(&m)),
            None => false,
        }
    }

    fn has_held_candidate(&self) -> bool {
        self.state
            .tracker
            .untaken_wakes()
            .any(|id| self.is_held_candidate(id))
    }

    /// A schedule can stop wanting its last firing between worker ticks. End its spell
    /// before admitting fresh work, even if dispatch hasn't pruned the old firing yet.
    pub(super) fn before_new_delivery(&mut self) {
        if self.state.held.is_some() && !self.has_held_candidate() {
            self.delivery_progress();
        }
    }

    pub(super) fn observe_delivery(&mut self, now: u64) -> io::Result<()> {
        let Some(seat) = self.seat.clone() else {
            return Ok(());
        };
        if !self.has_held_candidate() {
            if self.state.held.is_some() {
                self.delivery_progress();
                self.checkpoint()?;
            }
            return Ok(());
        }
        let Some(held) = self.state.held else {
            self.state.held = Some(Spell {
                since: now,
                noticed: false,
            });
            return self.checkpoint();
        };
        if held.noticed || now.saturating_sub(held.since) < HELD_MS || now < self.held_retry_at {
            return Ok(());
        }
        // The checkpoint already has `since`. If atmd exits after the message append
        // but before saving `noticed`, the identical incident key finds the notice in history.
        let incident = Incident {
            at: held.since + HELD_MS,
            seat: seat.clone(),
            kind: Kind::HeldDelivery,
        };
        let result = watch::seat_lead(&self.ctx.paths, &seat)
            .or_else(|| own_login().map(Address::Person))
            .ok_or_else(|| io::Error::other("no lead or owner login"))
            .and_then(|to| {
                delivery::tell_incident(
                    &self.ctx,
                    &self.me,
                    FiringNotice {
                        to,
                        reply_to: None,
                        body: format!(
                            "Delivery to seat {seat} has been held for at least 15 minutes: {}.",
                            self.held_reason()
                        ),
                    },
                    incident,
                )
            });
        if let Err(error) = result {
            eprintln!("atmd: cannot record held delivery for seat {seat}: {error}");
            self.held_retry_at = now.saturating_add(RETRY_MS);
            return Ok(());
        }
        self.state.held = Some(Spell {
            noticed: true,
            ..held
        });
        self.checkpoint()
    }

    fn held_reason(&self) -> &'static str {
        // Report only what the delivery path can observe, never a harness error or message body.
        if self.state.parked.is_some() {
            "the harness is waiting for a login after a usage limit"
        } else if self.state.tracker.hold().is_some() {
            "delivery is held after an interrupt"
        } else if !self.state.pipe.pending.is_empty() {
            "input is waiting to be written to the harness pipe"
        } else if self.delivery_refusal.is_some_and(|id| {
            self.state
                .tracker
                .untaken_wakes()
                .any(|pending| pending == id)
        }) {
            "the harness refused input"
        } else if self.state.tracker.open() {
            "the harness is busy"
        } else if self
            .dialect
            .session()
            .is_some_and(|session| !session.opened())
        {
            "the harness session has not opened"
        } else {
            "the harness has not taken the waiting input"
        }
    }
}
