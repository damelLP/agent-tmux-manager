//! The plain-file seat store and shared skill/MCP library under `<state>`: loading, resolving, writing, and building
//! `SeatBrief` and `SeatView`.

use atm_core::id::{AgentId, SeatName, ValidId};
use atm_core::paths::Paths;
use atm_core::seat::{
    command_name, skill_description, url_origin, McpServer, McpSource, ResolvedMcp, ResolvedSkill,
    SeatBrief, SeatConfig, SeatView, SkillDefaults, SkillSource, MAX_BRIEF_SECTION_BYTES,
    MAX_SKILL_HEADER_BYTES, MAX_SOUL_BYTES,
};
use atm_protocol::{ChoiceKind, ChoiceSource, SeatChoice, SeatNewParams, SeatUpdateParams};
use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, DirBuilder, FileType, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum SeatError {
    #[error("seat '{0}' already exists")]
    AlreadyExists(String),
    #[error("seat '{0}' not found")]
    NotFound(String),
    /// A config/file error that may include host paths or content.
    #[error("invalid seat config: {0}")]
    BadConfig(String),
    #[error("invalid seat config: {0}")]
    InvalidSetting(String),
    #[error("invalid seat config: dir '{}' must be absolute or ~-prefixed", .0.display())]
    RelativeDir(PathBuf),
    #[error("invalid seat config: {} {reason}", path.display())]
    InvalidSoul { path: PathBuf, reason: String },
    #[error("invalid seat config: {}: {error}", path.display())]
    ConfigToml {
        path: PathBuf,
        error: toml::de::Error,
    },
    #[error("unknown skill '{0}'")]
    UnknownSkill(String),
    #[error("unknown MCP '{0}'")]
    UnknownMcp(String),
    #[error("{name} has no folder grant {path}")]
    MissingFolderGrant { name: SeatName, path: PathBuf },
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Clone, Copy)]
enum EntryKind {
    Dir,
    File,
}

impl EntryKind {
    fn matches(self, ft: FileType) -> bool {
        match self {
            EntryKind::Dir => ft.is_dir(),
            EntryKind::File => ft.is_file(),
        }
    }

    fn label(self) -> &'static str {
        match self {
            EntryKind::Dir => "directory",
            EntryKind::File => "regular file",
        }
    }
}

pub(crate) fn merge_update(
    mut cfg: SeatConfig,
    params: &SeatUpdateParams,
) -> Result<SeatConfig, SeatError> {
    if let Some(summary) = &params.summary {
        cfg.summary = summary.clone();
    }
    if let Some(lead) = &params.lead {
        cfg.lead = lead.clone();
    }
    if let Some(section) = &params.section {
        cfg.section = section_name(section.as_deref().unwrap_or_default())?;
    }
    if let Some(voice) = &params.voice {
        cfg.voice = voice.clone();
    }
    if let Some(harness) = &params.harness {
        if cfg.harness.as_deref().unwrap_or("claude") != harness.as_deref().unwrap_or("claude") {
            cfg.sandbox.logins = None;
        }
        cfg.harness = harness.clone();
    }
    if let Some(model) = &params.model {
        cfg.model = model.clone();
    }
    if let Some(effort) = &params.effort {
        cfg.effort = Some(effort.clone());
    }
    if let Some(dir) = &params.dir {
        cfg.dir = dir.clone();
    }
    if let Some(skills) = &params.skills {
        cfg.skills = skills.clone();
    }
    if let Some(mcps) = &params.mcps {
        cfg.mcps = mcps.clone();
    }
    if let Some(manage) = params.manage {
        cfg.manage = manage;
    }
    if let Some(sandbox) = &params.sandbox {
        cfg.sandbox = sandbox.clone();
    }
    for path in &params.drop {
        if !cfg.sandbox.ro.contains(path) && !cfg.sandbox.rw.contains(path) {
            return Err(SeatError::MissingFolderGrant {
                name: params.name.clone(),
                path: path.clone(),
            });
        }
    }
    for (paths, adds) in [
        (&mut cfg.sandbox.ro, &params.ro_add),
        (&mut cfg.sandbox.rw, &params.rw_add),
    ] {
        paths.retain(|path| !params.drop.contains(path));
        for path in adds {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        }
    }
    if let Some(patch) = &params.logins {
        cfg.sandbox.logins = patch.clone();
        if patch.is_some() {
            cfg.sandbox.auth_dir = None;
        }
    }
    Ok(cfg)
}

pub(crate) fn config_for_new(params: &SeatNewParams) -> SeatConfig {
    SeatConfig {
        summary: params.summary.clone(),
        lead: params.lead.clone(),
        section: None,
        voice: params.voice.clone(),
        harness: params.harness.clone(),
        model: params.model.clone(),
        effort: params.effort.clone(),
        dir: params.dir.clone(),
        skills: params.skills.clone(),
        mcps: params.mcps.clone(),
        manage: params.manage,
        sandbox: params.sandbox.clone(),
    }
}

pub(crate) struct PreparedSeatWrite {
    cfg: SeatConfig,
    skills: Vec<ResolvedSkill>,
    pub(crate) mcps: Vec<ResolvedMcp>,
    toml_text: String,
}

/// Plain-file store for seats and the shared skill/MCP library under `<state>`.
pub struct SeatStore {
    paths: Paths,
}

impl SeatStore {
    pub fn new(paths: Paths) -> SeatStore {
        SeatStore { paths }
    }

