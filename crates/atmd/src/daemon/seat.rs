//! `me` and `seat.{new,update,show,rm}`, plus the `manage` and non-escalation checks shared with `start --seat`.

use super::{
    available_harness, harness_kind, internal, invalid_params, sandbox_error, Caller, Claim, Daemon,
};
use crate::seats::{config_for_new, merge_update, PreparedSeatWrite, SeatError, SeatStore};
use atm_core::harness::{Harness, HarnessChoiceKind};
use atm_core::id::{AgentId, SeatName, ValidId};
use atm_core::paths::expand_tilde;
use atm_core::registry::Record;
use atm_core::seat::{url_origin, McpServer, McpSource, ResolvedMcp, SeatConfig, SeatView, HIDDEN};
use atm_protocol::{
    code, Body, ChoiceKind, ChoiceSource, MeResult, Response, SeatChoice, SeatChoicesParams,
    SeatChoicesResult, SeatNewParams, SeatRmParams, SeatRmResult, SeatShowParams, SeatUpdateParams,
    WireError,
};
use atm_sandbox::{SandboxConfig, SandboxError};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// A seat always hides the owner's personal setup (sandbox design, amended 3 Dec 2026), so `[sandbox].personal` is
/// refused when a seat's config is written, and again at start for a hand-edited `seat.toml`.
pub(crate) fn refuse_personal(sandbox: &SandboxConfig) -> Result<(), WireError> {
    if !sandbox.personal {
        return Ok(());
    }
    Err(WireError::new(
        code::REFUSED,
        "a seat never sees the owner's personal setup: [sandbox].personal is for agents started without a seat",
    ))
}

/// A seat can edit its soul and notes on disk, but cannot change its own seat configuration.
fn editor<'a>(from: &'a Caller, name: &SeatName) -> Result<Option<&'a Record>, WireError> {
    if matches!(from, Caller::Agent(record, _) if record.seat.as_ref() == Some(name)) {
        return Err(super::refused("a seat cannot change its own seat"));
    }
    from.manager("seats")
}

fn check_below(store: &SeatStore, caller: &Record, name: &SeatName) -> Result<(), WireError> {
    if caller
        .seat
        .as_ref()
        .is_some_and(|own| store.is_above(own, name))
    {
        Ok(())
    } else {
        Err(super::refused(format!("{name} is not below you")))
    }
}

fn check_lead(store: &SeatStore, caller: &Record, lead: &AgentId) -> Result<(), WireError> {
    if &caller.id == lead {
        Ok(())
    } else {
        check_below(store, caller, &SeatName::from(lead))
    }
}

/// Checks that an agent caller is not escalating beyond its own sandbox grants or active MCPs, and never uses
/// seat-local MCP definitions. Resolves target grants via `atm_sandbox::resolve` without writing to host folders.
pub(crate) fn check_seat_escalation(
    d: &Daemon,
    caller: &Record,
    name: &SeatName,
    target_cfg: &SeatConfig,
    resolved_mcps: &[ResolvedMcp],
) -> Result<(), WireError> {
    check_resolved_mcps(caller, resolved_mcps, &[])?;
    check_sandbox_grants(d, caller, name, target_cfg, false)
}

fn check_resolved_mcps(
    caller: &Record,
    resolved_mcps: &[ResolvedMcp],
    retained: &[ValidId],
) -> Result<(), WireError> {
    for mcp in resolved_mcps {
        if mcp.source == McpSource::Local {
            return Err(WireError::new(
                code::REFUSED,
                format!(
                    "privilege escalation refused: agent callers cannot use seat-local MCP '{}'",
                    mcp.name
                ),
            ));
        }
    }
    for mcp in resolved_mcps {
        if !retained.contains(&mcp.name)
            && !caller
                .mcps
                .iter()
                .any(|granted| granted == mcp.name.as_str())
        {
            return Err(WireError::new(
                code::REFUSED,
                format!(
                    "privilege escalation refused: MCP '{}' is not granted to caller",
                    mcp.name
                ),
            ));
        }
    }
    Ok(())
}

fn check_sandbox_grants(
    d: &Daemon,
    caller: &Record,
    name: &SeatName,
    target_cfg: &SeatConfig,
    repair_missing_dir: bool,
) -> Result<(), WireError> {
    let c = d.config();
    if c.isolation.grants_bind_nothing(caller) {
        return Ok(());
    }
    let grant_error = |err| request_sandbox_error(Some(name), err);
    let harness = Harness::parse(target_cfg.harness.as_deref().unwrap_or("claude"))
        .map_err(|err| logged_refusal(name, err, "the seat's harness is not recognized"))?;
    let (dir, missing) = match target_cfg.dir.as_deref() {
        Some(path) => {
            check_seat_path("dir", path, Some(name))?;
            if repair_missing_dir {
                missing_workdir(path, &c.host_home).map_or_else(
                    || (path.to_path_buf(), None),
                    |(parent, dir)| (parent, Some(dir)),
                )
            } else {
                (path.to_path_buf(), None)
            }
        }
        // `seat.toml` has no default `dir` and no start-time fallback yet: use `caller.dir` as the placeholder so
        // `resolve` still checks `ro`, `rw`, `auth_dir`, `offline`, `manage`, `env`, and `git` without writing.
        None => (caller.dir.clone(), None),
    };
    for path in target_cfg.sandbox.ro.iter().chain(&target_cfg.sandbox.rw) {
        check_seat_path("sandbox path", path, Some(name))?;
    }
    let mut sandbox = target_cfg.sandbox.clone();
    if let Some(projected) = &missing {
        // Denied roots are properties of the full path, not just its existing parent.
        atm_sandbox::check_grant_location(projected, &c.host_home, &c.paths)
            .map_err(grant_error)?;
        if let Some(old_dir) = &target_cfg.dir {
            let old_dir = expand_tilde(old_dir, &c.host_home);
            // A duplicate rw entry grants nothing beyond the old workdir, which
            // is checked below. Leave every other grant for the resolver to check.
            sandbox
                .rw
                .retain(|path| expand_tilde(path, &c.host_home) != old_dir);
        }
    }

    let mut grants =
        super::isolation::seat_grants(d, harness_kind(harness), dir, target_cfg.manage, sandbox)
            .map_err(grant_error)?;
    // Also check the intended old writable root. The resolver has checked its real
    // ancestor as a conservative stand-in, alongside the remaining explicit grants.
    grants.writable.extend(missing);
    atm_sandbox::check_bounds(&caller.grants, &grants).map_err(grant_error)
}

