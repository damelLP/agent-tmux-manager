//! Fictional demo seats use real seat.toml files so chat can edit them through its usual path.

use atm_core::id::SeatName;
use atm_core::paths::Paths;
use atm_core::seat::{
    McpServer, McpSource, ResolvedMcp, ResolvedSkill, SeatConfig, SeatView, SkillSource,
};
use atm_protocol::{code, SeatNewParams, WireError};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub struct Seats {
    paths: Paths,
    names: Vec<SeatName>,
}

impl Seats {
    pub fn new(paths: Paths) -> Self {
        Self {
            paths,
            names: Vec::new(),
        }
    }

    pub fn seed(&mut self, name: SeatName, cfg: SeatConfig) -> io::Result<()> {
        let path = self.paths.seat_config(&name);
        fs::create_dir_all(self.paths.seat(&name))?;
        // Preserve prior edits if a private stand-in home is reused.
        match serialize(&path, &cfg)?.persist_noclobber(path) {
            Ok(_) => (),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.error),
        }
        self.names.push(name);
        Ok(())
    }

    pub fn create(&mut self, params: SeatNewParams) -> Result<SeatView, WireError> {
        let name = params.name;
        let conflict = || WireError::new(code::CONFLICT, format!("seat '{name}' already exists"));
        if self.names.contains(&name) {
            return Err(conflict());
        }
        let cfg = SeatConfig {
            summary: params.summary,
            lead: params.lead,
            voice: params.voice,
            harness: params.harness,
            model: params.model,
            effort: params.effort,
            dir: params.dir,
            skills: params.skills,
            mcps: params.mcps,
            manage: params.manage,
            sandbox: params.sandbox,
            ..Default::default()
        };
        let path = self.paths.seat_config(&name);
        fs::create_dir_all(self.paths.seat(&name)).map_err(internal)?;
        serialize(&path, &cfg)
            .map_err(internal)?
            .persist_noclobber(path)
            .map_err(|e| match e.error.kind() {
                io::ErrorKind::AlreadyExists => conflict(),
                _ => internal(e.error),
            })?;
        let view = view(&name, cfg, false);
        self.names.push(name);
        Ok(view)
    }

    pub fn configs(&self) -> BTreeMap<&str, SeatConfig> {
        self.names
            .iter()
            .map(|name| (name.as_str(), self.load(name).unwrap_or_default()))
            .collect()
    }

    fn load(&self, name: &SeatName) -> Result<SeatConfig, WireError> {
        let not_found = || WireError::new(code::NOT_FOUND, format!("seat '{name}' not found"));
        if !self.names.contains(name) {
            return Err(not_found());
        }
        let path = self.paths.seat_config(name);
        let text = fs::read_to_string(&path).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                not_found()
            } else {
                internal(e)
            }
        })?;
        let mut cfg: SeatConfig = toml::from_str(&text).map_err(|e| {
            WireError::new(code::INVALID_PARAMS, format!("{}: {e}", path.display()))
        })?;
        // As on the daemon, an invalid label in a hand edit does not invalidate the whole seat.
        cfg.section = section_name(cfg.section.as_deref().unwrap_or_default()).unwrap_or_default();
        Ok(cfg)
    }

    pub fn show(&self, name: &SeatName, running: bool) -> Result<SeatView, WireError> {
        self.load(name).map(|cfg| view(name, cfg, running))
    }

    pub fn name_section(
        &self,
        name: &SeatName,
        text: Option<String>,
        running: bool,
    ) -> Result<SeatView, WireError> {
        let mut cfg = self.load(name)?;
        let section = section_name(text.as_deref().unwrap_or_default())?;
        if cfg.section != section {
            cfg.section = section;
            let path = self.paths.seat_config(name);
            serialize(&path, &cfg)
                .map_err(internal)?
                .persist(path)
                .map_err(|e| internal(e.error))?;
        }
        Ok(view(name, cfg, running))
    }
}

fn serialize(path: &Path, cfg: &SeatConfig) -> io::Result<tempfile::NamedTempFile> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("no seat directory"))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    let text = toml::to_string_pretty(cfg).map_err(io::Error::other)?;
    temp.write_all(text.as_bytes())?;
    Ok(temp)
}

fn internal(e: io::Error) -> WireError {
    WireError::new(code::INTERNAL, e.to_string())
}

fn section_name(text: &str) -> Result<Option<String>, WireError> {
    let invalid = |why| WireError::new(code::INVALID_PARAMS, format!("invalid seat config: {why}"));
    if text.contains(['\n', '\r', '\x0b', '\x0c', '\u{85}', '\u{2028}', '\u{2029}']) {
        return Err(invalid("a section name must be one line"));
    }
    let text = text.trim();
    if text.chars().count() > 40 {
        return Err(invalid("a section name must be at most 40 characters"));
    }
    Ok((!text.is_empty()).then(|| text.to_owned()))
}

fn view(name: &SeatName, cfg: SeatConfig, running: bool) -> SeatView {
    SeatView {
        name: name.to_string(),
        running,
        unboxed: false,
        summary: cfg.summary,
        lead: cfg.lead,
        section: cfg.section,
        voice: cfg.voice,
        harness: cfg.harness,
        model: cfg.model,
        effort: cfg.effort,
        dir: cfg.dir,
        manage: cfg.manage,
        sandbox: cfg.sandbox,
        responsibilities: String::new(),
        soul_bytes: None,
        // Nothing is installed or run. Named skills and MCPs get fictional discovery entries.
        skills: cfg
            .skills
            .into_iter()
            .map(|name| ResolvedSkill {
                dir: PathBuf::from("~/demo/skills").join(&name),
                name,
                source: SkillSource::Shared,
            })
            .collect(),
        mcps: cfg
            .mcps
            .into_iter()
            .map(|name| ResolvedMcp {
                name,
                source: McpSource::Local,
                server: McpServer::Stdio {
                    command: "example-pr-index".into(),
                    args: Vec::new(),
                    env: Default::default(),
                },
            })
            .collect(),
    }
}