    /// Sorted valid seat folder names under `paths.seats()` (empty if `seats/` does not exist).
    pub fn list_names(&self) -> Result<Vec<SeatName>, SeatError> {
        if !check_strict(&self.paths.seats(), EntryKind::Dir)? {
            return Ok(Vec::new());
        }
        let mut names = Vec::new();
        for entry in fs::read_dir(self.paths.seats())? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Ok(name) = SeatName::try_from(name) else {
                continue;
            };
            match fs::symlink_metadata(self.paths.seat_config(&name)) {
                Ok(_) => names.push(name),
                Err(err) if err.kind() == io::ErrorKind::NotFound => (),
                Err(err) => return Err(err.into()),
            }
        }
        names.sort();
        Ok(names)
    }

    /// True when the seat has a configuration file.
    pub fn exists(&self, name: &SeatName) -> bool {
        self.paths.seat_config(name).exists()
    }

    /// Reads and validates `seats/<name>/seat.toml`, refusing links.
    pub fn load_config(&self, name: &SeatName) -> Result<SeatConfig, SeatError> {
        let raw = self.read_config(name)?;
        let mut cfg: SeatConfig = toml::from_str(&raw).map_err(|error| SeatError::ConfigToml {
            path: self.paths.seat_config(name),
            error,
        })?;
        // A bad display name in a hand-edited file should not make the seat unusable.
        cfg.section = section_name(cfg.section.as_deref().unwrap_or_default()).unwrap_or_default();
        validate_config(name, &cfg)?;
        Ok(cfg)
    }

    /// Reads the configured lead even if another field is invalid.
    pub(crate) fn load_lead(&self, name: &SeatName) -> Option<AgentId> {
        let raw = self.read_config(name).ok()?;
        let doc: toml::Table = toml::from_str(&raw).ok()?;
        doc.get("lead")?.as_str()?.parse().ok()
    }

    /// Read both login fields for inventory checks, even if this seat cannot be started.
    pub(crate) fn load_login_paths(&self, name: &SeatName) -> Result<Vec<PathBuf>, SeatError> {
        #[derive(serde::Deserialize)]
        struct Config {
            #[serde(default)]
            sandbox: LoginPaths,
        }
        #[derive(Default, serde::Deserialize)]
        struct LoginPaths {
            auth_dir: Option<PathBuf>,
            #[serde(default)]
            logins: Vec<PathBuf>,
        }
        let raw = self.read_config(name)?;
        let cfg: Config = toml::from_str(&raw).map_err(|error| SeatError::ConfigToml {
            path: self.paths.seat_config(name),
            error,
        })?;
        Ok(cfg
            .sandbox
            .auth_dir
            .into_iter()
            .chain(cfg.sandbox.logins)
            .collect())
    }

    fn read_config(&self, name: &SeatName) -> Result<String, SeatError> {
        let missing = || SeatError::NotFound(name.to_string());
        if !check_strict(&self.paths.seats(), EntryKind::Dir)?
            || !check_strict(&self.paths.seat(name), EntryKind::Dir)?
        {
            return Err(missing());
        }
        read_strict_file(&self.paths.seat_config(name))?.ok_or_else(missing)
    }

    /// Whether `above` is a strict ancestor of `below` in the current seat configurations.
    /// A cycle grants no authority, even to a seat encountered before the cycle was detected.
    pub fn is_above(&self, above: &SeatName, below: &SeatName) -> bool {
        if above == below {
            return false;
        }
        let mut visited = BTreeSet::new();
        let mut name = below.clone();
        let mut found = false;
        loop {
            if !visited.insert(name.clone()) {
                return false;
            }
            let cfg = match self.load_config(&name) {
                Ok(cfg) => cfg,
                Err(SeatError::NotFound(_)) => return found,
                Err(_) => return false,
            };
            found |= &name == above;
            let Some(lead) = cfg.lead else {
                return found;
            };
            name = SeatName::from(&lead);
        }
    }

    /// Reads `seats/<name>/responsibilities.md`, returning empty string when absent.
    pub fn load_responsibilities(&self, name: &SeatName) -> Result<String, SeatError> {
        reject_if_symlink(&self.paths.seats())?;
        reject_if_symlink(&self.paths.seat(name))?;
        Ok(read_strict_file(&self.paths.seat_responsibilities(name))?.unwrap_or_default())
    }

    /// Reads the optional system prompt extension. Never reads beyond the cap plus one byte.
    pub fn load_soul(&self, name: &SeatName) -> Result<Option<String>, SeatError> {
        let path = self.soul_path(name)?;
        let Some(file) = open_strict_file(&path)? else {
            return Ok(None);
        };
        check_soul_inode(&path, &file.metadata()?)?;
        let mut bytes = Vec::new();
        file.take((MAX_SOUL_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        validate_soul(&path, &bytes)?;
        if bytes.is_empty() {
            return Ok(None);
        }
        decode_utf8(&path, bytes).map(Some)
    }

    /// A legacy seat may not have the file yet. Make an empty mount source, without following links.
    pub fn ensure_soul(&self, name: &SeatName) -> Result<PathBuf, SeatError> {
        let path = self.soul_path(name)?;
        open_writable_soul(&path)?;
        Ok(path)
    }

    fn soul_path(&self, name: &SeatName) -> Result<PathBuf, SeatError> {
        reject_if_symlink(&self.paths.seats())?;
        reject_if_symlink(&self.paths.seat(name))?;
        Ok(self.paths.seat_soul(name))
    }

    fn soul_bytes(&self, name: &SeatName) -> Result<Option<u64>, SeatError> {
        let path = self.soul_path(name)?;
        let Some(meta) = strict_metadata(&path, EntryKind::File)? else {
            return Ok(None);
        };
        check_soul_inode(&path, &meta)?;
        Ok(nonempty_size(meta.len()))
    }

    fn save_soul(&self, name: &SeatName, soul: Option<&str>) -> Result<Option<u64>, SeatError> {
        let path = self.soul_path(name)?;
        if let Some(text) = soul {
            validate_soul(&path, text.as_bytes())?;
        }
        let mut file = open_writable_soul(&path)?;
        if let Some(text) = soul {
            // A running box has a bind onto this inode. Replacing it would silently disconnect
            // subsequent in-box edits, so update it in place; clearing it leaves the mount intact.
            file.write_all(text.as_bytes())?;
            file.set_len(text.len() as u64)?;
            file.sync_all()?;
        }
        Ok(nonempty_size(file.metadata()?.len()))
    }

    /// Resolves baseline, shared, and seat-local skills (`Local > Shared > Baseline`), sorted by name.
    pub fn resolve_skills(
        &self,
        name: &SeatName,
        cfg: &SeatConfig,
    ) -> Result<Vec<ResolvedSkill>, SeatError> {
        check_strict(&self.paths.shared_skills(), EntryKind::Dir)?;
        let mut by_name = BTreeMap::new();

        let defaults = self.load_skill_defaults()?;
        self.add_shared_skills(&defaults.skills, SkillSource::Baseline, &mut by_name)?;
        self.add_shared_skills(&cfg.skills, SkillSource::Shared, &mut by_name)?;

        // `seats/<name>/skills/` is seat-writable: never follow links and skip invalid or non-regular entries.
        let local_root = self.paths.seat_skills(name);
        if is_real(&local_root, EntryKind::Dir)? {
            for entry in fs::read_dir(&local_root)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let Ok(skill_name) = entry.file_name().into_string() else {
                    continue;
                };
                let Ok(skill_name) = ValidId::try_from(skill_name) else {
                    continue;
                };
                let dir = entry.path();
                if is_real(&dir.join("SKILL.md"), EntryKind::File)? {
                    by_name.insert(
                        skill_name.clone(),
                        ResolvedSkill {
                            name: skill_name,
                            source: SkillSource::Local,
                            dir,
                        },
                    );
                }
            }
        }

        Ok(by_name.into_values().collect())
    }

    /// Resolves shared and seat-local MCP definitions (`Local > Shared`), sorted by name.
    pub fn resolve_mcps(
        &self,
        name: &SeatName,
        cfg: &SeatConfig,
    ) -> Result<Vec<ResolvedMcp>, SeatError> {
        check_strict(&self.paths.shared_mcps(), EntryKind::Dir)?;
        let mut by_name = BTreeMap::new();

        for mcp in &cfg.mcps {
            let path = self.paths.shared_mcps().join(format!("{mcp}.json"));
            let Some(raw) = read_strict_file(&path)? else {
                return Err(SeatError::UnknownMcp(mcp.to_string()));
            };
            by_name.insert(
                mcp.clone(),
                ResolvedMcp {
                    name: mcp.clone(),
                    source: McpSource::Shared,
                    server: parse_mcp(&path, &raw)?,
                },
            );
        }

        let local_root = self.paths.seat_mcps(name);
        if check_strict(&local_root, EntryKind::Dir)? {
            for entry in fs::read_dir(&local_root)? {
                let entry = entry?;
                if entry.file_type()?.is_symlink() {
                    return Err(link_error(&entry.path()));
                }
                let Ok(fname) = entry.file_name().into_string() else {
                    return Err(SeatError::BadConfig(format!(
                        "non-UTF-8 entry in {}",
                        local_root.display()
                    )));
                };
                let Some(stem) = fname.strip_suffix(".json") else {
                    continue;
                };
                let stem: ValidId = stem
                    .parse()
                    .map_err(|_| SeatError::BadConfig(format!("invalid MCP name '{stem}'")))?;
                let path = entry.path();
                let Some(raw) = read_strict_file(&path)? else {
                    continue;
                };
                by_name.insert(
                    stem.clone(),
                    ResolvedMcp {
                        name: stem,
                        source: McpSource::Local,
                        server: parse_mcp(&path, &raw)?,
                    },
                );
            }
        }

        Ok(by_name.into_values().collect())
    }

    /// Lists all skills available to `name` from atm's store (`seat`, `default`, `library`),
    /// with `Local > Default > Library` precedence and `current` set when `cfg.skills` names it.
    /// Unreadable or symlinked entries are skipped rather than failing the request.
    pub fn list_skill_choices(&self, name: &SeatName, cfg: &SeatConfig) -> Vec<SeatChoice> {
        let defaults: BTreeSet<ValidId> = self
            .load_skill_defaults()
            .map(|d| d.skills.into_iter().collect())
            .unwrap_or_default();
        let selected: BTreeSet<&ValidId> = cfg.skills.iter().collect();
        let mut by_name: BTreeMap<ValidId, SeatChoice> = BTreeMap::new();

        self.collect_skill_choices(
            &self.paths.shared_skills(),
            |skill_name| {
                if defaults.contains(skill_name) {
                    ChoiceSource::Default
                } else {
                    ChoiceSource::Library
                }
            },
            &selected,
            &mut by_name,
        );
        self.collect_skill_choices(
            &self.paths.seat_skills(name),
            |_| ChoiceSource::Seat,
            &selected,
            &mut by_name,
        );

        for skill in &cfg.skills {
            by_name.entry(skill.clone()).or_insert_with(|| SeatChoice {
                kind: ChoiceKind::Skill,
                name: skill.to_string(),
                description: String::new(),
                source: ChoiceSource::Missing,
                current: true,
            });
        }

        let mut rows: Vec<SeatChoice> = by_name.into_values().collect();
        rows.sort_by(|a, b| a.source.cmp(&b.source).then_with(|| a.name.cmp(&b.name)));
        rows
    }

    fn collect_skill_choices(
        &self,
        root: &Path,
        source_for: impl Fn(&ValidId) -> ChoiceSource,
        selected: &BTreeSet<&ValidId>,
        out: &mut BTreeMap<ValidId, SeatChoice>,
    ) {
        if !matches!(is_real(root, EntryKind::Dir), Ok(true)) {
            return;
        }
        let Ok(entries) = fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            let Ok(skill_name) = entry.file_name().into_string() else {
                continue;
            };
            let Ok(skill_name) = ValidId::try_from(skill_name) else {
                continue;
            };
            let skill_md = entry.path().join("SKILL.md");
            let Ok(Some((text, _))) = read_untrusted_capped(&skill_md, MAX_SKILL_HEADER_BYTES)
            else {
                continue;
            };
            let source = source_for(&skill_name);
            let current = selected.contains(&skill_name);
            out.insert(
                skill_name.clone(),
                SeatChoice {
                    kind: ChoiceKind::Skill,
                    name: skill_name.to_string(),
                    description: skill_description(&text),
                    source,
                    current,
                },
            );
        }
    }

    /// Lists all MCP servers available to `name` from atm's store (`seat`, `library`),
    /// reading only `command` or `url` (never `args`, `env`, or `headers`) and scrubbing URLs
    /// to `url_origin` when `scrub_urls` is true.
    pub fn list_mcp_choices(
        &self,
        name: &SeatName,
        cfg: &SeatConfig,
        scrub_urls: bool,
    ) -> Vec<SeatChoice> {
        let selected: BTreeSet<&ValidId> = cfg.mcps.iter().collect();
        let mut by_name: BTreeMap<ValidId, SeatChoice> = BTreeMap::new();

        self.collect_mcp_choices(
            &self.paths.shared_mcps(),
            ChoiceSource::Library,
            &selected,
            scrub_urls,
            &mut by_name,
        );
        self.collect_mcp_choices(
            &self.paths.seat_mcps(name),
            ChoiceSource::Seat,
            &selected,
            scrub_urls,
            &mut by_name,
        );

        for mcp in &cfg.mcps {
            by_name.entry(mcp.clone()).or_insert_with(|| SeatChoice {
                kind: ChoiceKind::Mcp,
                name: mcp.to_string(),
                description: String::new(),
                source: ChoiceSource::Missing,
                current: true,
            });
        }

        let mut rows: Vec<SeatChoice> = by_name.into_values().collect();
        rows.sort_by(|a, b| a.source.cmp(&b.source).then_with(|| a.name.cmp(&b.name)));
        rows
    }

    fn collect_mcp_choices(
        &self,
        root: &Path,
        source: ChoiceSource,
        selected: &BTreeSet<&ValidId>,
        scrub_urls: bool,
        out: &mut BTreeMap<ValidId, SeatChoice>,
    ) {
        const MAX_MCP_JSON_BYTES: usize = 256 * 1024;
        if !matches!(is_real(root, EntryKind::Dir), Ok(true)) {
            return;
        }
        let Ok(entries) = fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                continue;
            }
            let Ok(fname) = entry.file_name().into_string() else {
                continue;
            };
            let Some(stem) = fname.strip_suffix(".json") else {
                continue;
            };
            let Ok(mcp_name) = ValidId::try_from(stem.to_owned()) else {
                continue;
            };
            let Ok(Some((raw, truncated))) =
                read_untrusted_capped(&entry.path(), MAX_MCP_JSON_BYTES)
            else {
                continue;
            };
            if truncated {
                continue;
            }
            let Ok(summary) = serde_json::from_str::<McpChoiceSummary>(&raw) else {
                continue;
            };
            let Some(description) = summary.description(scrub_urls) else {
                continue;
            };
            let current = selected.contains(&mcp_name);
            out.insert(
                mcp_name.clone(),
                SeatChoice {
                    kind: ChoiceKind::Mcp,
                    name: mcp_name.to_string(),
                    description,
                    source,
                    current,
                },
            );
        }
    }

    /// Resolve the definition once, before the daemon takes the seat-tree lock.
    pub(crate) fn prepare_write(
        &self,
        name: &SeatName,
        cfg: SeatConfig,
    ) -> Result<PreparedSeatWrite, SeatError> {
        reject_if_symlink(&self.paths.seats())?;
        reject_if_symlink(&self.paths.seat(name))?;
        validate_config(name, &cfg)?;
        let skills = self.resolve_skills(name, &cfg)?;
        let mcps = self.resolve_mcps(name, &cfg)?;
        let toml_text =
            toml::to_string_pretty(&cfg).map_err(|e| SeatError::BadConfig(e.to_string()))?;
        Ok(PreparedSeatWrite {
            cfg,
            skills,
            mcps,
            toml_text,
        })
    }

    /// Creates a new seat folder and seeds its config, responsibilities, soul and handover files.
    pub fn create(&self, params: &SeatNewParams) -> Result<SeatView, SeatError> {
        self.check_create_target(&params.name)?;
        let prepared = self.prepare_write(&params.name, config_for_new(params))?;
        self.write_new(params, prepared)
    }

    fn check_create_target(&self, name: &SeatName) -> Result<(), SeatError> {
        reject_if_symlink(&self.paths.seats())?;
        reject_if_symlink(&self.paths.seat(name))?;
        reject_if_symlink(&self.paths.seat_config(name))?;
        if self.exists(name) {
            return Err(SeatError::AlreadyExists(name.to_string()));
        }
        Ok(())
    }

    pub(crate) fn write_new(
        &self,
        params: &SeatNewParams,
        prepared: PreparedSeatWrite,
    ) -> Result<SeatView, SeatError> {
        self.check_create_target(&params.name)?;
        let PreparedSeatWrite {
            cfg,
            skills,
            mcps,
            toml_text,
        } = prepared;
        if let Some(text) = &params.soul {
            validate_soul(&self.paths.seat_soul(&params.name), text.as_bytes())?;
        }
        ensure_dir_0700(&self.paths.seats())?;
        ensure_dir_0700(&self.paths.seat(&params.name))?;
        let notes_dir = self.paths.seat_notes(&params.name);
        let skills_dir = self.paths.seat_skills(&params.name);
        ensure_dir_0700(&notes_dir)?;
        ensure_dir_0700(&skills_dir)?;
        let soul_bytes = self.save_soul(&params.name, params.soul.as_deref())?;

        crate::fs_atomic::write_private(
            &self.paths.seat_responsibilities(&params.name),
            params.responsibilities.as_bytes(),
        )?;
        crate::fs_atomic::write_private(&notes_dir.join("handover.md"), b"")?;
        crate::fs_atomic::write_private(
            &self.paths.seat_config(&params.name),
            toml_text.as_bytes(),
        )?;

        Ok(build_view(
            params.name.to_string(),
            false,
            cfg,
            params.responsibilities.clone(),
            soul_bytes,
            skills,
            mcps,
        ))
    }

    /// Patches an existing seat atomically without disturbing `notes/` or `skills/`.
    pub fn update(&self, params: &SeatUpdateParams) -> Result<SeatView, SeatError> {
        let cfg = merge_update(self.load_config(&params.name)?, params)?;
        let prepared = self.prepare_write(&params.name, cfg)?;
        self.write_update(params, prepared)
    }

    /// Writes the same prospective config and returns the assets the caller has already checked.
    pub(crate) fn write_update(
        &self,
        params: &SeatUpdateParams,
        prepared: PreparedSeatWrite,
    ) -> Result<SeatView, SeatError> {
        let PreparedSeatWrite {
            cfg,
            skills,
            mcps,
            toml_text,
        } = prepared;
        let existing_resp = self.load_responsibilities(&params.name)?;
        let responsibilities = params
            .responsibilities
            .as_ref()
            .unwrap_or(&existing_resp)
            .clone();

        let soul_bytes = match &params.soul {
            Some(text) => self.save_soul(&params.name, Some(text))?,
            None => self.soul_bytes(&params.name)?,
        };

        crate::fs_atomic::write_private(
            &self.paths.seat_config(&params.name),
            toml_text.as_bytes(),
        )?;
        if params.responsibilities.is_some() {
            crate::fs_atomic::write_private(
                &self.paths.seat_responsibilities(&params.name),
                responsibilities.as_bytes(),
            )?;
        }

        Ok(build_view(
            params.name.to_string(),
            false,
            cfg,
            responsibilities,
            soul_bytes,
            skills,
            mcps,
        ))
    }

    /// Removes `seats/<name>/` recursively; leaves `messages/log.jsonl` untouched.
    pub fn remove(&self, name: &SeatName) -> Result<bool, SeatError> {
        if !check_strict(&self.paths.seats(), EntryKind::Dir)?
            || !check_strict(&self.paths.seat(name), EntryKind::Dir)?
            || !check_strict(&self.paths.seat_config(name), EntryKind::File)?
        {
            return Err(SeatError::NotFound(name.to_string()));
        }
        fs::remove_dir_all(self.paths.seat(name))?;
        Ok(true)
    }

    /// Builds the public discovery view for a seat (never reads `notes/`).
    pub fn view(&self, name: &SeatName, running: bool) -> Result<SeatView, SeatError> {
        let cfg = self.load_config(name)?;
        let responsibilities = self.load_responsibilities(name)?;
        let soul_bytes = self.soul_bytes(name)?;
        let skills = self.resolve_skills(name, &cfg)?;
        let mcps = self.resolve_mcps(name, &cfg)?;
        Ok(build_view(
            name.to_string(),
            running,
            cfg,
            responsibilities,
            soul_bytes,
            skills,
            mcps,
        ))
    }

    /// Builds the startup `SeatBrief`, capping `responsibilities.md` and `notes/handover.md` safely.
    pub fn build_brief(&self, name: &SeatName) -> Result<SeatBrief, SeatError> {
        self.load_config(name)?;
        let raw_resp = self.load_responsibilities(name)?;
        let (responsibilities, responsibilities_truncated) =
            truncate_utf8(&raw_resp, MAX_BRIEF_SECTION_BYTES);

        let notes_dir = self.paths.seat_notes(name);
        let handover_path = notes_dir.join("handover.md");
        let mut handover = String::new();
        let mut handover_truncated = false;
        let mut other_notes = Vec::new();

        // `notes/` is seat-writable: skip links, dotfiles, and non-regular entries so the seat still starts.
        if is_real(&notes_dir, EntryKind::Dir)? {
            if let Some((text, truncated)) =
                read_untrusted_capped(&handover_path, MAX_BRIEF_SECTION_BYTES)?
            {
                handover = text;
                handover_truncated = truncated;
            }
            for entry in fs::read_dir(&notes_dir)? {
                let entry = entry?;
                if !entry.file_type()?.is_file() {
                    continue;
                }
                let Ok(fname) = entry.file_name().into_string() else {
                    continue;
                };
                if fname == "handover.md" || fname.starts_with('.') {
                    continue;
                }
                other_notes.push(fname);
            }
            other_notes.sort();
        }

        Ok(SeatBrief {
            name: name.to_string(),
            fallback_soul: None,
            responsibilities,
            responsibilities_path: self.paths.seat_responsibilities(name),
            responsibilities_truncated,
            notes_dir,
            handover_path,
            handover,
            handover_truncated,
            other_notes,
            local_skills_dir: self.paths.seat_skills(name),
            schedules: Vec::new(),
        })
    }

    fn load_skill_defaults(&self) -> Result<SkillDefaults, SeatError> {
        let path = self.paths.skill_defaults();
        match read_strict_file(&path)? {
            Some(raw) => toml::from_str(&raw)
                .map_err(|e| SeatError::BadConfig(format!("{}: {e}", path.display()))),
            None => Ok(SkillDefaults::default()),
        }
    }

    fn add_shared_skills(
        &self,
        names: &[ValidId],
        source: SkillSource,
        out: &mut BTreeMap<ValidId, ResolvedSkill>,
    ) -> Result<(), SeatError> {
        for skill in names {
            let dir = self.paths.shared_skills().join(skill);
            if !check_strict(&dir, EntryKind::Dir)?
                || !check_strict(&dir.join("SKILL.md"), EntryKind::File)?
            {
                return Err(SeatError::UnknownSkill(skill.to_string()));
            }
            out.insert(
                skill.clone(),
                ResolvedSkill {
                    name: skill.clone(),
                    source,
                    dir,
                },
            );
        }
        Ok(())
    }
}