pub fn new(d: &Daemon, from: &Caller, mut params: SeatNewParams) -> Result<SeatView, WireError> {
    let caller = from.manager("seats")?;
    super::check_new_agent_name(&params.name)?;
    if params.lead.is_none() {
        params.lead = caller.map(|record| record.id.clone());
    }
    super::start::validate_model_effort(params.model.as_deref(), params.effort.as_deref())?;
    let harness = available_harness(params.harness.as_deref().unwrap_or("claude"))?;
    if d.config().isolation.confines() {
        super::start::inherit_login(
            caller,
            harness_kind(harness),
            &mut params.sandbox,
            &d.config().host_home,
            &d.config().paths,
        )
        .map_err(|err| login_refusal(&params.name, caller, sandbox_error(err)))?;
    }
    validate_logins(d, &params.name, caller, harness.id(), &mut params.sandbox)?;
    refuse_personal(&params.sandbox)?;
    let _claim = claim_seat(d, &params.name)?;
    let store = SeatStore::new(d.config().paths.clone());
    let name = &params.name;
    check_new_slot(d, &store, caller, name)?;
    if let Some((caller, lead)) = caller.zip(params.lead.as_ref()) {
        check_lead(&store, caller, lead)?;
    }
    if caller.is_none() {
        check_owner_workdir(d, name, params.dir.as_deref())?;
        check_folder_grants(d, &params.sandbox.ro, &params.sandbox.rw)?;
    }
    let prepared = prepare_candidate(d, &store, caller, name, config_for_new(&params), &[])?;

    let _tree = d.lock_seat_tree();
    check_new_slot(d, &store, caller, name)?;
    if let Some(caller) = caller {
        if let Some(lead) = &params.lead {
            check_lead(&store, caller, lead)?;
        }
        // Filling a missing lead would bring existing seats under the new seat's lead chain.
        if let Some(seat) = store
            .list_names()
            .map_err(|err| request_store_error(name, Some(caller), err))?
            .into_iter()
            .find(|seat| store.load_lead(seat).as_deref() == Some(name.as_str()))
        {
            return Err(super::refused(format!(
                "cannot create seat '{name}': seat '{seat}' names it as lead"
            )));
        }
    }
    let view = store
        .write_new(&params, prepared)
        .map_err(|err| request_store_error(name, caller, err))?;
    Ok(for_caller(from, view))
}

fn check_new_slot(
    d: &Daemon,
    store: &SeatStore,
    caller: Option<&Record>,
    name: &SeatName,
) -> Result<(), WireError> {
    if let Some(record) = d.registry().get(&name.into()).map_err(internal)? {
        return Err(WireError::new(
            code::CONFLICT,
            format!("{} is already running (pid {})", name, record.agent.pid),
        ));
    }
    if store.exists(name) {
        return Err(seat_error(SeatError::AlreadyExists(name.to_string())));
    }
    if caller.is_some() {
        match fs::symlink_metadata(d.config().paths.seat(name)) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(request_store_error(name, caller, error.into())),
            Ok(_) => return Err(super::refused("seat directory already exists")),
        }
    }
    Ok(())
}

const SANDBOX_REFUSAL: &str = "the seat's sandbox settings are not allowed for this caller";

fn log_refusal(name: &SeatName, detail: impl std::fmt::Display) {
    eprintln!("atmd: seat '{name}' refused: {detail}");
}

pub(super) fn logged_refusal(
    name: &SeatName,
    detail: impl std::fmt::Display,
    message: &str,
) -> WireError {
    log_refusal(name, detail);
    super::refused(message)
}

/// Hide host-derived details only on requests from an agent for a seat.
pub(super) fn request_sandbox_error(name: Option<&SeatName>, err: SandboxError) -> WireError {
    let Some(name) = name else {
        return sandbox_error(err);
    };
    match &err {
        SandboxError::BadLogins(_) | SandboxError::AgentState(_) | SandboxError::Escalation(_) => {
            sandbox_error(err)
        }
        SandboxError::BadGitIdentity(_) => {
            logged_refusal(name, err, "invalid git identity: expected 'Name <email>'")
        }
        SandboxError::ReservedEnv(_) => {
            logged_refusal(name, err, "[sandbox].env has a reserved or invalid key")
        }
        SandboxError::SeatLoginPreview(cause) => logged_refusal(name, cause, &err.to_string()),
        SandboxError::CheckSetup { reason, cause } => logged_refusal(name, cause, reason),
        SandboxError::MissingDir { .. }
        | SandboxError::MissingBinary { .. }
        | SandboxError::ForbiddenPath { .. }
        | SandboxError::ReadGrantEscalation(_)
        | SandboxError::WriteGrantEscalation(_)
        | SandboxError::Io { .. } => logged_refusal(name, err, SANDBOX_REFUSAL),
    }
}

fn login_refusal(name: &SeatName, caller: Option<&Record>, err: WireError) -> WireError {
    if caller.is_some() {
        logged_refusal(
            name,
            err.message,
            "agent callers can only choose allowed logins for their own harness",
        )
    } else {
        err
    }
}

