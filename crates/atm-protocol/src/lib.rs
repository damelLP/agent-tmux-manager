//! ATM Protocol - Wire protocol for daemon communication
//!
//! This crate provides vendor-neutral message types and protocol
//! versioning for communication between hook/extension scripts and the
//! daemon, and between the daemon and TUI clients. Vendor-specific wire
//! payloads (Claude `RawHookEvent` and `RawStatusLine`, pi `RawPiEvent`,
//! Codex `RawCodexEvent`) live in their respective adapter crates.

pub mod error_code;
pub mod message;
mod peer_frame;
pub mod version;

pub use message::{ClientMessage, DaemonMessage, MessageType, ResponseError, ResponsePayload};
pub use peer_frame::{PeerFrame, SeatListEntry, SeatListHead};
pub use version::ProtocolVersion;
