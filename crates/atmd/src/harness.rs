//! One dispatch arm per adapter: nothing else in atmd knows a harness's command line or dialect.

use crate::seat_runtime::SeatLaunch;
use atm_core::harness::{Dialect, Harness};
use std::path::Path;

type Argv = fn(Option<&str>, Option<&str>, &[String]) -> Vec<String>;
type LaunchArgs =
    fn(Option<&Path>, &Path, &[String], &[String], &[String]) -> Result<Vec<String>, String>;

/// Where to deliver the loaded soul for this run.
pub enum SoulDelivery<'a> {
    Args([String; 2]),
    Brief(&'a str),
}

pub(crate) struct Adapter {
    pub argv: Argv,
    pub soul_delivery: fn(&str) -> Option<SoulDelivery<'_>>,
    pub launch_args: LaunchArgs,
    pub seat_args: fn(&SeatLaunch) -> Result<Vec<String>, String>,
    pub bare_args: fn(&[String]) -> Result<Vec<String>, String>,
    dialect: fn() -> Option<Box<dyn Dialect>>,
}

impl Adapter {
    const fn new(argv: Argv) -> Self {
        Self {
            argv,
            soul_delivery: |_| None,
            launch_args: |_, _, seat, _, args| Ok([seat, args].concat()),
            seat_args: |_| Ok(Vec::new()),
            bare_args: |_| Ok(Vec::new()),
            dialect: || None,
        }
    }
}

pub(crate) fn adapter(harness: Harness) -> Result<Adapter, String> {
    let adapter = match harness {
        Harness::Claude => Adapter {
            soul_delivery: |soul| Some(SoulDelivery::Args(atm_claude_adapter::soul_args(soul))),
            seat_args: |seat| {
                let mcp = seat
                    .mcp_config_path
                    .as_deref()
                    .ok_or_else(|| "claude seat launch requires mcp_config_path".to_owned())?;
                Ok(atm_claude_adapter::seat_args(
                    mcp,
                    seat.skill_bundle_dir.as_deref(),
                ))
            },
            bare_args: |_| Ok(atm_claude_adapter::bare_args()),
            dialect: || Some(Box::new(atm_claude_adapter::Claude::default())),
            ..Adapter::new(atm_claude_adapter::argv)
        },
        #[cfg(feature = "pi")]
        Harness::Pi => Adapter {
            soul_delivery: |soul| Some(SoulDelivery::Args(atm_pi_adapter::soul_args(soul))),
            seat_args: |seat| {
                Ok(atm_pi_adapter::seat_args(
                    &seat.skill_dirs,
                    !seat.mcps.is_empty(),
                ))
            },
            bare_args: |_| Ok(atm_pi_adapter::seat_args(&[], false)),
            dialect: || Some(Box::new(atm_pi_adapter::Pi::default())),
            ..Adapter::new(atm_pi_adapter::argv)
        },
        #[cfg(feature = "codex")]
        Harness::Codex => Adapter {
            seat_args: |seat| atm_codex_adapter::seat_args(&seat.disabled_mcps, &seat.mcps),
            bare_args: |disabled| atm_codex_adapter::seat_args(disabled, &[]),
            ..Adapter::new(atm_codex_adapter::argv)
        },
        #[cfg(feature = "agy")]
        Harness::Agy => Adapter {
            // Agy's stream-json has user messages only; put the soul at the top of the first brief.
            soul_delivery: |soul| Some(SoulDelivery::Brief(soul)),
            launch_args: atm_agy_adapter::launch_args,
            seat_args: |seat| Ok(atm_agy_adapter::seat_args(seat.skill_bundle_dir.as_deref())),
            bare_args: |_| Ok(atm_agy_adapter::seat_args(None)),
            dialect: || Some(Box::new(atm_agy_adapter::Agy::default())),
            ..Adapter::new(atm_agy_adapter::argv)
        },
        #[cfg(feature = "freehand")]
        Harness::Freehand => Adapter {
            // Freehand has no system-prompt flag, and ACP's session/new does not take one.
            soul_delivery: |soul| Some(SoulDelivery::Brief(soul)),
            dialect: || Some(Box::new(atm_freehand_adapter::Freehand::default())),
            ..Adapter::new(atm_freehand_adapter::argv)
        },
        #[cfg(not(all(
            feature = "pi",
            feature = "codex",
            feature = "agy",
            feature = "freehand"
        )))]
        _ => {
            return Err(format!(
                "harness '{}' is not available in this build (missing Cargo feature '{}')",
                harness.id(),
                harness.id()
            ))
        }
    };
    Ok(adapter)
}

/// How atmd talks to a running agent of this harness. `None`: it cannot be messaged by this build.
pub fn dialect(harness: Harness) -> Option<Box<dyn Dialect>> {
    (adapter(harness).ok()?.dialect)()
}
