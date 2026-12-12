//! State and configuration paths.

use crate::id::AgentId;
use crate::id::SeatName;
use crate::id::ValidId;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Replaces a leading `~` component with `host_home`; leaves other paths (or empty `host_home`) unchanged.
pub fn expand_tilde(path: &Path, host_home: &Path) -> PathBuf {
    if host_home.as_os_str().is_empty() {
        return path.to_path_buf();
    }
    match path.strip_prefix("~") {
        Ok(rest) if rest.as_os_str().is_empty() => host_home.to_path_buf(),
        Ok(rest) => host_home.join(rest),
        Err(_) => path.to_path_buf(),
    }
}

/// Where atm-core keeps its settings, socket, lock and agent entries.
#[derive(Clone, Debug)]
pub struct Paths {
    pub root: PathBuf,
    xdg_config: Option<PathBuf>,
}

impl Paths {
    /// A nonempty `ATM_CORE_HOME` keeps both the state and `config.toml` in that folder.
    /// Otherwise, state is in `<home>/.local/state/atm-core` and settings in `<config>/atm-core/config.toml`,
    /// where `<config>` is an absolute `XDG_CONFIG_HOME` or `<home>/.config`.
    /// The caller reads the three variables; never `ATM_SOCKET`: that is the live ATM's.
    pub fn resolve(
        atm_core_home: Option<OsString>,
        home: Option<OsString>,
        xdg_config_home: Option<OsString>,
    ) -> Paths {
        if let Some(root) = atm_core_home.filter(|root| !root.is_empty()) {
            return Paths::at(root);
        }
        let home = PathBuf::from(home.unwrap_or_default());
        let config_home = xdg_config_home
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        Paths {
            root: home.join(".local/state/atm-core"),
            xdg_config: Some(config_home.join("atm-core/config.toml")),
        }
    }

    /// An explicit state folder also holds its own settings.
    pub fn at(root: impl Into<PathBuf>) -> Paths {
        Paths {
            root: root.into(),
            xdg_config: None,
        }
    }

    /// The settings file to edit or move to, regardless of whether it exists.
    pub fn preferred_config(&self) -> PathBuf {
        self.xdg_config
            .clone()
            .unwrap_or_else(|| self.root.join("config.toml"))
    }

    /// The settings file to read now. Only a missing preferred file allows a fallback.
    pub fn config(&self) -> PathBuf {
        let preferred = self.preferred_config();
        let state = self.root.join("config.toml");
        if preferred != state && matches!(preferred.try_exists(), Ok(false)) && state.exists() {
            return state;
        }
        preferred
    }

    pub fn run(&self) -> PathBuf {
        self.root.join("run")
    }

    pub fn socket(&self) -> PathBuf {
        self.run().join("atmd.sock")
    }

    pub fn lock(&self) -> PathBuf {
        self.root.join("atmd.lock")
    }

    pub fn agents(&self) -> PathBuf {
        self.root.join("agents")
    }

    pub fn agent(&self, id: &AgentId) -> PathBuf {
        self.agents().join(id)
    }

    pub fn record(&self, id: &AgentId) -> PathBuf {
        self.agent(id).join("record.json")
    }

    /// The agent's input FIFO.
    pub fn input(&self, id: &AgentId) -> PathBuf {
        self.agent(id).join("in")
    }

    /// The agent's output file.
    pub fn output(&self, id: &AgentId) -> PathBuf {
        self.agent(id).join("out")
    }

    /// The agent's delivery state, kept by its thread in atmd.
    pub fn delivery(&self, id: &AgentId) -> PathBuf {
        self.agent(id).join("delivery.json")
    }

    /// The agent's per-run scratch folder, mounted at `/var/tmp` inside the box.
    pub fn scratch(&self, id: &AgentId) -> PathBuf {
        self.agent(id).join("scratch")
    }

    /// The agent's generated per-run seat skill and MCP files, mounted read-only into the box.
    pub fn seat_runtime(&self, id: &AgentId) -> PathBuf {
        self.agent(id).join("seat-runtime")
    }

    /// Report written atomically by `atm-launcher` after killing a box whose watched lock detached.
    pub fn lock_kill(&self, id: &AgentId) -> PathBuf {
        self.agent(id).join("lock-kill.json")
    }

    /// Marker pre-created by `atm-launcher` at start and unlinked on both normal exit and
    /// lock-detach kill. If still present alongside [`Paths::lock_watch_killed`] after launcher
    /// exit, the launcher crashed (`SIGKILL` / power loss) rather than ending on a lock detach.
    pub fn lock_watch_running(&self, id: &AgentId) -> PathBuf {
        self.agent(id).join("lock-watch.running")
    }

