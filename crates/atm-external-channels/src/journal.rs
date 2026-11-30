//! Bounded custody journal metadata and historical validation. Journal bytes
//! never establish a current activation, fence proof, or permission to send.
//! Storage, trusted authorization, and the final post-commit eligibility
//! check belong to the custody caller; nothing here detects rollback.
//!
//! These types are distinct even at a Rust call site:
//! ```
//! use atm_external_channels::journal::{CustodyAuthorityRecord, TelemetryRecord};
//! fn inspect(_: CustodyAuthorityRecord) {}
//! fn reserved(_: TelemetryRecord) {}
//! inspect(CustodyAuthorityRecord::Closed);
//! ```
//! ```compile_fail,E0277
//! use atm_external_channels::journal::{CustodyAuthorityRecord, TelemetryRecord};
//! fn from_telemetry(row: TelemetryRecord) -> CustodyAuthorityRecord { row.into() }
//! ```
//! ```compile_fail,E0308
//! use atm_external_channels::journal::{CustodyAuthorityRecord, TelemetryRecord};
//! fn inspect(_: CustodyAuthorityRecord) {}
//! fn pass_telemetry(row: TelemetryRecord) { inspect(row); }
//! ```

use crate::{Epoch, ExternalId};
use serde::{Deserialize, Serialize};
use std::{fmt, ops::Range};

const FORMAT: u8 = 1;
const RECORD_BYTES: usize = 16 * 1024;
const SNAPSHOT_BYTES: usize = 64 * 1024;
const SNAPSHOT_RECORDS: usize = 6;
const REF_BYTES: usize = 128;

/// One durable metadata fact in a single activation's history, not an
/// authorization. References are opaque custody-side IDs, not proof material.
pub enum CustodyAuthorityRecord {
    Activated {
        epoch: Epoch,
        binding_ref: ExternalId,
        fence_ref: ExternalId,
        opened_ms: u64,
        expires_ms: u64,
    },
    Consumed {
        occurrence: ExternalId,
        at_ms: u64,
    },
    HandedOff {
        occurrence: ExternalId,
        outbound: ExternalId,
        at_ms: u64,
    },
    Outcome {
        outbound: ExternalId,
        outcome: CustodyOutcome,
    },
    Closed,
    Abandoned {
        outbound: ExternalId,
    },
}

/// A server outcome, never a finding about recipient delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CustodyOutcome {
    ServerAccepted,
    ServerRejected,
    Unknown,
}

/// A phase recorded in historical evidence, not current liveness.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CustodyPhase {
    Empty,
    Open,
    Consumed,
    HandedOff,
    Settled,
    Closed,
    Abandoned,
}

/// Read-only facts about a validated history. An open history cannot create
/// a live activation; restart is always terminal at the custody boundary.
pub struct CustodySnapshot {
    phase: CustodyPhase,
    outcome: Option<CustodyOutcome>,
}

/// Invalid or out-of-order journal metadata. No input values are logged.
#[derive(Debug)]
pub enum JournalError {
    TooLarge,
    InvalidRecord,
    InvalidSnapshot,
    InvalidTransition,
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "custody journal limit exceeded",
            Self::InvalidRecord => "invalid custody journal record",
            Self::InvalidSnapshot => "invalid custody journal snapshot",
            Self::InvalidTransition => "invalid custody journal transition",
        })
    }
}

impl std::error::Error for JournalError {}

/// Reserved separately from custody authority; carries no data or grant and
/// has no codec or conversion.
pub struct TelemetryRecord {
    _reserved: (),
}

// Keep Serde on the format-specific codec, not on the public record or its
// shared ID types. Decode into a typed map, never into a Value that would
// collapse duplicate keys before validation.
#[derive(Serialize, Deserialize)]
#[serde(remote = "Epoch")]
struct WireEpoch(u64);

#[derive(Serialize, Deserialize)]
#[serde(remote = "ExternalId")]
struct WireRef(String);

#[derive(Serialize)]
#[serde(remote = "CustodyOutcome", rename_all = "snake_case")]
enum WireOutcome {
    ServerAccepted,
    ServerRejected,
    Unknown,
}

