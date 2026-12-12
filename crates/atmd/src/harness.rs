//! Dispatch to adapters: nothing else in atmd knows a harness's command line or dialect.

use crate::seat_runtime::SeatLaunch;
use atm_core::harness::{Dialect, Harness, HarnessChoice};
use std::path::Path;

/// Check that a known harness's adapter is compiled into this build.
pub(crate) fn adapter(harness: Harness) -> Result<(), String> {
    match harness {
        Harness::Claude => Ok(()),
        #[cfg(feature = "pi")]
        Harness::Pi => Ok(()),
        #[cfg(feature = "codex")]
        Harness::Codex => Ok(()),
        #[cfg(feature = "agy")]
        Harness::Agy => Ok(()),
        #[cfg(feature = "freehand")]
        Harness::Freehand => Ok(()),
        #[cfg(not(all(
            feature = "pi",
            feature = "codex",
            feature = "agy",
            feature = "freehand"
        )))]
        _ => Err(unavailable(harness)),
    }
}

#[cfg(not(all(
    feature = "pi",
    feature = "codex",
    feature = "agy",
    feature = "freehand"
)))]
pub(crate) fn unavailable(harness: Harness) -> String {
    format!(
        "harness '{}' is not available in this build (missing Cargo feature '{}')",
        harness.id(),
        harness.id()
    )
}

/// Unknown IDs in older records have no dialect; a known but disabled adapter has a specific error.
pub(crate) fn recorded_harness(name: &str) -> Result<Option<Harness>, String> {
    let harness = Harness::parse(name).ok();
    if let Some(harness) = harness {
        adapter(harness)?;
    }
    Ok(harness)
}

/// The long-lived headless command line: program first, `extra` last (before Freehand's closing `acp`).
/// Empty if the harness was not compiled in. The daemon checks availability before starting a run.
pub fn argv(
    harness: Harness,
    model: Option<&str>,
    effort: Option<&str>,
    extra: &[String],
) -> Vec<String> {
    match harness {
        Harness::Claude => atm_claude_adapter::argv(model, effort, extra),
        #[cfg(feature = "pi")]
        Harness::Pi => atm_pi_adapter::argv(model, effort, extra),
        #[cfg(feature = "codex")]
        Harness::Codex => atm_codex_adapter::argv(model, effort, extra),
        #[cfg(feature = "agy")]
        Harness::Agy => atm_agy_adapter::argv(model, effort, extra),
        #[cfg(feature = "freehand")]
        Harness::Freehand => atm_freehand_adapter::argv(model, effort, extra),
        #[cfg(not(all(
            feature = "pi",
            feature = "codex",
            feature = "agy",
            feature = "freehand"
        )))]
        _ => Vec::new(),
    }
}

/// Combine seat flags and caller arguments with any adapter setup needed to reach ATM.
#[cfg_attr(not(feature = "agy"), allow(unused_variables))]
pub fn launch_args(
    harness: Harness,
    atm_exe: &Path,
    socket_dir: &Path,
    seat: &[String],
    allow: &[String],
    args: &[String],
) -> Result<Vec<String>, String> {
    adapter(harness)?;
    #[cfg(feature = "agy")]
    if harness == Harness::Agy {
        return atm_agy_adapter::launch_args(atm_exe.parent(), socket_dir, seat, allow, args);
    }
    Ok([seat, args].concat())
}

/// Where to deliver the loaded soul for this run.
pub enum SoulDelivery<'a> {
    Args([String; 2]),
    Brief(&'a str),
}