fn validate_logins(
    d: &Daemon,
    name: &SeatName,
    caller: Option<&Record>,
    harness: &str,
    sandbox: &mut SandboxConfig,
) -> Result<(), WireError> {
    let c = d.config();
    if caller.map_or(!c.isolation.confines(), |r| {
        c.isolation.grants_bind_nothing(r)
    }) {
        return Ok(());
    }
    let login_error = |err| login_refusal(name, caller, sandbox_error(err));
    sandbox.logins =
        atm_sandbox::login_list(sandbox, &c.host_home, &c.paths).map_err(login_error)?;
    let custom = sandbox
        .auth_dir
        .as_deref()
        .map(|dir| atm_sandbox::check_login_dir(dir, &c.host_home, &c.paths))
        .transpose()
        .map_err(login_error)?;
    if let Some(caller) = caller {
        if custom.is_some() || sandbox.logins.is_some() {
            let kind = harness_kind(Harness::parse(harness).map_err(invalid_params)?);
            atm_sandbox::check_login_grants(
                &caller.grants,
                Some(kind),
                custom.iter().chain(sandbox.logins.iter().flatten()),
            )
            .map_err(login_error)?;
        }
        sandbox.auth_dir = custom;
    }
    Ok(())
}

/// A manager lacking a seat's MCP must not change how it runs or what it is told to do.
/// Summary and lead are deliberately treated as metadata here; lead changes still need the tree checks.
fn metadata_only(params: &SeatUpdateParams) -> bool {
    matches!(
        params,
        SeatUpdateParams {
            name: _,
            summary: _,
            lead: _,
            section: _,
            voice: _,
            responsibilities: None,
            soul: None,
            harness: None,
            model: None,
            effort: None,
            dir: None,
            skills: None,
            mcps: None,
            manage: None,
            sandbox: None,
            drop,
            ro_add,
            rw_add,
            logins: None,
        } if drop.is_empty() && ro_add.is_empty() && rw_add.is_empty()
    )
}

pub fn update(d: &Daemon, from: &Caller, params: SeatUpdateParams) -> Result<SeatView, WireError> {
    let caller = editor(from, &params.name)?;
    super::start::validate_model_effort(
        params.model.as_ref().and_then(|m| m.as_deref()),
        params.effort.as_deref(),
    )?;
    if let Some(Some(harness)) = &params.harness {
        available_harness(harness)?;
    }
    if let Some(sandbox) = &params.sandbox {
        refuse_personal(sandbox)?;
    }
    let name = &params.name;
    let _claim = claim_seat(d, name)?;
    let store = SeatStore::new(d.config().paths.clone());
    let existing_cfg = read_existing_seat(&store, caller, name)?;
    let retained = if metadata_only(&params) {
        existing_cfg.mcps.as_slice()
    } else {
        &[]
    };
    let prepared = (|| {
        if let Some(caller) = caller {
            check_existing_seat_bounds(
                d,
                &store,
                caller,
                name,
                &existing_cfg,
                retained,
                ExistingSeatOp::Update {
                    replaces_dir: params.dir.is_some(),
                },
            )?;
        }
        let mut merged_cfg = merge_update(existing_cfg.clone(), &params).map_err(seat_error)?;
        validate_logins(
            d,
            name,
            caller,
            merged_cfg.harness.as_deref().unwrap_or("claude"),
            &mut merged_cfg.sandbox,
        )?;
        if caller.is_none() {
            check_owner_workdir(d, name, params.dir.as_ref().and_then(Option::as_deref))?;
            if params.sandbox.is_some() {
                check_folder_grants(d, &merged_cfg.sandbox.ro, &merged_cfg.sandbox.rw)?;
            } else {
                // Stale existing grants must not block unrelated person updates.
                check_folder_grants(d, &params.ro_add, &params.rw_add)?;
            }
        }
        prepare_candidate(d, &store, caller, name, merged_cfg, retained)
    })();

    let _tree = d.lock_seat_tree();
    recheck_existing_seat(&store, caller, name, &existing_cfg)?;
    if let Some(caller) = caller {
        if let Some(lead) = &params.lead {
            let lead = lead
                .as_ref()
                .ok_or_else(|| super::refused("an agent cannot remove a seat's lead"))?;
            check_lead(&store, caller, lead)?;
            let lead = SeatName::from(lead);
            if lead == params.name || store.is_above(&params.name, &lead) {
                return Err(super::refused("that lead would create a cycle"));
            }
        }
        // A rollover reloads soul.md with the run's actual grants, which may be wider
        // than seat.toml if a person overrode them at start.
        if params.soul.is_some() {
            if let Some(run) = d.registry().get(&(&params.name).into()).map_err(internal)? {
                if !d.config().isolation.grants_bind_nothing(caller) {
                    atm_sandbox::check_bounds(&caller.grants, &run.grants)
                        .map_err(|err| request_sandbox_error(Some(name), err))?;
                }
                if run.mcps.iter().any(|mcp| !caller.mcps.contains(mcp)) {
                    return Err(super::refused(
                        "a running seat's MCP grants exceed the caller's",
                    ));
                }
            }
        }
    }
    let mut view = store
        .write_update(&params, prepared?)
        .map_err(|err| request_store_error(name, caller, err))?;
    view.running = is_running(d, name)?;
    Ok(for_caller(from, view))
}

fn prepare_candidate(
    d: &Daemon,
    store: &SeatStore,
    caller: Option<&Record>,
    name: &SeatName,
    cfg: SeatConfig,
    retained: &[ValidId],
) -> Result<PreparedSeatWrite, WireError> {
    if let Some(caller) = caller {
        check_requested_mcps(caller, &cfg.mcps, retained)?;
        check_sandbox_grants(d, caller, name, &cfg, false)?;
    }
    let prepared = store
        .prepare_write(name, cfg)
        .map_err(|err| request_store_error(name, caller, err))?;
    if let Some(caller) = caller {
        check_resolved_mcps(caller, &prepared.mcps, retained)?;
    }
    Ok(prepared)
}