fn decode_outcome<'de, D: serde::Deserializer<'de>>(d: D) -> Result<CustodyOutcome, D::Error> {
    // A derived enum decoder also accepts a unit variant in an object.
    match String::deserialize(d)?.as_str() {
        "server_accepted" => Ok(CustodyOutcome::ServerAccepted),
        "server_rejected" => Ok(CustodyOutcome::ServerRejected),
        "unknown" => Ok(CustodyOutcome::Unknown),
        _ => Err(serde::de::Error::custom("invalid custody outcome")),
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum WireRecord {
    Activated {
        format: u8,
        #[serde(with = "WireEpoch")]
        epoch: Epoch,
        #[serde(with = "WireRef")]
        binding_ref: ExternalId,
        #[serde(with = "WireRef")]
        fence_ref: ExternalId,
        opened_ms: u64,
        expires_ms: u64,
    },
    Consumed {
        format: u8,
        #[serde(with = "WireRef")]
        occurrence: ExternalId,
        at_ms: u64,
    },
    HandedOff {
        format: u8,
        #[serde(with = "WireRef")]
        occurrence: ExternalId,
        #[serde(with = "WireRef")]
        outbound: ExternalId,
        at_ms: u64,
    },
    Outcome {
        format: u8,
        #[serde(with = "WireRef")]
        outbound: ExternalId,
        #[serde(
            serialize_with = "WireOutcome::serialize",
            deserialize_with = "decode_outcome"
        )]
        outcome: CustodyOutcome,
    },
    Closed {
        format: u8,
    },
    Abandoned {
        format: u8,
        #[serde(with = "WireRef")]
        outbound: ExternalId,
    },
}

fn reference_ok(reference: &ExternalId) -> bool {
    (1..=REF_BYTES).contains(&reference.0.len())
        && reference
            .0
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
}

impl CustodyAuthorityRecord {
    fn check(&self) -> Result<(), JournalError> {
        let valid = match self {
            Self::Activated {
                epoch,
                binding_ref,
                fence_ref,
                opened_ms,
                expires_ms,
            } => {
                epoch.0 != 0
                    && opened_ms < expires_ms
                    && reference_ok(binding_ref)
                    && reference_ok(fence_ref)
            }
            Self::Consumed { occurrence, .. } => reference_ok(occurrence),
            Self::HandedOff {
                occurrence,
                outbound,
                ..
            } => reference_ok(occurrence) && reference_ok(outbound),
            Self::Outcome { outbound, .. } | Self::Abandoned { outbound } => reference_ok(outbound),
            Self::Closed => true,
        };
        valid.then_some(()).ok_or(JournalError::InvalidRecord)
    }

    /// Encode one deterministic bounded JSON object.
    pub fn encode(&self) -> Result<Vec<u8>, JournalError> {
        self.check()?;
        let format = FORMAT;
        let wire = match self {
            Self::Activated {
                epoch,
                binding_ref,
                fence_ref,
                opened_ms,
                expires_ms,
            } => WireRecord::Activated {
                format,
                epoch: *epoch,
                binding_ref: binding_ref.clone(),
                fence_ref: fence_ref.clone(),
                opened_ms: *opened_ms,
                expires_ms: *expires_ms,
            },
            Self::Consumed { occurrence, at_ms } => WireRecord::Consumed {
                format,
                occurrence: occurrence.clone(),
                at_ms: *at_ms,
            },
            Self::HandedOff {
                occurrence,
                outbound,
                at_ms,
            } => WireRecord::HandedOff {
                format,
                occurrence: occurrence.clone(),
                outbound: outbound.clone(),
                at_ms: *at_ms,
            },
            Self::Outcome { outbound, outcome } => WireRecord::Outcome {
                format,
                outbound: outbound.clone(),
                outcome: *outcome,
            },
            Self::Closed => WireRecord::Closed { format },
            Self::Abandoned { outbound } => WireRecord::Abandoned {
                format,
                outbound: outbound.clone(),
            },
        };
        let bytes = serde_json::to_vec(&wire).map_err(|_| JournalError::InvalidRecord)?;
        if bytes.len() > RECORD_BYTES {
            return Err(JournalError::TooLarge);
        }
        Ok(bytes)
    }

    /// Decode exactly one JSON object, with no permissive or legacy fallback.
    pub fn decode(bytes: &[u8]) -> Result<Self, JournalError> {
        if bytes.len() > RECORD_BYTES {
            return Err(JournalError::TooLarge);
        }
        let raw = std::str::from_utf8(bytes).map_err(|_| JournalError::InvalidRecord)?;
        if !raw
            .trim_start_matches([' ', '\t', '\n', '\r'])
            .starts_with('{')
        {
            return Err(JournalError::InvalidRecord);
        }
        let wire = serde_json::from_str(raw).map_err(|_| JournalError::InvalidRecord)?;
        let (format, record) = match wire {
            WireRecord::Activated {
                format,
                epoch,
                binding_ref,
                fence_ref,
                opened_ms,
                expires_ms,
            } => (
                format,
                Self::Activated {
                    epoch,
                    binding_ref,
                    fence_ref,
                    opened_ms,
                    expires_ms,
                },
            ),
            WireRecord::Consumed {
                format,
                occurrence,
                at_ms,
            } => (format, Self::Consumed { occurrence, at_ms }),
            WireRecord::HandedOff {
                format,
                occurrence,
                outbound,
                at_ms,
            } => (
                format,
                Self::HandedOff {
                    occurrence,
                    outbound,
                    at_ms,
                },
            ),
            WireRecord::Outcome {
                format,
                outbound,
                outcome,
            } => (format, Self::Outcome { outbound, outcome }),
            WireRecord::Closed { format } => (format, Self::Closed),
            WireRecord::Abandoned { format, outbound } => (format, Self::Abandoned { outbound }),
        };
        if format != FORMAT {
            return Err(JournalError::InvalidRecord);
        }
        record.check()?;
        Ok(record)
    }
}

