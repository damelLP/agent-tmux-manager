//! Offline policy for one pinned external conversation. No connector, I/O or local owner authority.
//!
//! A future trusted boundary must pin opaque IDs out of band, normalize event kind, authenticate
//! the distinct correspondent, verify freshness, and supply a known epoch watermark and positive
//! fencing evidence for each cutover. These inputs are facts to the policy, not proof it verifies.
//! Keep one authoritative instance per endpoint; never reuse an epoch or resume this memory-only
//! deduplication after a restart. Quiesce before changing the binding or when its validity is lost.
//!
//! An external note is untrusted text, not approval. A reply is an intent, not permission to send
//! later: a future boundary must fence in-flight work and revalidate at dispatch. This slice does
//! not demonstrate provider behavior, runtime isolation, durable replay protection or delivery.
//!
//! A local note cannot be used as a reply reference:
//! ```compile_fail
//! use atm_external_channels::{Policy, ReplySummary};
//! fn local(policy: &mut Policy, note: &str) {
//!     let _ = policy.reply(note, ReplySummary::Receipt);
//! }
//! ```
//! Even a valid external note cannot export an arbitrary string:
//! ```compile_fail
//! use atm_external_channels::{ExternalNote, Policy};
//! fn echo(policy: &mut Policy, note: &ExternalNote) {
//!     let _ = policy.reply(note, note.untrusted_body());
//! }
//! ```

pub mod journal;

use std::collections::BTreeMap;
use std::fmt;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ExternalId(pub String);