pub fn show(d: &Daemon, from: &Caller, params: SeatShowParams) -> Result<SeatView, WireError> {
    let store = SeatStore::new(d.config().paths.clone());
    let running = is_running(d, &params.name)?;
    let mut view = store.view(&params.name, running).map_err(seat_error)?;
    view.unboxed = d.config().isolation.unboxed(None);
    Ok(for_caller(from, view))
}

/// The bridge needs the seat's voice only, not its folder, prompts, setup or credentials. Keep the shape of
/// `seat.show` without resolving any skills or MCPs.
pub(super) fn show_channel(d: &Daemon, params: SeatShowParams) -> Result<SeatView, WireError> {
    let name = &params.name;
    let store = SeatStore::new(d.config().paths.clone());
    let cfg = store.load_config(name).map_err(|error| match error {
        SeatError::NotFound(_) => seat_error(error),
        // TOML diagnostics can quote a private line from seat.toml.
        error => logged_refusal(name, error, "cannot read the seat's voice"),
    })?;
    let running = is_running(d, name).map_err(|error| {
        logged_refusal(name, error.message, "cannot read the seat's running state")
    })?;
    Ok(SeatView {
        name: name.to_string(),
        running,
        dir: None,
        voice: cfg.voice,
        unboxed: false,
        summary: String::new(),
        lead: None,
        section: None,
        responsibilities: String::new(),
        soul_bytes: None,
        harness: None,
        model: None,
        effort: None,
        manage: false,
        sandbox: Default::default(),
        skills: Vec::new(),
        mcps: Vec::new(),
    })
}

/// Lists skills, MCPs, models and efforts available to a seat.
/// Allowed for the owner or a `manage` agent authorized by the same existing-seat check as
/// `seat.update`. Installed harness rows (skills, plugin skills, MCPs) go to the owner only; agent
/// callers receive store rows (`seat`/`default`/`library`) and fixed model/effort rows without
/// reading any host login folder. For a running seat on the same harness, owner discovery inspects
/// the seat's active login when atmd knows it, else the first configured login (or harness default).
/// MCP URLs are scrubbed to `url_origin` for agent callers, MCP commands are reduced to their
/// program file name for everyone, and the seat-tree lock is released before filesystem discovery.
pub fn choices(
    d: &Daemon,
    from: &Caller,
    params: SeatChoicesParams,
    request_id: &str,
) -> Result<SeatChoicesResult, WireError> {
    let caller = from.manager("seats")?;
    let store = SeatStore::new(d.config().paths.clone());
    let name = &params.name;
    let cfg = read_existing_seat(&store, caller, name)?;
    let bounds = caller.map_or(Ok(()), |caller| {
        check_existing_seat_bounds(d, &store, caller, name, &cfg, &[], ExistingSeatOp::Choices)
    });
    {
        let _tree = d.lock_seat_tree();
        recheck_existing_seat(&store, caller, name, &cfg)?;
        bounds?;
    }

    let running = d
        .registry()
        .get(&(&params.name).into())
        .map_err(internal)?
        .filter(|record| record.seat.as_ref() == Some(&params.name));

    let scrub_urls = caller.is_some();
    let harness_name = cfg.harness.as_deref().unwrap_or("claude");
    let harness_rows = Harness::parse(harness_name)
        .map(|harness| discover_harness_choices(d, caller, &cfg, running.as_ref(), harness))
        .unwrap_or_default();

    let mut rows = store.list_skill_choices(&params.name, &cfg);
    for choice in harness_rows
        .iter()
        .filter(|c| c.kind == HarnessChoiceKind::Skill)
    {
        rows.push(SeatChoice {
            kind: ChoiceKind::Skill,
            name: choice.name.clone(),
            description: choice.description.clone(),
            source: ChoiceSource::Harness,
            current: false,
        });
    }

    rows.extend(store.list_mcp_choices(&params.name, &cfg, scrub_urls));
    for choice in harness_rows
        .iter()
        .filter(|c| c.kind == HarnessChoiceKind::Mcp)
    {
        rows.push(SeatChoice {
            kind: ChoiceKind::Mcp,
            name: choice.name.clone(),
            description: choice.description.clone(),
            source: ChoiceSource::Harness,
            current: false,
        });
    }

    let mut model_matched = false;
    for choice in harness_rows
        .iter()
        .filter(|c| c.kind == HarnessChoiceKind::Model)
    {
        let current = cfg.model.as_deref() == Some(choice.name.as_str());
        model_matched |= current;
        rows.push(SeatChoice {
            kind: ChoiceKind::Model,
            name: choice.name.clone(),
            description: choice.description.clone(),
            source: ChoiceSource::Harness,
            current,
        });
    }
    if let Some(model) = cfg.model.as_deref().filter(|_| !model_matched) {
        rows.push(SeatChoice {
            kind: ChoiceKind::Model,
            name: model.to_owned(),
            description: String::new(),
            source: ChoiceSource::Seat,
            current: true,
        });
    }

    let mut effort_matched = false;
    for choice in harness_rows
        .iter()
        .filter(|c| c.kind == HarnessChoiceKind::Effort)
    {
        let current = cfg.effort.as_deref() == Some(choice.name.as_str());
        effort_matched |= current;
        rows.push(SeatChoice {
            kind: ChoiceKind::Effort,
            name: choice.name.clone(),
            description: choice.description.clone(),
            source: ChoiceSource::Harness,
            current,
        });
    }
    if let Some(effort) = cfg.effort.as_deref().filter(|_| !effort_matched) {
        rows.push(SeatChoice {
            kind: ChoiceKind::Effort,
            name: effort.to_owned(),
            description: String::new(),
            source: ChoiceSource::Seat,
            current: true,
        });
    }

    let live = running
        .as_ref()
        .map(|record| live_choices(&record.harness))
        .unwrap_or_default();

    let result = SeatChoicesResult {
        harness: Some(harness_name.to_owned()),
        rows,
        live,
    };
    check_choices_reply_size(request_id, &result)?;
    Ok(result)
}