// Live clocks and proof are deliberately absent. This fold checks stored
// chronology, independent of whether this history was read after a restart.
enum History<'a> {
    Empty,
    Open(Range<u64>),
    Consumed(&'a ExternalId, Range<u64>),
    HandedOff(&'a ExternalId),
    Settled(&'a ExternalId, CustodyOutcome),
    Closed(Option<(&'a ExternalId, CustodyOutcome)>),
    Abandoned,
}

impl<'a> History<'a> {
    #[must_use = "a transition can fail and only the returned state advances"]
    fn advance(self, record: &'a CustodyAuthorityRecord) -> Result<Self, JournalError> {
        use {CustodyAuthorityRecord as R, CustodyOutcome::Unknown};
        Ok(match (self, record) {
            (
                Self::Empty,
                R::Activated {
                    opened_ms,
                    expires_ms,
                    ..
                },
            ) => Self::Open(*opened_ms..*expires_ms),
            (Self::Open(window), R::Consumed { occurrence, at_ms }) if window.contains(at_ms) => {
                Self::Consumed(occurrence, *at_ms..window.end)
            }
            (
                Self::Consumed(key, window),
                R::HandedOff {
                    occurrence,
                    outbound,
                    at_ms,
                },
            ) if key == occurrence && window.contains(at_ms) => Self::HandedOff(outbound),
            (Self::HandedOff(key), R::Outcome { outbound, outcome }) if key == outbound => {
                Self::Settled(key, *outcome)
            }
            (Self::Open(_) | Self::Consumed(..), R::Closed) => Self::Closed(None),
            (Self::HandedOff(key), R::Closed) => Self::Closed(Some((key, Unknown))),
            (Self::Settled(key, outcome), R::Closed) => Self::Closed(Some((key, outcome))),
            (Self::Closed(Some((key, Unknown))), R::Abandoned { outbound }) if key == outbound => {
                Self::Abandoned
            }
            _ => return Err(JournalError::InvalidTransition),
        })
    }

    fn snapshot(self) -> CustodySnapshot {
        use CustodyPhase as P;
        let (phase, outcome) = match self {
            Self::Empty => (P::Empty, None),
            Self::Open(_) => (P::Open, None),
            Self::Consumed(..) => (P::Consumed, None),
            Self::HandedOff(_) => (P::HandedOff, None),
            Self::Settled(_, outcome) => (P::Settled, Some(outcome)),
            Self::Closed(outcome) => (P::Closed, outcome.map(|(_, result)| result)),
            Self::Abandoned => (P::Abandoned, Some(CustodyOutcome::Unknown)),
        };
        CustodySnapshot { phase, outcome }
    }
}

impl CustodySnapshot {
    /// Validate an ordered historical prefix, optionally including a proposed
    /// append. This checks consistency, not provenance, liveness, or rollback.
    #[must_use = "unvalidated journal evidence must not be used"]
    pub fn validate(records: &[CustodyAuthorityRecord]) -> Result<Self, JournalError> {
        if records.len() > SNAPSHOT_RECORDS {
            return Err(JournalError::TooLarge);
        }
        let mut history = History::Empty;
        let mut bytes = 0;
        for record in records {
            bytes += record.encode()?.len();
            if bytes > SNAPSHOT_BYTES {
                return Err(JournalError::TooLarge);
            }
            history = history.advance(record)?;
        }
        Ok(history.snapshot())
    }

    /// Phase described by the history, not a live authorization.
    pub fn phase(&self) -> CustodyPhase {
        self.phase
    }

    /// Recorded outcome, if any. Absence proves no delivery conclusion.
    pub fn outcome(&self) -> Option<CustodyOutcome> {
        self.outcome
    }

    /// Project terminal audit facts for restart. This cannot restore or grant
    /// a writer, and no append can use the projected state as its input.
    #[must_use]
    pub fn terminal_on_restart(&self) -> Self {
        use CustodyPhase as P;
        Self {
            phase: if self.phase == P::Abandoned {
                P::Abandoned
            } else {
                P::Closed
            },
            outcome: if self.phase == P::HandedOff {
                Some(CustodyOutcome::Unknown)
            } else {
                self.outcome
            },
        }
    }
}