fn build_view(
    name: String,
    running: bool,
    cfg: SeatConfig,
    responsibilities: String,
    soul_bytes: Option<u64>,
    skills: Vec<ResolvedSkill>,
    mcps: Vec<ResolvedMcp>,
) -> SeatView {
    SeatView {
        name,
        running,
        unboxed: false,
        summary: cfg.summary,
        lead: cfg.lead,
        section: cfg.section,
        voice: cfg.voice,
        responsibilities,
        soul_bytes,
        harness: cfg.harness,
        model: cfg.model,
        effort: cfg.effort,
        dir: cfg.dir,
        manage: cfg.manage,
        sandbox: cfg.sandbox,
        skills,
        mcps,
    }
}

fn section_name(text: &str) -> Result<Option<String>, SeatError> {
    if text.contains(['\n', '\r', '\x0b', '\x0c', '\u{85}', '\u{2028}', '\u{2029}']) {
        return Err(SeatError::InvalidSetting(
            "a section name must be one line".into(),
        ));
    }
    let name = text.trim();
    if name.chars().count() > 40 {
        return Err(SeatError::InvalidSetting(
            "a section name must be at most 40 characters".into(),
        ));
    }
    Ok((!name.is_empty()).then(|| name.to_owned()))
}

fn validate_config(name: &SeatName, cfg: &SeatConfig) -> Result<(), SeatError> {
    if cfg.lead.as_deref() == Some(name.as_str()) {
        return Err(SeatError::InvalidSetting(format!(
            "seat '{name}' cannot be its own lead"
        )));
    }
    if cfg
        .sandbox
        .logins
        .as_ref()
        .is_some_and(|l| l.is_empty() || cfg.sandbox.auth_dir.is_some())
    {
        return Err(SeatError::InvalidSetting(
            "use a nonempty login list or auth_dir, not both".into(),
        ));
    }
    if let Some(path) = cfg.dir.as_deref() {
        if !path.is_absolute() && !path.starts_with("~") {
            return Err(SeatError::RelativeDir(path.to_path_buf()));
        }
    }
    Ok(())
}

