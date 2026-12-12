//! Shared sandbox policy data for agent records and launch requests.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HarnessKind {
    Claude,
    Pi,
    Codex,
    Agy,
    Freehand,
}

/// The `[sandbox]` table of an agent definition file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxConfig {
    #[serde(default)]
    pub ro: Vec<PathBuf>,
    #[serde(default)]
    pub rw: Vec<PathBuf>,
    #[serde(default)]
    pub auth_dir: Option<PathBuf>,
    /// Ordered alternatives for this harness. Only one is mounted per generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logins: Option<Vec<PathBuf>>,
    #[serde(default)]
    pub offline: bool,
    #[serde(default)]
    pub git: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Shows the box the owner's personal skills, plugins, MCP servers and connectors, which every box hides by
    /// default as a seat's does (sandbox design, amended 3 Dec 2026: "the same setup unless explicitly overriden in
    /// the config"). Only for agents started without a seat. A grant: an agent caller may give it only if it has it.
    /// Left out when off, so `seat.toml` never names it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub personal: bool,
}

/// Canonical grants recorded on a running agent so `atmd` can check child starts without re-probing disk.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveGrants {
    /// Configured environment values available to the harness. Never exposed in wire errors.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Canonical `ro` roots.
    pub readable: Vec<PathBuf>,
    /// Canonical `dir`, `rw`, and any backing worktree `.git` dirs.
    pub writable: Vec<PathBuf>,
    pub harness: Option<HarnessKind>,
    /// `Some(canonical)` only when the caller explicitly overrode the default `auth_dir`.
    pub custom_auth_dir: Option<PathBuf>,
    /// Canonical login selected at resolve and verified before mounting, including a harness default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_login: Option<PathBuf>,
    /// Login roots masked in the box, including exclusions inherited from its starter.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_logins: Vec<PathBuf>,
    /// Canonical logins this run can delegate; independent of the currently mounted one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logins: Option<Vec<PathBuf>>,
    pub offline: bool,
    pub manage: bool,
    pub has_wrapper: bool,
    /// `[sandbox].personal`: the box shows the owner's personal setup.
    #[serde(default)]
    pub personal: bool,
}

/// A host file or directory whose mount point inside a `bwrap` box sits below a host bind (writable
/// or read-only). If a host process replaces or removes it (for example via atomic rename), the
/// kernel detaches the box's mount at that dentry; `atm-launcher` watches its parent directory and
/// verifies `(dev, ino)` so any detach stops the box.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchLock {
    /// Canonical host path of the locked file, mask mount point, or watched intermediate directory.
    pub path: PathBuf,
    /// Mount point path inside the box (column 5 of `/proc/<child_pid>/mountinfo`) when `path` is
    /// itself a protected mount point; `None` for watched intermediate directories (such as
    /// `<repo>/.git` or `~/.claude/bin`) that are not protected mount points themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub box_path: Option<PathBuf>,
    /// `st_dev` observed when the sandbox was prepared.
    pub dev: u64,
    /// `st_ino` observed when the sandbox was prepared.
    pub ino: u64,
}