/// Ensures the JSON-encoded reply line (including envelope and trailing newline) fits within the
/// 1 MiB wire line limit, returning a clear error instead of writing a truncated line.
fn check_choices_reply_size(request_id: &str, result: &SeatChoicesResult) -> Result<(), WireError> {
    let response = Response {
        id: request_id.to_owned(),
        body: Body::Result(serde_json::to_value(result).map_err(internal)?),
    };
    let line_len = serde_json::to_vec(&response).map_err(internal)?.len() + 1;
    if line_len > atm_core::limits::MAX_LINE {
        return Err(super::refused("too many choices to list"));
    }
    Ok(())
}

/// Discovers harness choices for `cfg`.
///
/// Installed harness rows (skills, plugin skills, MCPs) are owner-only because every agent box
/// masks harness skills/plugins and a seat can write to its own login's `.claude.json`. Agent
/// callers receive only fixed model/effort rows without reading any host login folder.
///
/// For owner callers, when the seat is running on the same harness with a recorded `active_login`
/// (including default-login runs and unboxed seats), validates THAT exact recorded path through
/// `atm_sandbox::check_choices_login_dir` (never re-resolving the default alias, and failing closed
/// if the checked canonical path no longer matches the recorded path); falls back to the first
/// configured login (or harness default) only when no active login is recorded. Every root—including
/// the default login and a recorded active login—goes through the full forbidden-root policy; the
/// path policy plus the adapter's no-symlink open from `/` is what keeps the root on an approved
/// path. The `(dev, ino)` check starts at the `lstat` taken after the policy check and guards the
/// open against later swaps.
fn discover_harness_choices(
    d: &Daemon,
    caller: Option<&Record>,
    cfg: &SeatConfig,
    running: Option<&Record>,
    harness: Harness,
) -> Vec<atm_core::harness::HarnessChoice> {
    let c = d.config();
    if caller.is_some() {
        return crate::harness::choices(harness, None);
    }

    let running_same_harness =
        running.filter(|record| Harness::parse(&record.harness).ok() == Some(harness));
    let recorded_active = running_same_harness.and_then(|record| {
        record
            .grants
            .active_login
            .as_deref()
            .or(record.grants.custom_auth_dir.as_deref())
    });

    let kind = harness_kind(harness);
    let root = match (running_same_harness, recorded_active) {
        (Some(record), Some(active)) => {
            // Keep the recorded active_login path as the direct input (never re-resolve the default
            // alias); choose default vs configured policy separately from the path.
            if record.grants.custom_auth_dir.is_some() {
                atm_sandbox::ChoicesLoginRoot::Configured(active)
            } else {
                atm_sandbox::ChoicesLoginRoot::RecordedDefault(active)
            }
        }
        _ => match cfg
            .sandbox
            .logins
            .as_deref()
            .and_then(|list| list.first().map(PathBuf::as_path))
            .or(cfg.sandbox.auth_dir.as_deref())
        {
            Some(configured) => atm_sandbox::ChoicesLoginRoot::Configured(configured),
            None => atm_sandbox::ChoicesLoginRoot::Default,
        },
    };

    let canonical_root = atm_sandbox::check_choices_login_dir(kind, &c.host_home, root, &c.paths)
        .ok()
        .filter(|dir| recorded_active.is_none_or(|active| dir.as_path() == active));

    let checked = canonical_root.and_then(|dir| {
        let meta = std::fs::symlink_metadata(&dir).ok()?;
        meta.file_type()
            .is_dir()
            .then_some((dir, (meta.dev(), meta.ino())))
    });

    match checked {
        Some((dir, dev_ino)) => crate::harness::choices(harness, Some((dir.as_path(), dev_ino))),
        None => crate::harness::choices(harness, None),
    }
}

/// Choice kinds a running harness applies at once via its in-session slash commands.
fn live_choices(harness_name: &str) -> Vec<ChoiceKind> {
    let Some(dialect) = Harness::parse(harness_name)
        .ok()
        .and_then(crate::harness::dialect)
    else {
        return Vec::new();
    };
    let commands = dialect.commands();
    let mut live = Vec::new();
    if commands.allows("/model") {
        live.push(ChoiceKind::Model);
    }
    if commands.allows("/effort") {
        live.push(ChoiceKind::Effort);
    }
    live
}

/// What an agent sees of a seat: every agent may show every seat (discovery), so what can hold secrets is hidden
/// from agents: MCP `args`, `env` and `headers` values, all of an MCP `url` but its scheme and host, and sandbox
/// `env` values. A person sees them all.
fn for_caller(from: &Caller, mut view: SeatView) -> SeatView {
    if let Caller::Agent(..) = from {
        for mcp in &mut view.mcps {
            let values = match &mut mcp.server {
                McpServer::Stdio { args, env, .. } => {
                    args.iter_mut().for_each(|arg| *arg = HIDDEN.to_owned());
                    env
                }
                McpServer::Http { url, headers } => {
                    *url = url_origin(url);
                    headers
                }
            };
            values
                .values_mut()
                .for_each(|value| *value = HIDDEN.to_owned());
        }
        view.sandbox
            .env
            .values_mut()
            .for_each(|value| *value = HIDDEN.to_owned());
    }
    view
}