fn parse_mcp(path: &Path, raw: &str) -> Result<McpServer, SeatError> {
    serde_json::from_str(raw).map_err(|e| SeatError::BadConfig(format!("{}: {e}", path.display())))
}

/// Streaming MCP JSON reader for `seat.choices`: extracts only `command` and `url`, skipping `args`, `env`, and `headers`.
struct McpChoiceSummary {
    command: Option<String>,
    url: Option<String>,
}

impl McpChoiceSummary {
    fn description(self, scrub_urls: bool) -> Option<String> {
        if let Some(cmd) = self.command.filter(|s| !s.is_empty()) {
            return Some(command_name(&cmd));
        }
        let url = self.url.filter(|s| !s.is_empty())?;
        Some(if scrub_urls { url_origin(&url) } else { url })
    }
}

impl<'de> Deserialize<'de> for McpChoiceSummary {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SummaryVisitor;
        impl<'de> Visitor<'de> for SummaryVisitor {
            type Value = McpChoiceSummary;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an MCP server JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut command = None;
                let mut url = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "command" => command = map.next_value::<Option<String>>()?,
                        "url" => url = map.next_value::<Option<String>>()?,
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(McpChoiceSummary { command, url })
            }
        }
        deserializer.deserialize_map(SummaryVisitor)
    }
}

fn link_error(path: &Path) -> SeatError {
    SeatError::BadConfig(format!(
        "symbolic link is not allowed at {}",
        path.display()
    ))
}

fn reject_if_symlink(path: &Path) -> Result<(), SeatError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(link_error(path)),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn check_strict(path: &Path, expected: EntryKind) -> Result<bool, SeatError> {
    Ok(strict_metadata(path, expected)?.is_some())
}