impl ExternalId {
    fn valid(&self, max: usize) -> bool {
        !self.0.is_empty()
            && self.0.len() <= max
            && !self.0.chars().any(|c| c.is_whitespace() || c.is_control())
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Epoch(pub u64);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Endpoint {
    pub medium: ExternalId,
    pub account: ExternalId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Binding {
    pub endpoint: Endpoint,
    pub peer: ExternalId,
    pub conversation: ExternalId,
}

impl Binding {
    fn valid(&self, max: usize) -> bool {
        [
            &self.endpoint.medium,
            &self.endpoint.account,
            &self.peer,
            &self.conversation,
        ]
        .into_iter()
        .all(|id| id.valid(max))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Correlation {
    pub binding: Binding,
    pub epoch: Epoch,
    pub message: ExternalId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub id_bytes: usize,
    pub body_bytes: usize,
    pub records: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EventKind {
    OriginalDirectText,
    Ineligible,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerEvidence {
    Authenticated,
    Unknown,
    Ambiguous,
    Rebound,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Freshness {
    Fresh,
    Stale,
    Unknown,
}

pub struct Event<'a> {
    pub correlation: Correlation,
    pub kind: EventKind,
    pub peer: PeerEvidence,
    pub freshness: Freshness,
    pub body: &'a str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Responder {
    Previous,
    Assistant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Activation {
    pub responder: Responder,
    pub epoch: Epoch,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Fence {
    Unconfirmed,
    Confirmed {
        retired: Activation,
        endpoint: Endpoint,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplySummary {
    Receipt,
}

pub struct ExternalNote {
    correlation: Correlation,
    body: String,
}

impl ExternalNote {
    #[must_use]
    pub fn destination(&self) -> &'static str {
        "org/assistant"
    }

    #[must_use]
    pub fn correlation(&self) -> &Correlation {
        &self.correlation
    }

    #[must_use]
    pub fn untrusted_body(&self) -> &str {
        &self.body
    }
}

pub struct ExternalReply {
    correlation: Correlation,
    summary: ReplySummary,
}

impl ExternalReply {
    #[must_use]
    pub fn correlation(&self) -> &Correlation {
        &self.correlation
    }

    #[must_use]
    pub fn text(&self) -> &'static str {
        match self.summary {
            ReplySummary::Receipt => "Received.",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidLimits,
    InvalidId,
    InvalidBody,
    SelfPeer,
    MissingEpoch,
    Inactive,
    NotQuiesced,
    WrongEpoch,
    UnconfirmedFence,
    Ineligible,
    UntrustedPeer,
    NotFresh,
    WrongBinding,
    Duplicate,
    AtCapacity,
    MissingAdmission,
    AlreadyReplied,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "external channel policy: {self:?}")
    }
}

impl std::error::Error for Error {}

enum Mode {
    Active(Activation),
    Neither { retired: Activation },
}

pub struct Policy {
    binding: Binding,
    limits: Limits,
    mode: Mode,
    // One endpoint/conversation binding and epoch can own this table at a time.
    records: BTreeMap<ExternalId, bool>,
}

impl Policy {
    /// Start with the previous responder only. Without a known epoch watermark, do not start.
    pub fn new(
        binding: Binding,
        limits: Limits,
        previous_epoch: Option<Epoch>,
    ) -> Result<Self, Error> {
        let epoch = previous_epoch.ok_or(Error::MissingEpoch)?;
        if limits.id_bytes == 0 || limits.body_bytes == 0 || limits.records == 0 {
            return Err(Error::InvalidLimits);
        }
        if !binding.valid(limits.id_bytes) {
            return Err(Error::InvalidId);
        }
        if binding.peer == binding.endpoint.account {
            return Err(Error::SelfPeer);
        }
        let mode = Mode::Active(Activation {
            responder: Responder::Previous,
            epoch,
        });
        Ok(Self {
            binding,
            limits,
            mode,
            records: BTreeMap::new(),
        })
    }

    #[must_use]
    pub fn active(&self) -> Option<Activation> {
        match self.mode {
            Mode::Active(activation) => Some(activation),
            Mode::Neither { .. } => None,
        }
    }

    /// Disable admission and replies immediately, before any attempt to fence the retiring side.
    pub fn quiesce(&mut self) -> Result<Activation, Error> {
        let retired = self.active().ok_or(Error::Inactive)?;
        self.mode = Mode::Neither { retired };
        self.records.clear();
        Ok(retired)
    }

    /// Explicitly activate the other side. An unproven fence leaves both sides off.
    pub fn activate(&mut self, epoch: Epoch, fence: Fence) -> Result<Activation, Error> {
        let Mode::Neither { retired } = self.mode else {
            return Err(Error::NotQuiesced);
        };
        if !matches!(fence, Fence::Confirmed { retired: proof, endpoint }
            if proof == retired && endpoint == self.binding.endpoint)
        {
            return Err(Error::UnconfirmedFence);
        }
        if epoch <= retired.epoch {
            return Err(Error::WrongEpoch);
        }
        let responder = match retired.responder {
            Responder::Previous => Responder::Assistant,
            Responder::Assistant => Responder::Previous,
        };
        let activation = Activation { responder, epoch };
        self.mode = Mode::Active(activation);
        Ok(activation)
    }
    fn check_current(&self, correlation: &Correlation) -> Result<(), Error> {
        let Some(Activation {
            responder: Responder::Assistant,
            epoch,
        }) = self.active()
        else {
            return Err(Error::Inactive);
        };
        if correlation.epoch != epoch {
            return Err(Error::WrongEpoch);
        }
        if correlation.binding != self.binding {
            return Err(Error::WrongBinding);
        }
        Ok(())
    }

    pub fn admit(&mut self, event: Event<'_>) -> Result<ExternalNote, Error> {
        let Event {
            correlation,
            kind,
            peer,
            freshness,
            body,
        } = event;
        if kind != EventKind::OriginalDirectText {
            return Err(Error::Ineligible);
        }
        if peer != PeerEvidence::Authenticated {
            return Err(Error::UntrustedPeer);
        }
        if freshness != Freshness::Fresh {
            return Err(Error::NotFresh);
        }
        self.check_current(&correlation)?;
        // The full binding already matched the validated pin.
        if !correlation.message.valid(self.limits.id_bytes) {
            return Err(Error::InvalidId);
        }
        if body.len() > self.limits.body_bytes || body.trim().is_empty() {
            return Err(Error::InvalidBody);
        }
        if self.records.contains_key(&correlation.message) {
            return Err(Error::Duplicate);
        }
        if self.records.len() >= self.limits.records {
            return Err(Error::AtCapacity);
        }
        self.records.insert(correlation.message.clone(), false);
        Ok(ExternalNote {
            correlation,
            body: body.to_owned(),
        })
    }
    /// Consume the single reply allowance of a note still admitted by this activation.
    pub fn reply(
        &mut self,
        note: &ExternalNote,
        summary: ReplySummary,
    ) -> Result<ExternalReply, Error> {
        self.check_current(&note.correlation)?;
        let replied = self
            .records
            .get_mut(&note.correlation.message)
            .ok_or(Error::MissingAdmission)?;
        if *replied {
            return Err(Error::AlreadyReplied);
        }
        *replied = true;
        Ok(ExternalReply {
            correlation: note.correlation.clone(),
            summary,
        })
    }
}
