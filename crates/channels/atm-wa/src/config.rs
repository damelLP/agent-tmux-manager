use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Deserializer, de::IgnoredAny};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub bot_number: String,
    pub owner: String,
    pub owner_address: String,
    #[serde(default)]
    pub calls: bool,
    #[serde(default = "enabled")]
    pub barge_in: bool,
    #[serde(default = "enabled")]
    call_filler: bool,
    // Legacy owner-only configs still load without migration.
    allow: Option<Vec<String>>,
    #[serde(default)]
    pub people: BTreeMap<String, String>,
    pub agent: String,
    #[serde(default)]
    pub agents: BTreeMap<String, String>,
    pub state_dir: PathBuf,
    pub account_dir: Option<PathBuf>,
    pub atm: PathBuf,
    #[serde(default, rename = "transcribe", deserialize_with = "ignore_transcribe")]
    pub has_legacy_transcribe: bool,
}

fn enabled() -> bool {
    true
}

fn ignore_transcribe<'de, D: Deserializer<'de>>(value: D) -> Result<bool, D::Error> {
    IgnoredAny::deserialize(value)?;
    Ok(true)
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Route {
    pub number: String,
    pub address: String,
    pub agent: String,
    pub guest: bool,
}

impl Route {
    pub fn name(&self) -> &str {
        self.address.strip_prefix('@').unwrap_or_default()
    }

    pub fn cursor_path(&self, state_dir: &Path) -> PathBuf {
        // '@' cannot be in an ATM id; dots can, so don't use a dot before the agent.
        state_dir.join(format!(
            "history.{}.{}@{}.cursor",
            self.name(),
            self.number,
            self.agent
        ))
    }

    pub fn conversation(&self) -> crate::atm::Conversation<'_> {
        crate::atm::Conversation {
            agent: &self.agent,
            recipient: &self.address,
            guest: self.guest,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
        Self::parse_at(path, &text)
    }

    pub fn parse_at(path: &Path, text: &str) -> Result<Self> {
        let mut config = Self::parse(text)?;
        let path = std::path::absolute(path).context("resolve config path")?;
        let folder = path.parent().context("config file has no parent folder")?;
        config.state_dir = folder.join(config.state_dir);
        if config.atm.as_os_str().as_encoded_bytes().contains(&b'/') {
            config.atm = folder.join(config.atm);
        }
        Ok(config)
    }

    pub fn reload(&self, path: &Path) -> Result<Self> {
        let current = Self::load(path)?;
        ensure!(
            current.owner == self.owner
                && current.owner_address == self.owner_address
                && current.bot_number == self.bot_number
                && current.calls == self.calls
                && current.barge_in == self.barge_in
                && current.call_filler == self.call_filler
                && current.agent == self.agent
                && current.atm == self.atm
                && current.state_dir == self.state_dir
                && current.account_dir == self.account_dir,
            "only [people] and [agents] can change while the bridge is running; restart for other config changes"
        );
        Ok(current)
    }

    pub fn call_filler(&self) -> bool {
        self.barge_in && self.call_filler
    }

    pub fn owner_name(&self) -> Option<&str> {
        self.owner_address.strip_prefix('@')
    }

    pub fn route(&self, number: &str) -> Option<Route> {
        let guest = number != self.owner;
        let name = if guest {
            self.people.get(number)?
        } else {
            self.owner_name()?
        };
        Some(Route {
            number: number.into(),
            address: format!("@{name}"),
            agent: self.agents.get(name).unwrap_or(&self.agent).clone(),
            guest,
        })
    }

    pub fn route_for_person(&self, name: &str) -> Option<Route> {
        if self.owner_name() == Some(name) {
            return self.route(&self.owner);
        }
        self.people
            .iter()
            .find_map(|(number, person)| (person == name).then_some(number))
            .and_then(|number| self.route(number))
    }

    pub fn routes(&self) -> impl Iterator<Item = Route> + '_ {
        std::iter::once(&self.owner)
            .chain(self.people.keys())
            .filter_map(|number| self.route(number))
    }

    fn parse(text: &str) -> Result<Self> {
        let mut config: Self = toml::from_str(text).context("invalid TOML config")?;
        normalize_number("bot_number", &mut config.bot_number)?;
        normalize_number("owner", &mut config.owner)?;
        if let Some(allow) = &mut config.allow {
            for number in &mut *allow {
                normalize_number("allow entry", number)?;
            }
            ensure!(
                allow == &[config.owner.as_str()],
                "legacy allow must list only the owner number; put other numbers in [people]"
            );
        }
        let owner_name = config
            .owner_address
            .strip_prefix('@')
            .filter(|name| valid_id(name))
            .context("owner_address must be the ATM person address (@login)")?;
        let mut people = BTreeMap::new();
        let mut names = BTreeSet::new();
        for (mut number, name) in config.people {
            normalize_number("people number", &mut number)?;
            validate_person_name(&name)?;
            ensure!(
                number != config.owner && number != config.bot_number,
                "[people] cannot use the owner or bot number"
            );
            ensure!(
                owner_name != name,
                "[people] cannot use the owner's ATM name"
            );
            ensure!(names.insert(name.clone()), "duplicate name in [people]");
            ensure!(
                people.insert(number, name).is_none(),
                "duplicate number in [people]"
            );
        }
        config.people = people;
        ensure!(valid_id(&config.agent), "agent must be an ATM agent id");
        for (name, agent) in &config.agents {
            validate_person_name(name)?;
            ensure!(
                name == owner_name || names.contains(name),
                "[agents] names '{name}', which is not the owner or in [people]"
            );
            ensure!(valid_id(agent), "[agents].{name} must be an ATM agent id");
        }
        ensure!(
            !config.state_dir.as_os_str().is_empty(),
            "state_dir is empty"
        );
        ensure!(
            config
                .account_dir
                .as_ref()
                .is_none_or(|path| path.is_absolute()),
            "account_dir must be an absolute path"
        );
        ensure!(!config.atm.as_os_str().is_empty(), "atm path is empty");
        Ok(config)
    }
}