fn strict_metadata(path: &Path, expected: EntryKind) -> Result<Option<fs::Metadata>, SeatError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(link_error(path)),
        Ok(meta) if !expected.matches(meta.file_type()) => Err(SeatError::BadConfig(format!(
            "expected {} at {}",
            expected.label(),
            path.display()
        ))),
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn open_strict_file(path: &Path) -> Result<Option<fs::File>, SeatError> {
    if !check_strict(path, EntryKind::File)? {
        return Ok(None);
    }
    let file = match open_nofollow(path) {
        Ok(f) => f,
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(link_error(path)),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !file.metadata()?.file_type().is_file() {
        return Err(SeatError::BadConfig(format!(
            "expected regular file at {}",
            path.display()
        )));
    }
    Ok(Some(file))
}

fn read_strict_file(path: &Path) -> Result<Option<String>, SeatError> {
    let Some(mut file) = open_strict_file(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    decode_utf8(path, bytes).map(Some)
}

fn decode_utf8(path: &Path, bytes: Vec<u8>) -> Result<String, SeatError> {
    String::from_utf8(bytes).map_err(|e| SeatError::BadConfig(format!("{}: {e}", path.display())))
}

fn validate_soul(path: &Path, bytes: &[u8]) -> Result<(), SeatError> {
    let invalid = |reason| SeatError::InvalidSoul {
        path: path.to_path_buf(),
        reason,
    };
    if bytes.len() > MAX_SOUL_BYTES {
        return Err(invalid(format!(
            "exceeds the {MAX_SOUL_BYTES}-byte soul limit"
        )));
    }
    if bytes.contains(&0) {
        return Err(invalid(
            "contains a NUL byte and cannot be used in a system prompt argument".into(),
        ));
    }
    Ok(())
}

fn check_soul_inode(path: &Path, meta: &fs::Metadata) -> Result<(), SeatError> {
    // A writable soul alias must never expose another host file to the box.
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(SeatError::BadConfig(format!(
            "expected a regular file without hard links at {}",
            path.display()
        )));
    }
    Ok(())
}

fn open_writable_soul(path: &Path) -> Result<fs::File, SeatError> {
    let mut options = OpenOptions::new();
    options
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = if check_strict(path, EntryKind::File)? {
        options.open(path)
    } else {
        options.create_new(true).mode(0o600).open(path)
    }
    .map_err(|error| {
        SeatError::BadConfig(format!(
            "cannot open {} for writing: {error}",
            path.display()
        ))
    })?;
    check_soul_inode(path, &file.metadata()?)?;
    Ok(file)
}

fn nonempty_size(bytes: u64) -> Option<u64> {
    (bytes != 0).then_some(bytes)
}

fn is_real(path: &Path, expected: EntryKind) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(expected.matches(meta.file_type())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn open_nofollow(path: &Path) -> io::Result<fs::File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn read_untrusted_capped(path: &Path, limit: usize) -> io::Result<Option<(String, bool)>> {
    if !is_real(path, EntryKind::File)? {
        return Ok(None);
    }
    let file = match open_nofollow(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(libc::ELOOP) => {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    if !file.metadata()?.file_type().is_file() {
        return Ok(None);
    }
    let mut buf = Vec::new();
    file.take((limit + 1) as u64).read_to_end(&mut buf)?;
    let truncated = buf.len() > limit;
    if truncated {
        buf.truncate(limit);
    }
    let bytes = match String::from_utf8(buf) {
        Ok(s) => return Ok(Some((s, truncated))),
        Err(e) => e.into_bytes(),
    };
    // Drop any incomplete trailing UTF-8 sequence created by the byte cap.
    let mut end = bytes.len();
    if truncated {
        for i in end.saturating_sub(3)..end {
            if let Some(tail) = bytes.get(i..end) {
                if let Err(e) = std::str::from_utf8(tail) {
                    if e.valid_up_to() == 0 && e.error_len().is_none() {
                        end = i;
                        break;
                    }
                }
            }
        }
    }
    let text = String::from_utf8_lossy(bytes.get(..end).unwrap_or_default()).into_owned();
    Ok(Some((text, truncated)))
}

fn truncate_utf8(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text.get(..end).unwrap_or_default().to_owned(), true)
}

fn ensure_dir_0700(path: &Path) -> Result<(), SeatError> {
    reject_if_symlink(path)?;
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use atm_sandbox::SandboxConfig;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    fn new_params(name: &str) -> SeatNewParams {
        SeatNewParams {
            name: name.parse().unwrap(),
            summary: String::new(),
            lead: None,
            voice: None,
            responsibilities: String::new(),
            soul: None,
            harness: None,
            model: None,
            effort: None,
            dir: None,
            skills: Vec::new(),
            mcps: Vec::new(),
            manage: false,
            sandbox: SandboxConfig::default(),
        }
    }

    fn write_skill(dir: &Path, name: &str, content: &str) {
        let skill_dir = dir.join(name);
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), content).unwrap();
    }

    #[test]
    fn seat_toml_round_trips_with_or_without_voice() {
        let old = "summary = 'Reviews PRs'\nlead = 'chief'\nmanage = true\n";
        for (text, expected) in [
            (old.to_owned(), None),
            (format!("{old}voice = 'voice-2'\n"), Some("voice-2")),
        ] {
            let cfg: SeatConfig = toml::from_str(&text).unwrap();
            assert_eq!(cfg.summary, "Reviews PRs");
            assert_eq!(cfg.lead.as_deref(), Some("chief"));
            assert!(cfg.manage);
            assert_eq!(cfg.voice.as_deref(), expected);
            let written = toml::to_string_pretty(&cfg).unwrap();
            assert_eq!(written.contains("voice ="), expected.is_some());
            assert_eq!(toml::from_str::<SeatConfig>(&written).unwrap(), cfg);
        }
        let invalid = toml::from_str::<SeatConfig>("voice = 'Bad_Name'").unwrap_err();
        assert!(invalid.to_string().contains("lowercase ASCII"));
    }

    #[test]
    fn a_bad_section_name_does_not_prevent_loading_a_seat() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let name = "reviewer".parse().unwrap();
        fs::create_dir_all(paths.seat(&name)).unwrap();
        let path = paths.seat_config(&name);
        let store = SeatStore::new(paths);
        for bad in [
            r#""Code\nreview""#.to_owned(),
            format!("'{}'", "a".repeat(41)),
        ] {
            fs::write(&path, format!("summary = 'Reviews PRs'\nsection = {bad}\n")).unwrap();
            let cfg = store.load_config(&name).unwrap();
            assert_eq!(cfg.summary, "Reviews PRs");
            assert_eq!(cfg.section, None);
        }
    }

    #[test]
    fn soul_is_optional_and_capped_in_bytes_without_truncation() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let store = SeatStore::new(paths.clone());
        let params = new_params("reviewer");
        store.create(&params).unwrap();
        let name = &params.name;
        let path = paths.seat_soul(name);
        assert!(path.is_file());
        assert_eq!(store.load_soul(name).unwrap(), None);
        assert_eq!(store.view(name, false).unwrap().soul_bytes, None);
        fs::remove_file(&path).unwrap();
        assert_eq!(store.load_soul(name).unwrap(), None);
        assert_eq!(store.ensure_soul(name).unwrap(), path);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let exactly = "é".repeat(MAX_SOUL_BYTES / 2);
        fs::write(&path, &exactly).unwrap();
        assert_eq!(store.load_soul(name).unwrap(), Some(exactly.clone()));
        fs::write(&path, format!("{exactly}!")).unwrap();
        let err = store.load_soul(name).unwrap_err();
        assert!(
            matches!(&err, SeatError::InvalidSoul { path: found, reason }
            if found == &path && reason == &format!("exceeds the {MAX_SOUL_BYTES}-byte soul limit")),
            "{err}"
        );
        assert_eq!(
            store.view(name, false).unwrap().soul_bytes,
            Some((MAX_SOUL_BYTES + 1) as u64)
        );
    }

    #[test]
    fn soul_refuses_links_non_files_invalid_utf8_and_nul() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let store = SeatStore::new(paths.clone());
        let params = new_params("reviewer");
        store.create(&params).unwrap();
        let path = paths.seat_soul(&params.name);
        fs::remove_file(&path).unwrap();
        symlink(paths.seat_config(&params.name), &path).unwrap();
        let check = |expected: &str| {
            let err = store.load_soul(&params.name).unwrap_err().to_string();
            assert!(err.contains("soul.md") && err.contains(expected), "{err}");
        };
        check("symbolic link");
        assert!(store.ensure_soul(&params.name).is_err());
        fs::remove_file(&path).unwrap();
        fs::hard_link(paths.seat_config(&params.name), &path).unwrap();
        check("without hard links");
        assert!(store
            .save_soul(&params.name, Some("do not overwrite the config"))
            .is_err());
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        check("regular file");
        fs::remove_dir(&path).unwrap();
        fs::write(&path, [0xff]).unwrap();
        check("utf-8");
        fs::write(&path, "text\0more text").unwrap();
        check("NUL byte");
    }

    #[test]
    fn create_load_update_and_remove_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let store = SeatStore::new(paths.clone());

        assert!(store.list_names().unwrap().is_empty());
        assert!(!store.exists(&"reviewer".parse().unwrap()));

        write_skill(&paths.shared_skills(), "review", "# review\n");
        write_skill(&paths.shared_skills(), "security", "# security\n");
        fs::create_dir_all(paths.shared_mcps()).unwrap();
        fs::write(
            paths.shared_mcps().join("github.json"),
            r#"{"command":"gh-mcp","args":["--ro"]}"#,
        )
        .unwrap();

        let mut params = new_params("reviewer");
        params.summary = "Reviews PRs".into();
        params.responsibilities = "Check correctness and tests.".into();
        params.harness = Some("claude".into());
        params.model = Some("claude-sonnet-5-5".into());
        params.dir = Some(PathBuf::from("~/git/new-atm"));
        params.skills = vec!["review".parse().unwrap()];
        params.mcps = vec!["github".parse().unwrap()];
        params.manage = true;
        params.sandbox = SandboxConfig {
            offline: true,
            ..SandboxConfig::default()
        };

        let created = store.create(&params).unwrap();
        assert_eq!(created.name, "reviewer");
        assert!(!created.running);
        assert_eq!(created.summary, "Reviews PRs");
        assert_eq!(created.responsibilities, "Check correctness and tests.");
        assert_eq!(created.harness.as_deref(), Some("claude"));
        assert_eq!(created.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(created.dir, Some(PathBuf::from("~/git/new-atm")));
        assert!(created.manage);
        assert!(created.sandbox.offline);
        assert_eq!(
            created.skills,
            vec![ResolvedSkill {
                name: "review".parse().unwrap(),
                source: SkillSource::Shared,
                dir: paths.shared_skills().join("review"),
            }]
        );
        assert_eq!(created.mcps.len(), 1);
        assert_eq!(created.mcps[0].name, "github");

        // On-disk files and 0700 folder modes.
        assert!(store.exists(&"reviewer".parse().unwrap()));
        assert!(paths.seat_config(&"reviewer".parse().unwrap()).is_file());
        assert!(paths
            .seat_responsibilities(&"reviewer".parse().unwrap())
            .is_file());
        assert_eq!(
            fs::read_to_string(
                paths
                    .seat_notes(&"reviewer".parse().unwrap())
                    .join("handover.md")
            )
            .unwrap(),
            ""
        );
        assert!(paths.seat_skills(&"reviewer".parse().unwrap()).is_dir());
        for dir in [
            paths.seat(&"reviewer".parse().unwrap()),
            paths.seat_notes(&"reviewer".parse().unwrap()),
            paths.seat_skills(&"reviewer".parse().unwrap()),
        ] {
            assert_eq!(
                fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }

        // Duplicate create fails with AlreadyExists.
        assert!(matches!(
            store.create(&params),
            Err(SeatError::AlreadyExists(ref n)) if n == "reviewer"
        ));

        // Leave notes and a message log entry to confirm update and remove preserve them.
        fs::write(
            paths
                .seat_notes(&"reviewer".parse().unwrap())
                .join("handover.md"),
            "keep me\n",
        )
        .unwrap();
        fs::create_dir_all(paths.messages()).unwrap();
        fs::write(paths.log(), "{\"id\":\"m1\"}\n").unwrap();

        let loaded = store.load_config(&"reviewer".parse().unwrap()).unwrap();
        assert_eq!(loaded.summary, "Reviews PRs");
        assert_eq!(loaded.skills, vec!["review"]);

        // Failed update leaves disk untouched.
        assert!(matches!(
            store.update(&SeatUpdateParams {
                name: "reviewer".parse().unwrap(),
                summary: Some("should not persist".into()),
                lead: None,
                section: None,
                voice: None,
                logins: None,
                responsibilities: Some("should not persist".into()),
                soul: None,
                harness: None,
                model: None,
                effort: None,
                dir: None,
                skills: Some(vec!["nonexistent".parse().unwrap()]),
                mcps: None,
                manage: None,
                sandbox: None,
                drop: vec![],
                ro_add: vec![],
                rw_add: vec![],
            }),
            Err(SeatError::UnknownSkill(ref s)) if s == "nonexistent"
        ));
        assert_eq!(
            store
                .load_config(&"reviewer".parse().unwrap())
                .unwrap()
                .summary,
            "Reviews PRs"
        );
        assert_eq!(
            store
                .load_responsibilities(&"reviewer".parse().unwrap())
                .unwrap(),
            "Check correctness and tests."
        );

        let updated = store
            .update(&SeatUpdateParams {
                name: "reviewer".parse().unwrap(),
                summary: Some("Reviews PRs deeply".into()),
                lead: None,
                section: None,
                voice: None,
                logins: None,
                responsibilities: None,
                soul: None,
                harness: None,
                model: Some(None),
                effort: None,
                dir: Some(None),
                skills: Some(vec!["security".parse().unwrap()]),
                mcps: None,
                manage: None,
                sandbox: None,
                drop: vec![],
                ro_add: vec![],
                rw_add: vec![],
            })
            .unwrap();
        assert_eq!(updated.summary, "Reviews PRs deeply");
        assert_eq!(updated.responsibilities, "Check correctness and tests.");
        assert_eq!(updated.harness.as_deref(), Some("claude"));
        assert_eq!(updated.model, None);
        assert_eq!(updated.dir, None);
        assert!(updated.manage);
        assert!(updated.sandbox.offline);
        assert_eq!(updated.skills.len(), 1);
        assert_eq!(updated.skills[0].name, "security");
        assert_eq!(updated.mcps.len(), 1);
        assert_eq!(
            fs::read_to_string(
                paths
                    .seat_notes(&"reviewer".parse().unwrap())
                    .join("handover.md")
            )
            .unwrap(),
            "keep me\n"
        );

        // Another seat to check list_names sorting; stray non-seat entries are ignored.
        store.create(&new_params("alpha")).unwrap();
        fs::write(paths.seats().join("stray.txt"), "x").unwrap();
        fs::create_dir_all(paths.seats().join("incomplete")).unwrap();
        assert_eq!(store.list_names().unwrap(), vec!["alpha", "reviewer"]);

        assert!(store.remove(&"reviewer".parse().unwrap()).unwrap());
        assert!(!store.exists(&"reviewer".parse().unwrap()));
        assert!(!paths.seat(&"reviewer".parse().unwrap()).exists());
        assert_eq!(
            fs::read_to_string(paths.log()).unwrap(),
            "{\"id\":\"m1\"}\n"
        );
        assert!(matches!(
            store.remove(&"reviewer".parse().unwrap()),
            Err(SeatError::NotFound(ref n)) if n == "reviewer"
        ));
    }

    #[test]
    fn resolve_skills_merges_baseline_shared_and_local_with_local_override() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let store = SeatStore::new(paths.clone());

        write_skill(&paths.shared_skills(), "base-only", "# base-only\n");
        write_skill(&paths.shared_skills(), "base-to-shared", "# base\n");
        write_skill(&paths.shared_skills(), "base-to-local", "# base\n");
        write_skill(&paths.shared_skills(), "shared-only", "# shared-only\n");
        write_skill(&paths.shared_skills(), "shared-to-local", "# shared\n");
        fs::write(
            paths.skill_defaults(),
            "skills = [\"base-to-local\", \"base-only\", \"base-to-shared\"]\n",
        )
        .unwrap();

        let mut params = new_params("coder");
        params.skills = vec![
            "shared-to-local".parse().unwrap(),
            "base-to-shared".parse().unwrap(),
            "shared-only".parse().unwrap(),
        ];
        store.create(&params).unwrap();

        write_skill(
            &paths.seat_skills(&"coder".parse().unwrap()),
            "base-to-local",
            "# local\n",
        );
        write_skill(
            &paths.seat_skills(&"coder".parse().unwrap()),
            "shared-to-local",
            "# local\n",
        );
        write_skill(
            &paths.seat_skills(&"coder".parse().unwrap()),
            "local-only",
            "# local-only\n",
        );

        let cfg = store.load_config(&"coder".parse().unwrap()).unwrap();
        let resolved = store
            .resolve_skills(&"coder".parse().unwrap(), &cfg)
            .unwrap();
        let expected = vec![
            ResolvedSkill {
                name: "base-only".parse().unwrap(),
                source: SkillSource::Baseline,
                dir: paths.shared_skills().join("base-only"),
            },
            ResolvedSkill {
                name: "base-to-local".parse().unwrap(),
                source: SkillSource::Local,
                dir: paths
                    .seat_skills(&"coder".parse().unwrap())
                    .join("base-to-local"),
            },
            ResolvedSkill {
                name: "base-to-shared".parse().unwrap(),
                source: SkillSource::Shared,
                dir: paths.shared_skills().join("base-to-shared"),
            },
            ResolvedSkill {
                name: "local-only".parse().unwrap(),
                source: SkillSource::Local,
                dir: paths
                    .seat_skills(&"coder".parse().unwrap())
                    .join("local-only"),
            },
            ResolvedSkill {
                name: "shared-only".parse().unwrap(),
                source: SkillSource::Shared,
                dir: paths.shared_skills().join("shared-only"),
            },
            ResolvedSkill {
                name: "shared-to-local".parse().unwrap(),
                source: SkillSource::Local,
                dir: paths
                    .seat_skills(&"coder".parse().unwrap())
                    .join("shared-to-local"),
            },
        ];
        assert_eq!(resolved, expected);

        // Missing shared skill fails with UnknownSkill.
        let bad_shared = SeatConfig {
            skills: vec!["no-such-skill".parse().unwrap()],
            ..SeatConfig::default()
        };
        assert!(matches!(
            store.resolve_skills(&"coder".parse().unwrap(), &bad_shared),
            Err(SeatError::UnknownSkill(ref s)) if s == "no-such-skill"
        ));

        // Missing baseline skill fails with UnknownSkill.
        fs::write(paths.skill_defaults(), "skills = [\"missing-base\"]\n").unwrap();
        assert!(matches!(
            store.resolve_skills(&"coder".parse().unwrap(), &cfg),
            Err(SeatError::UnknownSkill(ref s)) if s == "missing-base"
        ));
    }

    #[test]
    fn resolve_mcps_loads_stdio_and_http_with_local_override_and_rejects_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let store = SeatStore::new(paths.clone());

        fs::create_dir_all(paths.shared_mcps()).unwrap();
        fs::write(
            paths.shared_mcps().join("zeta.json"),
            r#"{"command":"srv","args":["a"],"env":{"K":"V"}}"#,
        )
        .unwrap();
        fs::write(
            paths.shared_mcps().join("alpha.json"),
            r#"{"url":"https://shared.example/mcp","headers":{"X-A":"1"}}"#,
        )
        .unwrap();

        let mut params = new_params("ops");
        params.mcps = vec!["zeta".parse().unwrap(), "alpha".parse().unwrap()];
        store.create(&params).unwrap();

        fs::create_dir_all(paths.seat_mcps(&"ops".parse().unwrap())).unwrap();
        fs::write(
            paths.seat_mcps(&"ops".parse().unwrap()).join("alpha.json"),
            r#"{"url":"https://local.example/mcp"}"#,
        )
        .unwrap();
        fs::write(
            paths.seat_mcps(&"ops".parse().unwrap()).join("beta.json"),
            r#"{"command":"local-bin"}"#,
        )
        .unwrap();

        let cfg = store.load_config(&"ops".parse().unwrap()).unwrap();
        let mcps = store.resolve_mcps(&"ops".parse().unwrap(), &cfg).unwrap();
        assert_eq!(
            mcps,
            vec![
                ResolvedMcp {
                    name: "alpha".parse().unwrap(),
                    source: McpSource::Local,
                    server: McpServer::Http {
                        url: "https://local.example/mcp".into(),
                        headers: BTreeMap::new(),
                    },
                },
                ResolvedMcp {
                    name: "beta".parse().unwrap(),
                    source: McpSource::Local,
                    server: McpServer::Stdio {
                        command: "local-bin".into(),
                        args: Vec::new(),
                        env: BTreeMap::new(),
                    },
                },
                ResolvedMcp {
                    name: "zeta".parse().unwrap(),
                    source: McpSource::Shared,
                    server: McpServer::Stdio {
                        command: "srv".into(),
                        args: vec!["a".into()],
                        env: BTreeMap::from([("K".into(), "V".into())]),
                    },
                },
            ]
        );

        let missing = SeatConfig {
            mcps: vec!["ghost".parse().unwrap()],
            ..SeatConfig::default()
        };
        assert!(matches!(
            store.resolve_mcps(&"ops".parse().unwrap(), &missing),
            Err(SeatError::UnknownMcp(ref m)) if m == "ghost"
        ));

        fs::write(paths.shared_mcps().join("broken.json"), "{").unwrap();
        let broken = SeatConfig {
            mcps: vec!["broken".parse().unwrap()],
            ..SeatConfig::default()
        };
        assert!(matches!(
            store.resolve_mcps(&"ops".parse().unwrap(), &broken),
            Err(SeatError::BadConfig(_))
        ));
    }

    #[test]
    fn view_omits_private_notes_while_brief_includes_handover_and_lists_other_notes() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let store = SeatStore::new(paths.clone());

        assert!(matches!(
            store.view(&"missing".parse().unwrap(), false),
            Err(SeatError::NotFound(ref n)) if n == "missing"
        ));
        assert!(matches!(
            store.build_brief(&"missing".parse().unwrap()),
            Err(SeatError::NotFound(ref n)) if n == "missing"
        ));

        let mut params = new_params("analyst");
        params.summary = "Reads logs".into();
        params.responsibilities = "Analyze incidents.".into();
        store.create(&params).unwrap();

        fs::write(
            paths
                .seat_notes(&"analyst".parse().unwrap())
                .join("handover.md"),
            "SECRET_HANDOVER_TEXT",
        )
        .unwrap();
        fs::write(
            paths
                .seat_notes(&"analyst".parse().unwrap())
                .join("zeta.md"),
            "z",
        )
        .unwrap();
        fs::write(
            paths
                .seat_notes(&"analyst".parse().unwrap())
                .join("alpha.txt"),
            "a",
        )
        .unwrap();
        fs::write(
            paths
                .seat_notes(&"analyst".parse().unwrap())
                .join(".hidden"),
            "dot",
        )
        .unwrap();
        fs::create_dir_all(paths.seat_notes(&"analyst".parse().unwrap()).join("subdir")).unwrap();

        let view = store.view(&"analyst".parse().unwrap(), true).unwrap();
        assert!(view.running);
        assert_eq!(view.summary, "Reads logs");
        assert_eq!(view.responsibilities, "Analyze incidents.");
        let serialized = serde_json::to_string(&view).unwrap();
        assert!(!serialized.contains("SECRET_HANDOVER_TEXT"));

        let brief = store.build_brief(&"analyst".parse().unwrap()).unwrap();
        assert_eq!(brief.name, "analyst");
        assert_eq!(brief.responsibilities, "Analyze incidents.");
        assert!(!brief.responsibilities_truncated);
        assert_eq!(
            brief.responsibilities_path,
            paths.seat_responsibilities(&"analyst".parse().unwrap())
        );
        assert_eq!(
            brief.notes_dir,
            paths.seat_notes(&"analyst".parse().unwrap())
        );
        assert_eq!(
            brief.handover_path,
            paths
                .seat_notes(&"analyst".parse().unwrap())
                .join("handover.md")
        );
        assert_eq!(brief.handover, "SECRET_HANDOVER_TEXT");
        assert!(!brief.handover_truncated);
        assert_eq!(brief.other_notes, vec!["alpha.txt", "zeta.md"]);
        assert_eq!(
            brief.local_skills_dir,
            paths.seat_skills(&"analyst".parse().unwrap())
        );
    }

    #[test]
    fn the_lead_tree_is_strict_transitive_and_cycle_safe() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SeatStore::new(Paths::at(tmp.path()));
        for (name, lead) in [
            ("root", None),
            ("lead", Some("root")),
            ("worker", Some("lead")),
            ("peer", Some("root")),
            ("loop-a", Some("loop-b")),
            ("loop-b", Some("loop-a")),
        ] {
            let mut params = new_params(name);
            params.lead = lead.map(|lead| lead.parse().unwrap());
            store.create(&params).unwrap();
        }
        let above = |a: &str, b: &str| store.is_above(&a.parse().unwrap(), &b.parse().unwrap());
        assert!(above("root", "lead"));
        assert!(above("root", "worker"));
        assert!(!above("worker", "root"));
        assert!(!above("root", "root"));
        assert!(!above("lead", "peer"));
        assert!(!above("root", "missing"));
        assert!(!above("loop-a", "loop-b"));
        assert!(!above("loop-b", "loop-a"));
    }

    #[test]
    fn brief_truncates_large_handover_safely_on_utf8_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let store = SeatStore::new(paths.clone());

        let mut params = new_params("writer");
        let mut resp = "r".repeat(MAX_BRIEF_SECTION_BYTES - 2);
        resp.push('🦀'); // 4 bytes -> MAX_BRIEF_SECTION_BYTES + 2 bytes
        params.responsibilities = resp;
        store.create(&params).unwrap();

        let mut handover = "a".repeat(MAX_BRIEF_SECTION_BYTES - 2);
        handover.push('🦀'); // straddles MAX_BRIEF_SECTION_BYTES
        handover.push_str("tail");
        fs::write(
            paths
                .seat_notes(&"writer".parse().unwrap())
                .join("handover.md"),
            &handover,
        )
        .unwrap();

        let brief = store.build_brief(&"writer".parse().unwrap()).unwrap();
        assert!(brief.responsibilities_truncated);
        assert_eq!(brief.responsibilities.len(), MAX_BRIEF_SECTION_BYTES - 2);
        assert!(brief.handover_truncated);
        assert_eq!(brief.handover.len(), MAX_BRIEF_SECTION_BYTES - 2);
        assert!(brief.handover.chars().all(|c| c == 'a'));

        // Exactly MAX_BRIEF_SECTION_BYTES is not truncated.
        let exact = "b".repeat(MAX_BRIEF_SECTION_BYTES);
        fs::write(
            paths
                .seat_notes(&"writer".parse().unwrap())
                .join("handover.md"),
            &exact,
        )
        .unwrap();
        let brief2 = store.build_brief(&"writer".parse().unwrap()).unwrap();
        assert!(!brief2.handover_truncated);
        assert_eq!(brief2.handover.len(), MAX_BRIEF_SECTION_BYTES);
    }

    #[test]
    fn rejects_bad_seat_name_relative_dir_and_links_while_skipping_seat_writable_links() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let store = SeatStore::new(paths.clone());
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "TOP_SECRET").unwrap();
        fs::write(outside.join("SKILL.md"), "# leaked skill\n").unwrap();

        for bad in ["", ".dot", "-dash", "a/b", ".."] {
            assert!(
                serde_json::from_value::<SeatNewParams>(serde_json::json!({"name": bad})).is_err()
            );
        }

        // Relative or ~other dir refused; ~ and absolute accepted.
        for bad_dir in ["rel/path", "", "~other/dir"] {
            let mut p = new_params("bad-dir");
            p.dir = Some(PathBuf::from(bad_dir));
            assert!(matches!(store.create(&p), Err(SeatError::RelativeDir(_))));
            assert!(!store.exists(&"bad-dir".parse().unwrap()));
        }
        let mut ok_tilde = new_params("tilde-seat");
        ok_tilde.dir = Some(PathBuf::from("~"));
        assert!(store.create(&ok_tilde).is_ok());

        // Bad skill/MCP names and unknown fields in seat.toml or mcps/ are refused.
        assert!(serde_json::from_value::<SeatNewParams>(
            serde_json::json!({"name":"bad-skill", "skills":["../outside"]})
        )
        .is_err());

        // Links in person/atm-written places are refused.
        store.create(&new_params("linked")).unwrap();
        fs::write(
            paths.seat_config(&"linked".parse().unwrap()),
            "skils = ['x']\n",
        )
        .unwrap();
        assert!(matches!(
            store.load_config(&"linked".parse().unwrap()),
            Err(SeatError::ConfigToml { .. })
        ));

        fs::remove_file(paths.seat_config(&"linked".parse().unwrap())).unwrap();
        symlink(
            outside.join("secret.txt"),
            paths.seat_config(&"linked".parse().unwrap()),
        )
        .unwrap();
        assert!(matches!(
            store.load_config(&"linked".parse().unwrap()),
            Err(SeatError::BadConfig(_))
        ));

        fs::remove_file(paths.seat_config(&"linked".parse().unwrap())).unwrap();
        fs::write(
            paths.seat_config(&"linked".parse().unwrap()),
            "summary = 'ok'\n",
        )
        .unwrap();
        fs::remove_file(paths.seat_responsibilities(&"linked".parse().unwrap())).unwrap();
        symlink(
            outside.join("secret.txt"),
            paths.seat_responsibilities(&"linked".parse().unwrap()),
        )
        .unwrap();
        assert!(matches!(
            store.load_responsibilities(&"linked".parse().unwrap()),
            Err(SeatError::BadConfig(_))
        ));
        fs::remove_file(paths.seat_responsibilities(&"linked".parse().unwrap())).unwrap();

        fs::create_dir_all(paths.seat_mcps(&"linked".parse().unwrap())).unwrap();
        symlink(
            outside.join("secret.txt"),
            paths
                .seat_mcps(&"linked".parse().unwrap())
                .join("leak.json"),
        )
        .unwrap();
        let cfg = store.load_config(&"linked".parse().unwrap()).unwrap();
        assert!(matches!(
            store.resolve_mcps(&"linked".parse().unwrap(), &cfg),
            Err(SeatError::BadConfig(_))
        ));
        fs::remove_file(
            paths
                .seat_mcps(&"linked".parse().unwrap())
                .join("leak.json"),
        )
        .unwrap();
        fs::write(
            paths
                .seat_mcps(&"linked".parse().unwrap())
                .join("bad name.json"),
            r#"{"command":"x"}"#,
        )
        .unwrap();
        assert!(matches!(
            store.resolve_mcps(&"linked".parse().unwrap(), &cfg),
            Err(SeatError::BadConfig(_))
        ));
        fs::remove_dir_all(paths.seat_mcps(&"linked".parse().unwrap())).unwrap();

        // Shared skills / defaults.toml / shared mcps links are refused.
        fs::create_dir_all(paths.shared_skills()).unwrap();
        symlink(&outside, paths.shared_skills().join("linked-skill")).unwrap();
        let shared_link_cfg = SeatConfig {
            skills: vec!["linked-skill".parse().unwrap()],
            ..SeatConfig::default()
        };
        assert!(matches!(
            store.resolve_skills(&"linked".parse().unwrap(), &shared_link_cfg),
            Err(SeatError::BadConfig(_))
        ));
        fs::remove_file(paths.shared_skills().join("linked-skill")).unwrap();

        symlink(outside.join("secret.txt"), paths.skill_defaults()).unwrap();
        assert!(matches!(
            store.resolve_skills(&"linked".parse().unwrap(), &cfg),
            Err(SeatError::BadConfig(_))
        ));
        fs::remove_file(paths.skill_defaults()).unwrap();

        fs::create_dir_all(paths.shared_mcps()).unwrap();
        symlink(
            outside.join("secret.txt"),
            paths.shared_mcps().join("linked-mcp.json"),
        )
        .unwrap();
        let shared_mcp_cfg = SeatConfig {
            mcps: vec!["linked-mcp".parse().unwrap()],
            ..SeatConfig::default()
        };
        assert!(matches!(
            store.resolve_mcps(&"linked".parse().unwrap(), &shared_mcp_cfg),
            Err(SeatError::BadConfig(_))
        ));
        fs::remove_file(paths.shared_mcps().join("linked-mcp.json")).unwrap();

        // Seat-writable folders (notes/ and seats/<name>/skills/) skip links & invalid names so start goes ahead.
        fs::remove_file(
            paths
                .seat_notes(&"linked".parse().unwrap())
                .join("handover.md"),
        )
        .unwrap();
        symlink(
            outside.join("secret.txt"),
            paths
                .seat_notes(&"linked".parse().unwrap())
                .join("handover.md"),
        )
        .unwrap();
        symlink(
            outside.join("secret.txt"),
            paths
                .seat_notes(&"linked".parse().unwrap())
                .join("linked-note.md"),
        )
        .unwrap();
        fs::write(
            paths.seat_notes(&"linked".parse().unwrap()).join("real.md"),
            "ok",
        )
        .unwrap();

        symlink(
            &outside,
            paths
                .seat_skills(&"linked".parse().unwrap())
                .join("linked-dir"),
        )
        .unwrap();
        let linked_md_dir = paths
            .seat_skills(&"linked".parse().unwrap())
            .join("linked-md");
        fs::create_dir_all(&linked_md_dir).unwrap();
        symlink(outside.join("SKILL.md"), linked_md_dir.join("SKILL.md")).unwrap();
        write_skill(
            &paths.seat_skills(&"linked".parse().unwrap()),
            ".hidden-skill",
            "# skip\n",
        );
        write_skill(
            &paths.seat_skills(&"linked".parse().unwrap()),
            "bad name",
            "# skip\n",
        );
        write_skill(
            &paths.seat_skills(&"linked".parse().unwrap()),
            "valid-local",
            "# local\n",
        );

        let brief = store.build_brief(&"linked".parse().unwrap()).unwrap();
        assert_eq!(brief.handover, "");
        assert!(!brief.handover_truncated);
        assert_eq!(brief.other_notes, vec!["real.md"]);
        assert!(!brief.handover.contains("TOP_SECRET"));

        let skills = store
            .resolve_skills(&"linked".parse().unwrap(), &cfg)
            .unwrap();
        assert_eq!(
            skills,
            vec![ResolvedSkill {
                name: "valid-local".parse().unwrap(),
                source: SkillSource::Local,
                dir: paths
                    .seat_skills(&"linked".parse().unwrap())
                    .join("valid-local"),
            }]
        );
    }
}
