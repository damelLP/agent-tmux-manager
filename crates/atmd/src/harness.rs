//! One dispatch arm per adapter: nothing else in atmd knows a harness's command line or dialect.

use crate::seat_runtime::SeatLaunch;
use atm_core::harness::{Dialect, Harness};
use std::path::Path;

/// The long-lived headless command line: program first, `extra` last (before Freehand's closing `acp`).
pub fn argv(
    harness: Harness,
    model: Option<&str>,
    effort: Option<&str>,
    extra: &[String],
) -> Vec<String> {
    match harness {
        Harness::Claude => atm_claude_adapter::argv(model, effort, extra),
        Harness::Pi => atm_pi_adapter::argv(model, effort, extra),
        Harness::Codex => atm_codex_adapter::argv(model, effort, extra),
        Harness::Agy => atm_agy_adapter::argv(model, effort, extra),
        Harness::Freehand => atm_freehand_adapter::argv(model, effort, extra),
    }
}

/// Combine seat flags and caller arguments with any adapter setup needed to reach ATM.
pub fn launch_args(
    harness: Harness,
    atm_exe: &Path,
    socket_dir: &Path,
    seat: &[String],
    allow: &[String],
    args: &[String],
) -> Result<Vec<String>, String> {
    match harness {
        Harness::Agy => {
            atm_agy_adapter::launch_args(atm_exe.parent(), socket_dir, seat, allow, args)
        }
        Harness::Claude | Harness::Pi | Harness::Codex | Harness::Freehand => {
            Ok([seat, args].concat())
        }
    }
}

/// Where to deliver the loaded soul for this run.
pub enum SoulDelivery<'a> {
    Args([String; 2]),
    Brief(&'a str),
}

pub fn soul_delivery(harness: Harness, soul: &str) -> Option<SoulDelivery<'_>> {
    match harness {
        Harness::Claude => Some(SoulDelivery::Args(atm_claude_adapter::soul_args(soul))),
        Harness::Pi => Some(SoulDelivery::Args(atm_pi_adapter::soul_args(soul))),
        // No append-system-prompt equivalent was proven for Agy: the captured 1.5.x
        // stream-json interface has user messages only. Put this at the top of the first brief.
        Harness::Agy => Some(SoulDelivery::Brief(soul)),
        // freehand 0.1.5 has no flag that adds to its system prompt, and ACP's `session/new` takes none.
        Harness::Freehand => Some(SoulDelivery::Brief(soul)),
        // Codex has no messaging dialect in ATM. Leave its launch arguments and prompts unchanged.
        Harness::Codex => None,
    }
}

/// Per-harness CLI flags for a seat's isolated skills and MCPs (`extra_args` before caller args).
pub fn seat_args(harness: Harness, seat: &SeatLaunch) -> Result<Vec<String>, String> {
    if !seat.strict_isolation {
        return Ok(Vec::new());
    }
    match harness {
        Harness::Claude => {
            let mcp = seat
                .mcp_config_path
                .as_deref()
                .ok_or_else(|| "claude seat launch requires mcp_config_path".to_owned())?;
            Ok(atm_claude_adapter::seat_args(
                mcp,
                seat.skill_bundle_dir.as_deref(),
            ))
        }
        Harness::Pi => Ok(atm_pi_adapter::seat_args(
            &seat.skill_dirs,
            !seat.mcps.is_empty(),
        )),
        Harness::Codex => atm_codex_adapter::seat_args(&seat.disabled_mcps, &seat.mcps),
        Harness::Agy => Ok(atm_agy_adapter::seat_args(seat.skill_bundle_dir.as_deref())),
        // The box hides the owner's instructions, skills and commands; nothing is asked of Freehand itself.
        Harness::Freehand => Ok(Vec::new()),
    }
}

/// Per-harness CLI flags for an agent without a seat: a seat's with no skills and no MCPs, naming no file.
/// `disabled_mcps`: codex's personal MCP servers, switched off by name.
pub fn bare_args(harness: Harness, disabled_mcps: &[String]) -> Result<Vec<String>, String> {
    match harness {
        Harness::Claude => Ok(atm_claude_adapter::bare_args()),
        Harness::Pi => Ok(atm_pi_adapter::seat_args(&[], false)),
        Harness::Codex => atm_codex_adapter::seat_args(disabled_mcps, &[]),
        Harness::Agy => Ok(atm_agy_adapter::seat_args(None)),
        Harness::Freehand => Ok(Vec::new()),
    }
}

/// How atmd talks to a running agent of this harness. `None`: it cannot be messaged yet.
pub fn dialect(harness: Harness) -> Option<Box<dyn Dialect>> {
    match harness {
        Harness::Claude => Some(Box::new(atm_claude_adapter::Claude::default())),
        Harness::Pi => Some(Box::new(atm_pi_adapter::Pi::default())),
        Harness::Codex => None,
        Harness::Agy => Some(Box::new(atm_agy_adapter::Agy::default())),
        Harness::Freehand => Some(Box::new(atm_freehand_adapter::Freehand::default())),
    }
}