pub fn me(d: &Daemon, from: &Caller) -> Result<MeResult, WireError> {
    match from {
        Caller::Person(_) => Ok(MeResult::Person {
            address: from.address().to_string(),
            unboxed: d.config().isolation.unboxed(None),
        }),
        Caller::Agent(record, _) => match &record.seat {
            Some(seat) => {
                let store = SeatStore::new(d.config().paths.clone());
                // Config may have changed since launch. Include only public fields as in seat.show. A read: no claim
                // of the seat, which its own start still holds while a startup hook asks.
                let mut view = for_caller(from, store.view(seat, true).map_err(seat_error)?);
                view.unboxed = d.config().isolation.unboxed([&**record]);
                let schedules = d.schedules().live(seat);
                let notes_dir = d.config().paths.seat_notes(seat);
                let handover_path = notes_dir.join("handover.md");
                let local_skills_dir = d.config().paths.seat_skills(seat);
                Ok(MeResult::Seat {
                    view,
                    context: super::view::own_context(d, record),
                    soul_path: Some(d.config().paths.seat_soul(seat)),
                    notes_dir,
                    handover_path,
                    local_skills_dir,
                    schedules,
                })
            }
            None => Ok(MeResult::Agent {
                id: record.id.to_string(),
                unboxed: d.config().isolation.unboxed([&**record]),
                context: super::view::own_context(d, record),
            }),
        },
    }
}

pub fn rm(d: &Daemon, from: &Caller, params: SeatRmParams) -> Result<SeatRmResult, WireError> {
    let caller = editor(from, &params.name)?;
    let name = &params.name;
    let _claim = claim_seat(d, name)?;
    let store = SeatStore::new(d.config().paths.clone());
    let checked = if let Some(caller) = caller {
        let cfg = read_existing_seat(&store, Some(caller), name)?;
        let bounds =
            check_existing_seat_bounds(d, &store, caller, name, &cfg, &[], ExistingSeatOp::Remove);
        Some((cfg, bounds))
    } else {
        None
    };
    let _tree = d.lock_seat_tree();
    if let Some((cfg, bounds)) = checked {
        recheck_existing_seat(&store, caller, name, &cfg)?;
        bounds?;
    } else if !store.exists(name) {
        return Err(seat_error(SeatError::NotFound(name.to_string())));
    }
    if let Some(record) = d.registry().get(&(&params.name).into()).map_err(internal)? {
        return Err(WireError::new(
            code::CONFLICT,
            format!(
                "seat '{}' is currently running (pid {})",
                params.name, record.agent.pid
            ),
        ));
    }
    let schedules = d.schedules().count(&params.name);
    if schedules > 0 {
        return Err(WireError::new(
            code::CONFLICT,
            format!(
                "seat '{}' has {schedules} schedule(s): remove them first (atm schedule list {}, then atm \
                 schedule rm ID)",
                params.name, params.name
            ),
        ));
    }

    let removed = store
        .remove(name)
        .map_err(|err| request_store_error(name, caller, err))?;
    Ok(SeatRmResult {
        name: params.name,
        removed,
    })
}

enum ExistingSeatOp {
    Update { replaces_dir: bool },
    Remove,
    Choices,
}

/// Verify ancestry before surfacing any config-load errors to an agent.
fn read_existing_seat(
    store: &SeatStore,
    caller: Option<&Record>,
    name: &SeatName,
) -> Result<SeatConfig, WireError> {
    if let Some(caller) = caller {
        check_below(store, caller, name)?;
    }
    load_for_mutation(store, name, caller.is_some())
}

/// Recheck ancestry and the config snapshot under the tree lock before using the preflight result.
fn recheck_existing_seat(
    store: &SeatStore,
    caller: Option<&Record>,
    name: &SeatName,
    snapshot: &SeatConfig,
) -> Result<(), WireError> {
    if &read_existing_seat(store, caller, name)? != snapshot {
        return Err(super::refused(
            "the seat changed while it was being checked",
        ));
    }
    Ok(())
}

/// Returns the canonical existing ancestor and the projected old workdir below it.
/// Only missing entries qualify; files, dangling links and permission errors don't.
fn missing_workdir(dir: &Path, home: &Path) -> Option<(PathBuf, PathBuf)> {
    let expanded = expand_tilde(dir, home);
    let components = expanded.components();
    if !expanded.is_absolute() || components.clone().any(|part| part == Component::ParentDir) {
        return None;
    }
    // `seat new --dir .` can save a trailing `/.`. Probe the normalized path
    // so `symlink_metadata` still checks a dangling final link without following it.
    let dir: PathBuf = components.collect();
    let missing =
        |path: &Path| fs::symlink_metadata(path).is_err_and(|e| e.kind() == ErrorKind::NotFound);
    if !missing(&dir) {
        return None;
    }
    let ancestor = dir.ancestors().skip(1).find(|path| !missing(path))?;
    let suffix = dir.strip_prefix(ancestor).ok()?;
    let ancestor = fs::canonicalize(ancestor).ok()?;
    let projected = ancestor.join(suffix);
    Some((ancestor, projected))
}

/// Loads an existing seat config for `update`, `rm` or `choices`; for agent callers, any
/// unreadable/corrupt config returns fixed text without file content (detail only in `atm.log`).
fn load_for_mutation(
    store: &SeatStore,
    name: &SeatName,
    is_agent: bool,
) -> Result<SeatConfig, WireError> {
    store
        .load_config(name)
        .map_err(|err| match (is_agent, &err) {
            (true, SeatError::NotFound(_)) | (false, _) => seat_error(err),
            (true, _) => logged_refusal(name, err, "seat config is unreadable"),
        })
}

/// Checks existing grants before mutation or choices lookup. A metadata-only patch can retain
/// owner-granted shared MCPs. Agent-facing sandbox errors never include host paths.
fn check_existing_seat_bounds(
    d: &Daemon,
    store: &SeatStore,
    caller: &Record,
    name: &SeatName,
    cfg: &SeatConfig,
    retained: &[ValidId],
    operation: ExistingSeatOp,
) -> Result<(), WireError> {
    let mcp_refusal = |err: WireError| {
        if matches!(operation, ExistingSeatOp::Choices) {
            logged_refusal(name, err.message, "seat grants exceed caller's grants")
        } else {
            err
        }
    };
    check_requested_mcps(caller, &cfg.mcps, retained).map_err(mcp_refusal)?;
    let mcps = store
        .resolve_mcps(name, cfg)
        .map_err(|err| logged_refusal(name, err, "seat config is unreadable"))?;
    check_resolved_mcps(caller, &mcps, retained).map_err(mcp_refusal)?;
    let repair_missing_dir = matches!(
        operation,
        ExistingSeatOp::Remove
            | ExistingSeatOp::Update {
                replaces_dir: true,
                ..
            }
    );
    check_sandbox_grants(d, caller, name, cfg, repair_missing_dir)
}

