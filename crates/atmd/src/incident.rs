//! Private incident metadata; not part of the message wire format.

use atm_core::id::SeatName;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    HeldDelivery,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub(crate) struct Incident {
    pub at: u64,
    pub seat: SeatName,
    pub kind: Kind,
}