    /// Marker pre-created by `atm-launcher` at start and unlinked only on normal exit. If still
    /// present after launcher exit while [`Paths::lock_watch_running`] is gone, the launcher
    /// stopped the box for a lock detach even if `lock-kill.json` could not be written.
    pub fn lock_watch_killed(&self, id: &AgentId) -> PathBuf {
        self.agent(id).join("lock-watch.killed")
    }

    /// Every seat's folder.
    pub fn seats(&self) -> PathBuf {
        self.root.join("seats")
    }

    pub fn seat(&self, name: &SeatName) -> PathBuf {
        self.seats().join(name)
    }

    pub fn seat_config(&self, name: &SeatName) -> PathBuf {
        self.seat(name).join("seat.toml")
    }

    pub fn seat_responsibilities(&self, name: &SeatName) -> PathBuf {
        self.seat(name).join("responsibilities.md")
    }

    /// Optional host-side system prompt extension for this seat.
    pub fn seat_soul(&self, name: &SeatName) -> PathBuf {
        self.seat(name).join("soul.md")
    }

    /// The seat's handover notes, writable by its agent.
    pub fn seat_notes(&self, name: &SeatName) -> PathBuf {
        self.seat(name).join("notes")
    }

    /// The seat's own skills, writable by its agent.
    pub fn seat_skills(&self, name: &SeatName) -> PathBuf {
        self.seat(name).join("skills")
    }

    /// The seat's own MCP server definitions.
    pub fn seat_mcps(&self, name: &SeatName) -> PathBuf {
        self.seat(name).join("mcps")
    }

    /// The shared skill library.
    pub fn shared_skills(&self) -> PathBuf {
        self.root.join("skills")
    }

    /// The skills every seat gets.
    pub fn skill_defaults(&self) -> PathBuf {
        self.shared_skills().join("defaults.toml")
    }

    /// The shared MCP server definitions.
    pub fn shared_mcps(&self) -> PathBuf {
        self.root.join("mcps")
    }

    /// The message store's folder.
    pub fn messages(&self) -> PathBuf {
        self.root.join("messages")
    }

    /// Image originals and the private per-run views mounted in boxes.
    pub fn message_images(&self) -> PathBuf {
        self.messages().join("images")
    }

    pub fn image_inbox(&self, id: &AgentId) -> PathBuf {
        self.message_images().join(format!("inbox-{id}"))
    }

    /// The message store: one message per line.
    pub fn log(&self) -> PathBuf {
        self.messages().join("log.jsonl")
    }

    /// The outbound checkpoint for a paired daemon, scoped to this store's identity.
    pub fn peer_cursor(&self, peer: &ValidId) -> PathBuf {
        self.root.join("peers").join(format!("{peer}.sent"))
    }

    /// Present while the owner has switched this paired daemon off.
    pub fn peer_off(&self, peer: &ValidId) -> PathBuf {
        self.root.join("peers").join(format!("{peer}.off"))
    }