fn check_requested_mcps(
    caller: &Record,
    requested: &[ValidId],
    retained: &[ValidId],
) -> Result<(), WireError> {
    for name in requested {
        if !retained.contains(name) && !caller.mcps.iter().any(|granted| granted == name.as_str()) {
            return Err(WireError::new(
                code::REFUSED,
                format!("privilege escalation refused: MCP '{name}' is not granted to caller"),
            ));
        }
    }
    Ok(())
}

fn claim_seat<'a>(d: &'a Daemon, name: &str) -> Result<Claim<'a>, WireError> {
    d.claim(name)
        .ok_or_else(|| WireError::new(code::CONFLICT, format!("{name} is busy")))
}

fn is_running(d: &Daemon, name: &SeatName) -> Result<bool, WireError> {
    Ok(d.registry().get(&name.into()).map_err(internal)?.is_some())
}

fn check_owner_workdir(d: &Daemon, name: &SeatName, dir: Option<&Path>) -> Result<(), WireError> {
    let Some(dir) = dir else {
        return Ok(());
    };
    let c = d.config();
    check_seat_path("dir", dir, None)?;
    if c.isolation.confines() {
        match atm_sandbox::check_grant_dir(dir, &c.host_home, &c.paths) {
            Ok(_) => return Ok(()),
            Err(SandboxError::MissingDir { .. }) => {}
            Err(err) => return Err(sandbox_error(err)),
        }
    }
    // MissingDir also covers regular files; only a genuinely missing folder can be saved.
    let dir = atm_core::paths::expand_tilde(dir, &c.host_home);
    super::start::check_working_folder(&dir, super::start::WorkingFolder::Save(name))
}

/// Person callers do not run `check_seat_escalation`, but new folder grants must
/// still pass the same path rules used by sandbox resolution at start.
fn check_folder_grants(d: &Daemon, ro: &[PathBuf], rw: &[PathBuf]) -> Result<(), WireError> {
    if !d.config().isolation.confines() {
        return Ok(());
    }
    for path in ro.iter().chain(rw) {
        check_seat_path("sandbox path", path, None)?;
        atm_sandbox::check_grant_dir(path, &d.config().host_home, &d.config().paths)
            .map_err(sandbox_error)?;
    }
    Ok(())
}

fn check_seat_path(
    label: &str,
    path: &Path,
    request_seat: Option<&SeatName>,
) -> Result<(), WireError> {
    if !path.is_absolute() && !path.starts_with("~") {
        let detail = format!(
            "{label} '{}' must be absolute or ~-prefixed",
            path.display()
        );
        return Err(match request_seat {
            Some(name) => logged_refusal(
                name,
                detail,
                &format!("{label} must be absolute or ~-prefixed"),
            ),
            None => invalid_params(detail),
        });
    }
    Ok(())
}

pub(super) fn request_store_error(
    name: &SeatName,
    caller: Option<&Record>,
    error: SeatError,
) -> WireError {
    if caller.is_some() {
        agent_store_error(name, error)
    } else {
        seat_error(error)
    }
}

pub(super) fn agent_store_error(name: &SeatName, error: SeatError) -> WireError {
    let message = match &error {
        SeatError::BadConfig(_) | SeatError::ConfigToml { .. } | SeatError::Io(_) => {
            "the seat's files could not be checked or written"
        }
        SeatError::RelativeDir(_) => "dir must be absolute or ~-prefixed",
        SeatError::InvalidSoul { reason, .. } => {
            log_refusal(name, &error);
            return invalid_params(format!("soul.md {reason}"));
        }
        _ => return seat_error(error),
    };
    logged_refusal(name, error, message)
}

