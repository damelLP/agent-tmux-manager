//! Outbound link-preview reader. Nothing calls it until the routes opt in.
//!
//! A child that never exits, or whose `wait` keeps failing without `ECHILD`,
//! holds its permit until bridge restart. Two such children stop previews rather
//! than admitting a third. An IP literal cannot be normalised as the bridge's
//! own host; the bridge turns previews off with that configuration.

pub(crate) mod fetch;
mod guard;
pub(crate) mod page;
mod resolver;
mod routes;
mod service;
mod store;

pub(crate) use guard::own_host;
pub(crate) use routes::{routes, IMAGE, PATH};
pub(crate) use service::Previews;

const MAX_BODY: usize = 256 * 1024;