pub struct LiveConfig {
    startup: Config,
    path: PathBuf,
    last_good: Mutex<ReloadState>,
}

struct ReloadState {
    config: Arc<Config>,
    warned: bool,
}

impl LiveConfig {
    pub fn new(config: &Config, path: &Path) -> Self {
        Self {
            startup: config.clone(),
            path: path.into(),
            last_good: Mutex::new(ReloadState {
                config: Arc::new(config.clone()),
                warned: false,
            }),
        }
    }

    pub fn startup(&self) -> &Config {
        &self.startup
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn current(&self) -> Arc<Config> {
        let mut last = self
            .last_good
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match self.startup.reload(&self.path) {
            Ok(config) => {
                if last.config.people != config.people || last.config.agents != config.agents {
                    last.config = Arc::new(config);
                }
                last.warned = false;
            }
            Err(error) if !last.warned => {
                eprintln!("atm-wa: keeping last good WhatsApp mappings: {error}");
                last.warned = true;
            }
            Err(_) => (),
        }
        last.config.clone()
    }

    pub fn route(&self, number: &str) -> Option<Route> {
        self.current().route(number)
    }
}

// Match ATM's ValidId grammar for person and agent names.
fn valid_id(id: &str) -> bool {
    id.len() <= 64
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

pub fn validate_person_name(name: &str) -> Result<()> {
    ensure!(
        valid_id(name),
        "person name must start with an ASCII letter or digit, use only ASCII letters, digits, '.', '_' or '-', and be at most 64 characters (no @)"
    );
    Ok(())
}

pub fn normalize_number(field: &str, number: &mut String) -> Result<()> {
    number.retain(|ch| !ch.is_whitespace());
    if number.starts_with('+') {
        number.remove(0);
    }
    ensure!(
        !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()),
        "{field} must be an international number (digits, spaces, and an optional leading +)"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
bot_number = "100"
owner = "200"
owner_address = "@owner"
allow = ["200"]
agent = "helper"
state_dir = "./state"
atm = "atm"
"#;

    #[test]
    fn parses_config() {
        let config = Config::parse(EXAMPLE).unwrap();
        assert_eq!(config.bot_number, "100");
        assert_eq!(config.owner, "200");
        assert_eq!(config.owner_address, "@owner");
        assert_eq!(config.allow.as_deref().unwrap(), ["200"]);
        assert!(config.people.is_empty());
        assert_eq!(config.agent, "helper");
        assert_eq!(config.state_dir, Path::new("./state"));
        assert_eq!(config.atm, Path::new("atm"));
    }

    #[test]
    fn resolves_relative_paths_from_the_config_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for atm in ["./atm", "bin/atm"] {
            fs::write(&path, EXAMPLE.replace("\"atm\"", &format!("\"{atm}\""))).unwrap();
            let config = Config::load(&path).unwrap();
            assert_eq!(config.state_dir, dir.path().join("state"));
            assert_eq!(config.atm, dir.path().join(atm));
        }
    }

    #[test]
    fn leaves_bare_atm_command_for_path_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, EXAMPLE).unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.atm, Path::new("atm"));
    }

    #[test]
    fn leaves_absolute_paths_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            EXAMPLE
                .replace("./state", "/var/lib/atm-wa")
                .replace("\"atm\"", "\"/usr/local/bin/atm\""),
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.state_dir, Path::new("/var/lib/atm-wa"));
        assert_eq!(config.atm, Path::new("/usr/local/bin/atm"));
    }

    #[test]
    fn account_dir_is_optional_but_must_be_absolute() {
        assert!(Config::parse(EXAMPLE).unwrap().account_dir.is_none());
        let absolute = format!("{EXAMPLE}\naccount_dir = \"/path/to/profile\"");
        assert_eq!(
            Config::parse(&absolute).unwrap().account_dir.as_deref(),
            Some(Path::new("/path/to/profile"))
        );
        assert!(Config::parse(&format!("{EXAMPLE}\naccount_dir = \"./profile\"")).is_err());
    }

    #[test]
    fn ignores_any_legacy_transcribe_value_in_its_own_config() {
        assert!(!Config::parse(EXAMPLE).unwrap().has_legacy_transcribe);
        for setting in [
            "transcribe = ['old-command']",
            "transcribe = false",
            "[transcribe]\nurl = 'https://whisper.example'",
        ] {
            let config = Config::parse(&format!("{EXAMPLE}\n{setting}")).unwrap();
            assert!(config.has_legacy_transcribe);
        }
    }

    #[test]
    fn calls_default_off_and_require_a_restart_to_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, EXAMPLE).unwrap();
        let off = Config::load(&path).unwrap();
        assert!(!off.calls);
        assert!(
            !Config::parse(&format!("calls = false\n{EXAMPLE}"))
                .unwrap()
                .calls
        );
        assert!(Config::parse(&format!("calls = 'true'\n{EXAMPLE}")).is_err());
        fs::write(&path, format!("calls = true\n{EXAMPLE}")).unwrap();
        assert!(off.reload(&path).is_err());
        let on = Config::load(&path).unwrap();
        assert!(on.calls);
        assert!(on.reload(&path).unwrap().calls);
        fs::write(&path, EXAMPLE).unwrap();
        assert!(on.reload(&path).is_err());
    }

    #[test]
    fn call_filler_requires_barge_in_and_both_default_on() {
        let defaults = Config::parse(EXAMPLE).unwrap();
        assert!(defaults.barge_in);
        assert!(defaults.call_filler());
        let no_filler = Config::parse(&format!("call_filler = false\n{EXAMPLE}")).unwrap();
        assert!(no_filler.barge_in);
        assert!(!no_filler.call_filler());
        let half_duplex =
            Config::parse(&format!("barge_in = false\ncall_filler = true\n{EXAMPLE}")).unwrap();
        assert!(!half_duplex.barge_in);
        assert!(!half_duplex.call_filler());
    }

    #[test]
    fn normalizes_every_number_before_checking_the_allowlist() {
        let text = EXAMPLE
            .replace("100", " +1 00 ")
            .replace("owner = \"200\"", "owner = \"2 00\"")
            .replace("allow = [\"200\"]", "allow = [\"+ 2 0 0\"]");
        let config = Config::parse(&text).unwrap();
        assert_eq!(config.bot_number, "100");
        assert_eq!(config.owner, "200");
        assert_eq!(config.allow.as_deref().unwrap(), ["200"]);
    }

    #[test]
    fn parses_number_to_person_map_with_implicit_owner() {
        let text = EXAMPLE.replace("allow = [\"200\"]", "")
            + "\n[people]\n\"+ 3 00\" = \"test-person\"\n\"400\" = \"next_person\"\n";
        let config = Config::parse(&text).unwrap();
        assert_eq!(config.owner, "200");
        assert_eq!(
            config.people,
            BTreeMap::from([
                ("300".into(), "test-person".into()),
                ("400".into(), "next_person".into())
            ])
        );
    }

    #[test]
    fn reload_uses_current_number_binding_not_the_startup_mapping() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        fs::write(&file, EXAMPLE).unwrap();
        let startup = Config::load(&file).unwrap();
        let owner = startup.route("200").unwrap();
        assert_eq!(owner.address, "@owner");
        assert!(!owner.guest);
        assert!(startup.route("300").is_none());
        fs::write(&file, format!("{EXAMPLE}\n[people]\n\"300\" = \"friend\"")).unwrap();
        let route = startup.reload(&file).unwrap().route("300").unwrap();
        assert_eq!(route.address, "@friend");
        assert!(route.guest);
        fs::write(&file, format!("{EXAMPLE}\n[people]\n\"400\" = \"friend\"")).unwrap();
        let current = startup.reload(&file).unwrap();
        assert!(current.route("300").is_none());
        let rebound = current.route("400").unwrap();
        assert_ne!(
            route.cursor_path(&startup.state_dir),
            rebound.cursor_path(&startup.state_dir)
        );
        fs::write(&file, EXAMPLE.replace("helper", "another-agent")).unwrap();
        assert!(startup.reload(&file).is_err());
    }

    #[test]
    fn agents_override_the_default_for_guests_and_owner() {
        let text = format!(
            "{EXAMPLE}\n[people]\n300 = 'friend'\n400 = 'other'\n[agents]\nfriend = 'specialist'\nowner = 'owner-agent'\n"
        );
        let config = Config::parse(&text).unwrap();
        assert_eq!(config.route("200").unwrap().agent, "owner-agent");
        assert_eq!(config.route("300").unwrap().agent, "specialist");
        assert_eq!(config.route("400").unwrap().agent, "helper");
        assert!(config.route("500").is_none());
        for bad in ["", "@other", "a/b", "a b", "-a"] {
            assert!(Config::parse(&text.replace("specialist", bad)).is_err());
            assert!(Config::parse(&text.replace("helper", bad)).is_err());
        }
        assert!(Config::parse(&text.replace("friend =", "unknown =")).is_err());
    }

    #[test]
    fn cursor_paths_distinguish_dotted_ids() {
        let text = format!(
            "{EXAMPLE}\n[people]\n300 = 'friend'\n400 = 'friend.300'\n[agents]\nfriend = '400.helper'\n'friend.300' = 'helper'\n"
        );
        let config = Config::parse(&text).unwrap();
        let cursor = |number| config.route(number).unwrap().cursor_path(&config.state_dir);
        assert_ne!(cursor("300"), cursor("400"));
    }

    #[test]
    fn continues_using_last_valid_routes_for_the_owner_and_guests() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        fs::write(&file, EXAMPLE).unwrap();
        let base = Config::load(&file).unwrap();
        let live = LiveConfig::new(&base, &file);
        fs::write(
            &file,
            format!("{EXAMPLE}\n[people]\n300 = \"friend\"\n[agents]\nowner = 'changed'\n"),
        )
        .unwrap();
        let guest = live.route("300").unwrap();
        assert_eq!(guest.address, "@friend");
        let owner = live.route("200").unwrap();
        assert_eq!(owner.agent, "changed");

        fs::write(&file, format!("{EXAMPLE}\n[people]\n300 = [\n")).unwrap();
        assert_eq!(live.route("200"), Some(owner));
        assert!(live.last_good.lock().unwrap().warned);
        assert_eq!(live.route("300"), Some(guest));
        assert!(live.last_good.lock().unwrap().warned);
        assert!(live.route("400").is_none());

        fs::write(&file, EXAMPLE).unwrap();
        assert!(live.route("300").is_none());
        assert_eq!(live.route("200"), base.route("200"));
        assert!(!live.last_good.lock().unwrap().warned);
        assert_eq!(live.route("200"), base.route("200"));
    }

    #[test]
    fn validates_the_atm_person_name_grammar() {
        assert!(validate_person_name("1A.b_c-d").is_ok());
        assert!(validate_person_name(&"a".repeat(64)).is_ok());
        assert!(validate_person_name(&"a".repeat(65)).is_err());
        for invalid in [
            "", ".person", "_person", "-person", "pérson", "@person", "a/b",
        ] {
            assert!(validate_person_name(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn rejects_ambiguous_or_reserved_person_mappings() {
        for mappings in [
            "\"300\" = \"friend\"\n\"+300\" = \"someone\"",
            "\"300\" = \"friend\"\n\"400\" = \"friend\"",
            "\"200\" = \"friend\"",
            "\"100\" = \"friend\"",
            "\"300\" = \"owner\"",
            "\"300\" = \"-friend\"",
            "\"300\" = \"@friend\"",
            "\"300\" = \"a/b\"",
        ] {
            assert!(
                Config::parse(&format!("{EXAMPLE}\n[people]\n{mappings}")).is_err(),
                "{mappings}"
            );
        }
    }

    #[test]
    fn rejects_invalid_config() {
        for (from, to) in [
            ("100", "++100"),
            ("100", "+"),
            ("100", "10+0"),
            ("100", "1-00"),
            ("owner = \"200\"", "owner = \"2a00\""),
            ("allow = [\"200\"]", "allow = [\"2#00\"]"),
            ("allow = [\"200\"]", "allow = [\"200\", \"300\"]"),
            ("allow = [\"200\"]", "allow = [\"300\"]"),
            ("allow = [\"200\"]", "allow = []"),
            ("@owner", "owner"),
            ("helper", "@helper"),
            ("atm = \"atm\"", ""),
        ] {
            assert!(
                Config::parse(&EXAMPLE.replace(from, to)).is_err(),
                "{from} -> {to}"
            );
        }
    }
}