pub(crate) fn seat_error(error: SeatError) -> WireError {
    let code = match error {
        SeatError::BadConfig(_)
        | SeatError::InvalidSetting(_)
        | SeatError::RelativeDir(_)
        | SeatError::InvalidSoul { .. }
        | SeatError::ConfigToml { .. }
        | SeatError::UnknownSkill(_)
        | SeatError::UnknownMcp(_) => code::INVALID_PARAMS,
        SeatError::AlreadyExists(_) => code::CONFLICT,
        SeatError::NotFound(_) => code::NOT_FOUND,
        SeatError::MissingFolderGrant { .. } => code::REFUSED,
        SeatError::Io(_) => code::INTERNAL,
    };
    WireError::new(code, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::schedule::Scheduler;
    use atm_core::{limits, procid::ProcId, registry::Record};

    #[test]
    fn a_missing_workdir_has_a_canonical_parent_and_a_plain_suffix() {
        let home = tempfile::tempdir().unwrap();
        let real = home.path().join("real");
        let alias = home.path().join("alias");
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let real = fs::canonicalize(real).unwrap();
        assert_eq!(
            missing_workdir(&alias.join("gone/child"), home.path()),
            Some((real.clone(), real.join("gone/child")))
        );
        assert_eq!(
            missing_workdir(Path::new("~/alias/./gone/child/."), home.path()),
            Some((real.clone(), real.join("gone/child")))
        );
        let dangling = real.join("dangling");
        std::os::unix::fs::symlink(real.join("gone"), dangling).unwrap();
        for raw in ["~/alias/gone/../child", "~/alias/dangling/."] {
            assert_eq!(missing_workdir(Path::new(raw), home.path()), None, "{raw}");
        }
    }

    /// A start holds its seat's claim while the harness settles, which is when a startup hook asks who it is.
    #[test]
    fn me_answers_while_its_seat_is_being_started() {
        let home = tempfile::tempdir().unwrap();
        let schedules = Scheduler::open(
            home.path().join("schedules.json"),
            limits::REPEAT_FLOOR,
            limits::RETRY_GAP,
            limits::BLOCKER_TIMEOUT,
        )
        .unwrap();
        let d = Daemon::for_test(home.path(), schedules);
        let new = serde_json::json!({"name": "assistant", "dir": home.path()});
        SeatStore::new(d.config().paths.clone())
            .create(&serde_json::from_value(new).unwrap())
            .unwrap();
        let run = ProcId { pid: 1, start: 2 };
        let id: atm_core::id::AgentId = "assistant".parse().unwrap();
        let caller = Caller::Agent(
            Box::new(Record {
                harness: "claude".into(),
                model: None,
                effort: None,
                dir: home.path().into(),
                args: vec![],
                wrapper: vec![],
                launcher: run,
                agent: run,
                input: d.config().paths.input(&id),
                output: d.config().paths.output(&id),
                manage: false,
                sandbox: Default::default(),
                unboxed: false,
                grants: Default::default(),
                seat: Some("assistant".parse().unwrap()),
                started_by: None,
                skills: Vec::new(),
                mcps: Vec::new(),
                id,
            }),
            None,
        );
        let _start = d.claim("assistant").unwrap();
        match me(&d, &caller) {
            Ok(MeResult::Seat { view, .. }) => assert_eq!(view.name, "assistant"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn url_origin_keeps_only_a_plain_scheme_and_host() {
        for (url, shown) in [
            ("https://example.invalid", "https://example.invalid"),
            (
                "https://example.invalid/mcp?token=SECRET",
                "https://example.invalid/<hidden>",
            ),
            (
                "http://example.invalid:8080#SECRET",
                "http://example.invalid:8080/<hidden>",
            ),
            ("http://[::1]:8080/mcp", "http://[::1]:8080/<hidden>"),
            ("https://user:SECRET@example.invalid/mcp", "<hidden>"),
            ("https://user:SECRET#@example.invalid", "<hidden>"),
            ("https://user:SECRET?@example.invalid", "<hidden>"),
            ("https://example.invalid\\SECRET", "<hidden>"),
            ("https://user:1234", "https://user:1234"),
            ("https://example.invalid:SECRET", "<hidden>"),
            ("https://a:1:2", "<hidden>"),
            ("https://[SECRET]", "<hidden>"),
            ("https://", "<hidden>"),
            ("SECRET", "<hidden>"),
        ] {
            assert_eq!(url_origin(url), shown, "{url}");
        }
    }

    #[test]
    fn load_for_mutation_redacts_corrupt_toml_for_agents() {
        let home = tempfile::tempdir().unwrap();
        let store = SeatStore::new(atm_core::paths::Paths::at(home.path()));
        let seat: SeatName = "broken".parse().unwrap();
        std::fs::create_dir_all(atm_core::paths::Paths::at(home.path()).seat(&seat)).unwrap();
        std::fs::write(
            atm_core::paths::Paths::at(home.path()).seat_config(&seat),
            "summary = \"SECRET_TOML_SENTINEL\"\nbroken = [\n",
        )
        .unwrap();

        let agent_err = load_for_mutation(&store, &seat, true).unwrap_err();
        assert_eq!(agent_err.code, code::REFUSED);
        assert_eq!(agent_err.message, "seat config is unreadable");
        assert!(!agent_err.message.contains("SECRET_TOML_SENTINEL"));

        let owner_err = load_for_mutation(&store, &seat, false).unwrap_err();
        assert_eq!(owner_err.code, code::INVALID_PARAMS);
    }

    #[test]
    fn existing_seat_preflight_rejects_a_changed_config() {
        let home = tempfile::tempdir().unwrap();
        let store = SeatStore::new(atm_core::paths::Paths::at(home.path()));
        let name = "worker".parse().unwrap();
        store
            .create(&serde_json::from_value(serde_json::json!({"name": name})).unwrap())
            .unwrap();
        let snapshot = read_existing_seat(&store, None, &name).unwrap();
        recheck_existing_seat(&store, None, &name, &snapshot).unwrap();
        store
            .update(
                &serde_json::from_value(serde_json::json!({"name": name, "manage": true})).unwrap(),
            )
            .unwrap();
        let err = recheck_existing_seat(&store, None, &name, &snapshot).unwrap_err();
        assert_eq!(err.code, code::REFUSED);
        assert_eq!(err.message, "the seat changed while it was being checked");
    }

    #[test]
    fn check_choices_reply_size_enforces_max_line() {
        let small = SeatChoicesResult {
            harness: Some("claude".into()),
            rows: vec![SeatChoice {
                kind: ChoiceKind::Skill,
                name: "review".into(),
                description: "Review PRs".into(),
                source: ChoiceSource::Library,
                current: false,
            }],
            live: Vec::new(),
        };
        assert!(check_choices_reply_size("1", &small).is_ok());

        let big_desc = "a".repeat(8192);
        let rows: Vec<SeatChoice> = (0..140)
            .map(|i| SeatChoice {
                kind: ChoiceKind::Skill,
                name: format!("skill-{i:03}"),
                description: big_desc.clone(),
                source: ChoiceSource::Library,
                current: false,
            })
            .collect();
        let oversized = SeatChoicesResult {
            harness: Some("claude".into()),
            rows,
            live: Vec::new(),
        };
        let err = check_choices_reply_size("1", &oversized).unwrap_err();
        assert_eq!(err.code, code::REFUSED);
        assert_eq!(err.message, "too many choices to list");
    }
}
