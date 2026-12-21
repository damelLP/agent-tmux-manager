//! atmd: keeps a registry of running agents and starts and stops them when `atm start` and `atm stop` ask.

mod attachments;
pub mod daemon;
mod fs_atomic;
pub mod harness;
mod images;
pub use images::attachment_is_picture;
mod incident;
pub mod launcher;
pub mod procid;
pub mod pulse;
pub mod registry;
pub mod schedules;
pub mod seat_runtime;
pub mod seats;
pub mod seen;
pub mod store;
pub mod track;
mod turn_ledger;
pub mod turns;
pub mod update;