pub fn soul_delivery(harness: Harness, soul: &str) -> Option<SoulDelivery<'_>> {
    match harness {
        Harness::Claude => Some(SoulDelivery::Args(atm_claude_adapter::soul_args(soul))),
        #[cfg(feature = "pi")]
        Harness::Pi => Some(SoulDelivery::Args(atm_pi_adapter::soul_args(soul))),
        // No append-system-prompt equivalent was proven for Agy: the captured 1.5.x
        // stream-json interface has user messages only. Put this at the top of the first brief.
        #[cfg(feature = "agy")]
        Harness::Agy => Some(SoulDelivery::Brief(soul)),
        // freehand 0.1.5 has no flag that adds to its system prompt, and ACP's `session/new` takes none.
        #[cfg(feature = "freehand")]
        Harness::Freehand => Some(SoulDelivery::Brief(soul)),
        // Codex has no messaging dialect in ATM. Leave its launch arguments and prompts unchanged.
        Harness::Codex => None,
        #[cfg(not(all(feature = "pi", feature = "agy", feature = "freehand")))]
        _ => None,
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
        #[cfg(feature = "pi")]
        Harness::Pi => Ok(atm_pi_adapter::seat_args(
            &seat.skill_dirs,
            !seat.mcps.is_empty(),
        )),
        #[cfg(feature = "codex")]
        Harness::Codex => atm_codex_adapter::seat_args(&seat.disabled_mcps, &seat.mcps),
        #[cfg(feature = "agy")]
        Harness::Agy => Ok(atm_agy_adapter::seat_args(seat.skill_bundle_dir.as_deref())),
        // The box hides the owner's instructions, skills and commands; nothing is asked of Freehand itself.
        #[cfg(feature = "freehand")]
        Harness::Freehand => Ok(Vec::new()),
        #[cfg(not(all(
            feature = "pi",
            feature = "codex",
            feature = "agy",
            feature = "freehand"
        )))]
        _ => Err(unavailable(harness)),
    }
}

/// Per-harness CLI flags for an agent without a seat: a seat's with no skills and no MCPs, naming no file.
/// `disabled_mcps`: codex's personal MCP servers, switched off by name.
#[cfg_attr(not(feature = "codex"), allow(unused_variables))]
pub fn bare_args(harness: Harness, disabled_mcps: &[String]) -> Result<Vec<String>, String> {
    match harness {
        Harness::Claude => Ok(atm_claude_adapter::bare_args()),
        #[cfg(feature = "pi")]
        Harness::Pi => Ok(atm_pi_adapter::seat_args(&[], false)),
        #[cfg(feature = "codex")]
        Harness::Codex => atm_codex_adapter::seat_args(disabled_mcps, &[]),
        #[cfg(feature = "agy")]
        Harness::Agy => Ok(atm_agy_adapter::seat_args(None)),
        #[cfg(feature = "freehand")]
        Harness::Freehand => Ok(Vec::new()),
        #[cfg(not(all(
            feature = "pi",
            feature = "codex",
            feature = "agy",
            feature = "freehand"
        )))]
        _ => Err(unavailable(harness)),
    }
}

/// Read-only choices offered or installed by `harness` itself (`source = harness`).
/// When `checked_root` is `None` (agent callers or unavailable/unapproved login root), returns
/// only fixed model/effort lists without reading any host login folder. When `Some((dir, dev_ino))`,
/// opens the policy-approved canonical `dir` from `/` with no symlinks (keeping the root on an
/// approved path) and checks `fstat` against `dev_ino` (from the `lstat` taken after the policy
/// check) and a post-open `lstat` to guard the open against later swaps.
pub fn choices(harness: Harness, checked_root: Option<(&Path, (u64, u64))>) -> Vec<HarnessChoice> {
    match (harness, checked_root) {
        (Harness::Claude, Some((dir, dev_ino))) => {
            atm_claude_adapter::choices_checked(dir, dev_ino)
        }
        (Harness::Claude, None) => atm_claude_adapter::fixed_choices(),
        #[cfg(feature = "pi")]
        (Harness::Pi, _) => atm_pi_adapter::choices(),
        _ => Vec::new(),
    }
}

/// How atmd talks to a running agent of this harness. `None`: it cannot be messaged by this build.
pub fn dialect(harness: Harness) -> Option<Box<dyn Dialect>> {
    match harness {
        Harness::Claude => Some(Box::new(atm_claude_adapter::Claude::default())),
        #[cfg(feature = "pi")]
        Harness::Pi => Some(Box::new(atm_pi_adapter::Pi::default())),
        Harness::Codex => None,
        #[cfg(feature = "agy")]
        Harness::Agy => Some(Box::new(atm_agy_adapter::Agy::default())),
        #[cfg(feature = "freehand")]
        Harness::Freehand => Some(Box::new(atm_freehand_adapter::Freehand::default())),
        #[cfg(not(all(feature = "pi", feature = "agy", feature = "freehand")))]
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_has_no_delivery_dialect() {
        // The received-turn fence exempts Codex even when no live worker exists.
        assert!(dialect(Harness::Codex).is_none());
    }
}
