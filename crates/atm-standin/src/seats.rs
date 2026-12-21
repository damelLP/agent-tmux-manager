//! Fictional demo seats use real seat.toml files so chat can edit them through its usual path.

use atm_core::id::SeatName;
use atm_core::paths::Paths;
use atm_core::seat::{
    McpServer, McpSource, ResolvedMcp, ResolvedSkill, SeatConfig, SeatView, SkillSource,
};
use atm_protocol::{
    code, ChoiceKind, ChoiceSource, SeatChoice, SeatChoicesResult, SeatNewParams, SeatUpdateParams,
    WireError,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const CLAUDE_MODELS: &[(&str, &str)] = &[
    ("claude-opus-5-5", "Opus"),
    ("claude-fable-5-2", "Fable"),
    ("claude-spark-5-1", "Spark"),
];

/// Simulate the model commands the demo's Claude picker offers, not arbitrary chat text.
pub(super) fn claude_model_pick(body: &str) -> Option<&str> {
    let model = body.trim().strip_prefix("/model ")?.trim();
    CLAUDE_MODELS
        .iter()
        .any(|(name, _)| *name == model)
        .then_some(model)
}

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

    pub fn choices(
        &self,
        name: &SeatName,
        live: Vec<ChoiceKind>,
    ) -> Result<SeatChoicesResult, WireError> {
        let cfg = self.load(name)?;
        Ok(demo_choices(&cfg, live))
    }

    pub fn update(&self, params: SeatUpdateParams, running: bool) -> Result<SeatView, WireError> {
        let unsupported = !matches!(
            &params,
            SeatUpdateParams {
                name: _,
                section: _,
                model: _,
                effort: _,
                skills: _,
                mcps: _,
                summary: None,
                lead: None,
                voice: None,
                responsibilities: None,
                soul: None,
                harness: None,
                dir: None,
                manage: None,
                sandbox: None,
                drop,
                ro_add,
                rw_add,
                logins: None,
            } if drop.is_empty() && ro_add.is_empty() && rw_add.is_empty()
        );
        if unsupported
            || (params.section.is_none()
                && params.model.is_none()
                && params.effort.is_none()
                && params.skills.is_none()
                && params.mcps.is_none())
        {
            return Err(WireError::new(
                code::INVALID_PARAMS,
                "the stand-in only updates section, model, effort, skills and mcps",
            ));
        }
        validate_model_effort(
            params.model.as_ref().and_then(|m| m.as_deref()),
            params.effort.as_deref(),
        )?;
        let before = self.load(&params.name)?;
        let mut cfg = before.clone();
        if let Some(section) = &params.section {
            cfg.section = section_name(section.as_deref().unwrap_or_default())?;
        }
        if let Some(model) = &params.model {
            cfg.model = model.clone();
        }
        if let Some(effort) = &params.effort {
            cfg.effort = Some(effort.clone());
        }
        if let Some(skills) = &params.skills {
            cfg.skills = skills.clone();
        }
        if let Some(mcps) = &params.mcps {
            cfg.mcps = mcps.clone();
        }
        if cfg != before {
            let path = self.paths.seat_config(&params.name);
            serialize(&path, &cfg)
                .map_err(internal)?
                .persist(path)
                .map_err(|e| internal(e.error))?;
        }
        Ok(view(&params.name, cfg, running))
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

fn validate_model_effort(model: Option<&str>, effort: Option<&str>) -> Result<(), WireError> {
    for (name, value) in [("model", model), ("effort", effort)] {
        if value.is_some_and(|s| {
            s.is_empty()
                || s.starts_with('-')
                || s.chars().any(|c| c.is_whitespace() || c.is_control())
        }) {
            return Err(WireError::new(
                code::INVALID_PARAMS,
                format!(
                    "{name} must be a nonempty word with no leading '-' or whitespace or control characters"
                ),
            ));
        }
    }
    Ok(())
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

fn demo_choices(cfg: &SeatConfig, live: Vec<ChoiceKind>) -> SeatChoicesResult {
    let has_skill = |name: &str| cfg.skills.iter().any(|s| s.as_str() == name);
    let has_mcp = |name: &str| cfg.mcps.iter().any(|m| m.as_str() == name);
    let is_model = |name: &str| cfg.model.as_deref() == Some(name);
    let is_effort = |name: &str| cfg.effort.as_deref() == Some(name);
    let harness = cfg.harness.as_deref().unwrap_or("claude");

    let mut rows = vec![
        SeatChoice {
            kind: ChoiceKind::Skill,
            name: "local-notes".into(),
            description: "Seat-local conventions for this workspace".into(),
            source: ChoiceSource::Seat,
            current: false,
        },
        SeatChoice {
            kind: ChoiceKind::Skill,
            name: "handover".into(),
            description: "Keep handover notes up to date across runs".into(),
            source: ChoiceSource::Default,
            current: has_skill("handover"),
        },
    ];

    let fixed_skills = [
        (
            "code-review",
            "Review pull requests for correctness and tests",
        ),
        ("release-notes", "Draft release notes from recent commits"),
        (
            "sql-migrations",
            "Check schema migrations for safe rollouts",
        ),
    ];
    for (name, description) in fixed_skills {
        rows.push(SeatChoice {
            kind: ChoiceKind::Skill,
            name: name.into(),
            description: description.into(),
            source: ChoiceSource::Library,
            current: has_skill(name),
        });
    }
    for extra in &cfg.skills {
        let already = extra.as_str() == "local-notes"
            || extra.as_str() == "handover"
            || fixed_skills.iter().any(|(name, _)| *name == extra.as_str());
        if !already {
            rows.push(SeatChoice {
                kind: ChoiceKind::Skill,
                name: extra.to_string(),
                description: String::new(),
                source: ChoiceSource::Missing,
                current: true,
            });
        }
    }
    if harness == "claude" {
        for (name, description) in [
            (
                "commit-helper",
                "Draft concise conventional commit messages",
            ),
            ("pr-summary", "Summarize pull request diffs for reviewers"),
        ] {
            rows.push(SeatChoice {
                kind: ChoiceKind::Skill,
                name: name.into(),
                description: description.into(),
                source: ChoiceSource::Harness,
                current: false,
            });
        }
    }

    rows.push(SeatChoice {
        kind: ChoiceKind::Mcp,
        name: "local-docs".into(),
        description: "example-local-docs".into(),
        source: ChoiceSource::Seat,
        current: false,
    });
    let fixed_mcps = [
        ("pull-requests", "example-pr-index"),
        ("issue-tracker", "https://issues.example.com/mcp"),
    ];
    for (name, description) in fixed_mcps {
        rows.push(SeatChoice {
            kind: ChoiceKind::Mcp,
            name: name.into(),
            description: description.into(),
            source: ChoiceSource::Library,
            current: has_mcp(name),
        });
    }
    for extra in &cfg.mcps {
        let already = extra.as_str() == "local-docs"
            || fixed_mcps.iter().any(|(name, _)| *name == extra.as_str());
        if !already {
            rows.push(SeatChoice {
                kind: ChoiceKind::Mcp,
                name: extra.to_string(),
                description: String::new(),
                source: ChoiceSource::Missing,
                current: true,
            });
        }
    }
    if harness == "claude" {
        rows.push(SeatChoice {
            kind: ChoiceKind::Mcp,
            name: "harness-docs".into(),
            description: "https://docs.example.com/mcp".into(),
            source: ChoiceSource::Harness,
            current: false,
        });
    }

    let harness_models: &[(&str, &str)] = match harness {
        "claude" => CLAUDE_MODELS,
        "pi" => &[
            ("openai-codex/gpt-5.6-luna", "Luna"),
            ("anthropic/claude-opus-5-5", "Opus"),
        ],
        _ => &[],
    };
    let mut model_matched = false;
    for (name, description) in harness_models {
        let current = is_model(name);
        model_matched |= current;
        rows.push(SeatChoice {
            kind: ChoiceKind::Model,
            name: (*name).into(),
            description: (*description).into(),
            source: ChoiceSource::Harness,
            current,
        });
    }
    if let Some(model) = cfg.model.as_deref().filter(|_| !model_matched) {
        rows.push(SeatChoice {
            kind: ChoiceKind::Model,
            name: model.into(),
            description: String::new(),
            source: ChoiceSource::Seat,
            current: true,
        });
    }

    let harness_efforts: &[(&str, &str)] = match harness {
        "claude" => &[
            ("low", "Fastest, minimal reasoning"),
            ("medium", "Balanced reasoning"),
            ("high", "Deep reasoning"),
            ("max", "Maximum reasoning"),
        ],
        "pi" => &[
            ("minimal", "Minimal thinking"),
            ("low", "Low thinking"),
            ("medium", "Medium thinking"),
            ("high", "High thinking"),
        ],
        _ => &[],
    };
    let mut effort_matched = false;
    for (name, description) in harness_efforts {
        let current = is_effort(name);
        effort_matched |= current;
        rows.push(SeatChoice {
            kind: ChoiceKind::Effort,
            name: (*name).into(),
            description: (*description).into(),
            source: ChoiceSource::Harness,
            current,
        });
    }
    if let Some(effort) = cfg.effort.as_deref().filter(|_| !effort_matched) {
        rows.push(SeatChoice {
            kind: ChoiceKind::Effort,
            name: effort.into(),
            description: String::new(),
            source: ChoiceSource::Seat,
            current: true,
        });
    }

    SeatChoicesResult {
        harness: Some(harness.to_owned()),
        rows,
        live,
    }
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