    /// The key this daemon shares with the paired daemon `peer`: 32 random bytes in base64, mode 0600.
    pub fn peer_key(&self, peer: &ValidId) -> PathBuf {
        self.root.join("peers").join(format!("{peer}.key"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_tilde_handles_leading_tilde_only() {
        let home = Path::new("/home/alice");
        assert_eq!(
            expand_tilde(Path::new("~"), home),
            PathBuf::from("/home/alice")
        );
        assert_eq!(
            expand_tilde(Path::new("~/"), home),
            PathBuf::from("/home/alice")
        );
        assert_eq!(
            expand_tilde(Path::new("~/git/new-atm"), home),
            PathBuf::from("/home/alice/git/new-atm")
        );
        assert_eq!(
            expand_tilde(Path::new("~bob/git"), home),
            PathBuf::from("~bob/git")
        );
        assert_eq!(
            expand_tilde(Path::new("/~/git"), home),
            PathBuf::from("/~/git")
        );
        assert_eq!(
            expand_tilde(Path::new("rel/~/path"), home),
            PathBuf::from("rel/~/path")
        );
        assert_eq!(
            expand_tilde(Path::new("/abs/path"), home),
            PathBuf::from("/abs/path")
        );
        assert_eq!(
            expand_tilde(Path::new("rel/path"), home),
            PathBuf::from("rel/path")
        );
    }

    #[test]
    fn layout() {
        let p = Paths::at("/r");
        assert_eq!(p.run(), Path::new("/r/run"));
        assert_eq!(p.socket(), Path::new("/r/run/atmd.sock"));
        assert_eq!(p.lock(), Path::new("/r/atmd.lock"));
        assert_eq!(p.agents(), Path::new("/r/agents"));
        assert_eq!(p.agent(&"x".parse().unwrap()), Path::new("/r/agents/x"));
        assert_eq!(
            p.record(&"x".parse().unwrap()),
            Path::new("/r/agents/x/record.json")
        );
        assert_eq!(p.input(&"x".parse().unwrap()), Path::new("/r/agents/x/in"));
        assert_eq!(
            p.output(&"x".parse().unwrap()),
            Path::new("/r/agents/x/out")
        );
        assert_eq!(p.messages(), Path::new("/r/messages"));
        assert_eq!(p.log(), Path::new("/r/messages/log.jsonl"));
        assert_eq!(
            p.peer_key(&"south".parse().unwrap()),
            Path::new("/r/peers/south.key")
        );
        assert_eq!(
            p.delivery(&"x".parse().unwrap()),
            Path::new("/r/agents/x/delivery.json")
        );
        assert_eq!(
            p.scratch(&"x".parse().unwrap()),
            Path::new("/r/agents/x/scratch")
        );
        assert_eq!(
            p.lock_kill(&"x".parse().unwrap()),
            Path::new("/r/agents/x/lock-kill.json")
        );
        assert_eq!(
            p.lock_watch_running(&"x".parse().unwrap()),
            Path::new("/r/agents/x/lock-watch.running")
        );
        assert_eq!(
            p.lock_watch_killed(&"x".parse().unwrap()),
            Path::new("/r/agents/x/lock-watch.killed")
        );
    }

    #[test]
    fn seat_layout() {
        let p = Paths::at("/r");
        assert_eq!(p.seats(), Path::new("/r/seats"));
        assert_eq!(p.seat(&"s".parse().unwrap()), Path::new("/r/seats/s"));
        assert_eq!(
            p.seat_config(&"s".parse().unwrap()),
            Path::new("/r/seats/s/seat.toml")
        );
        assert_eq!(
            p.seat_responsibilities(&"s".parse().unwrap()),
            Path::new("/r/seats/s/responsibilities.md")
        );
        assert_eq!(
            p.seat_notes(&"s".parse().unwrap()),
            Path::new("/r/seats/s/notes")
        );
        assert_eq!(
            p.seat_skills(&"s".parse().unwrap()),
            Path::new("/r/seats/s/skills")
        );
        assert_eq!(
            p.seat_mcps(&"s".parse().unwrap()),
            Path::new("/r/seats/s/mcps")
        );
        assert_eq!(p.shared_skills(), Path::new("/r/skills"));
        assert_eq!(p.skill_defaults(), Path::new("/r/skills/defaults.toml"));
        assert_eq!(p.shared_mcps(), Path::new("/r/mcps"));
        assert_eq!(
            p.seat_runtime(&"x".parse().unwrap()),
            Path::new("/r/agents/x/seat-runtime")
        );
    }

    #[test]
    fn env_override_keeps_config_with_state() {
        let paths = Paths::resolve(Some("/t".into()), Some("/h".into()), Some("/xdg".into()));
        assert_eq!(paths.root, Path::new("/t"));
        assert_eq!(paths.config(), Path::new("/t/config.toml"));
    }

    #[test]
    fn absolute_xdg_config_home_changes_config_but_not_state() {
        let paths = Paths::resolve(Some("".into()), Some("/h".into()), Some("/xdg".into()));
        assert_eq!(paths.root, Path::new("/h/.local/state/atm-core"));
        assert_eq!(
            paths.preferred_config(),
            Path::new("/xdg/atm-core/config.toml")
        );
    }

    #[test]
    fn missing_empty_or_relative_xdg_config_home_uses_home() {
        for xdg in [None, Some(""), Some("rel/config")] {
            let paths = Paths::resolve(None, Some("/h".into()), xdg.map(OsString::from));
            assert_eq!(paths.root, Path::new("/h/.local/state/atm-core"));
            assert_eq!(
                paths.preferred_config(),
                Path::new("/h/.config/atm-core/config.toml")
            );
        }
    }

    #[test]
    fn expand_tilde_leaves_path_unchanged_when_home_is_empty() {
        assert_eq!(expand_tilde(Path::new("~"), Path::new("")), Path::new("~"));
        assert_eq!(
            expand_tilde(Path::new("~/foo"), Path::new("")),
            Path::new("~/foo")
        );
    }
}
