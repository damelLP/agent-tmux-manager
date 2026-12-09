//! `me` and `seat.{new,update,show,rm}`, plus the `manage` and non-escalation checks shared with `start --seat`.

use super::{harness_kind, internal, invalid_params, sandbox_error, Caller, Claim, Daemon};
use crate::seats::{merge_update, SeatError, SeatStore};
use atm_core::harness::Harness;
use atm_core::id::{AgentId, SeatName, ValidId};
use atm_core::registry::Record;
use atm_core::seat::{McpServer, McpSource, ResolvedMcp, SeatConfig, SeatView};
use atm_protocol::{
    code, MeResult, SeatNewParams, SeatRmParams, SeatRmResult, SeatShowParams, SeatUpdateParams,
    WireError,
};
use atm_sandbox::{SandboxConfig, SandboxSpec};
use std::path::{Path, PathBuf};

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
    if matches!(from, Caller::Agent(record) if record.seat.as_ref() == Some(name)) {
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
    target_cfg: &SeatConfig,
    resolved_mcps: &[ResolvedMcp],
) -> Result<(), WireError> {
    check_seat_grants(d, caller, target_cfg, resolved_mcps, &[])
}

fn check_seat_grants(
    d: &Daemon,
    caller: &Record,
    target_cfg: &SeatConfig,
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

    if d.unboxed() && caller.unboxed {
        return Ok(());
    }
    let harness = Harness::parse(target_cfg.harness.as_deref().unwrap_or("claude"))
        .map_err(invalid_params)?;
    let dir = match target_cfg.dir.as_deref() {
        Some(path) => {
            check_seat_path("dir", path)?;
            path.to_path_buf()
        }
        // `seat.toml` has no default `dir` and no start-time fallback yet: use `caller.dir` as the placeholder so
        // `resolve` still checks `ro`, `rw`, `auth_dir`, `offline`, `manage`, `env`, and `git` without writing.
        None => caller.dir.clone(),
    };
    for path in target_cfg.sandbox.ro.iter().chain(&target_cfg.sandbox.rw) {
        check_seat_path("sandbox path", path)?;
    }

    let spec = SandboxSpec {
        bwrap_program: d.config().bwrap_exe.clone(),
        host_home: d.config().host_home.clone(),
        paths: d.config().paths.clone(),
        state_run: d.config().paths.run(),
        scratch_dir: PathBuf::new(),
        image_inbox: None,
        atm_bin: d.config().atm_exe.clone(),
        harness: harness_kind(harness),
        // Only grants are computed here; `atm_exe` avoids requiring the target harness binary to be on PATH.
        harness_bin: d.config().atm_exe.clone(),
        dir,
        wrapper: Vec::new(),
        harness_argv: Vec::new(),
        manage: target_cfg.manage,
        config: target_cfg.sandbox.clone(),
        agent: None,
        seat: None,
    };
    let resolved = atm_sandbox::resolve(&spec).map_err(sandbox_error)?;
    atm_sandbox::check_bounds(&caller.grants, resolved.grants()).map_err(sandbox_error)
}

pub fn new(d: &Daemon, from: &Caller, mut params: SeatNewParams) -> Result<SeatView, WireError> {
    let caller = from.manager("seats")?;
    if params.lead.is_none() {
        params.lead = caller.map(|record| record.id.clone());
    }
    super::start::validate_model_effort(params.model.as_deref(), params.effort.as_deref())?;
    let harness =
        Harness::parse(params.harness.as_deref().unwrap_or("claude")).map_err(invalid_params)?;
    if !d.unboxed() {
        super::start::inherit_login(
            caller,
            harness_kind(harness),
            &mut params.sandbox,
            &d.config().host_home,
            &d.config().paths,
        )?;
        validate_logins(d, &mut params.sandbox)?;
    }
    refuse_personal(&params.sandbox)?;
    let _claim = claim_seat(d, &params.name)?;
    let _tree = d.lock_seat_tree();
    if let Some(record) = d.registry().get(&(&params.name).into()).map_err(internal)? {
        return Err(WireError::new(
            code::CONFLICT,
            format!(
                "{} is already running (pid {})",
                params.name, record.agent.pid
            ),
        ));
    }
    let store = SeatStore::new(d.config().paths.clone());
    if store.exists(&params.name) {
        return Err(seat_error(SeatError::AlreadyExists(
            params.name.to_string(),
        )));
    }
    if let Some(caller) = caller {
        if let Some(lead) = &params.lead {
            check_lead(&store, caller, lead)?;
        }
        match std::fs::symlink_metadata(d.config().paths.seat(&params.name)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(internal(error)),
            Ok(_) => return Err(super::refused("seat directory already exists")),
        }
        // Filling a missing lead would bring existing seats under the new seat's lead chain.
        if let Some(seat) = store
            .list_names()
            .map_err(seat_error)?
            .into_iter()
            .find(|name| store.load_lead(name).as_deref() == Some(params.name.as_str()))
        {
            return Err(super::refused(format!(
                "cannot create seat '{}': seat '{seat}' names it as lead",
                params.name
            )));
        }
        let target_cfg = SeatConfig {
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
        };
        check_requested_mcps(caller, &target_cfg.mcps, &[])?;
        let resolved_mcps = store
            .resolve_mcps(&params.name, &target_cfg)
            .map_err(seat_error)?;
        check_seat_escalation(d, caller, &target_cfg, &resolved_mcps)?;
    } else {
        check_folder_grants(d, &params.sandbox.ro, &params.sandbox.rw)?;
    }
    let view = store.create(&params).map_err(seat_error)?;
    Ok(for_caller(from, view))
}

fn validate_logins(d: &Daemon, sandbox: &mut SandboxConfig) -> Result<(), WireError> {
    let c = d.config();
    sandbox.logins =
        atm_sandbox::login_list(sandbox, &c.host_home, &c.paths).map_err(sandbox_error)?;
    if let Some(dir) = &sandbox.auth_dir {
        atm_sandbox::check_login_dir(dir, &c.host_home, &c.paths).map_err(sandbox_error)?;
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
        Harness::parse(harness).map_err(invalid_params)?;
    }
    if let Some(sandbox) = &params.sandbox {
        refuse_personal(sandbox)?;
    }
    let _claim = claim_seat(d, &params.name)?;
    let _tree = d.lock_seat_tree();
    let store = SeatStore::new(d.config().paths.clone());
    let existing_cfg = load_for_mutation(&store, &params.name, caller.is_some())?;
    let retained = if caller.is_some() && metadata_only(&params) {
        existing_cfg.mcps.as_slice()
    } else {
        &[]
    };
    if let Some(caller) = caller {
        check_below(&store, caller, &params.name)?;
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
        check_existing_seat_bounds(d, &store, caller, &params.name, &existing_cfg, retained)?;
        // A rollover reloads soul.md with the run's actual grants, which may be wider
        // than seat.toml if a person overrode them at start.
        if params.soul.is_some() {
            if let Some(run) = d.registry().get(&(&params.name).into()).map_err(internal)? {
                if !d.unboxed() || !caller.unboxed {
                    atm_sandbox::check_bounds(&caller.grants, &run.grants)
                        .map_err(sandbox_error)?;
                }
                if run.mcps.iter().any(|mcp| !caller.mcps.contains(mcp)) {
                    return Err(super::refused(
                        "a running seat's MCP grants exceed the caller's",
                    ));
                }
            }
        }
    }
    let old_list = existing_cfg.sandbox.logins.clone();
    let retained = retained.to_vec();
    let mut merged_cfg = merge_update(existing_cfg, &params).map_err(seat_error)?;
    if caller.is_some() && old_list != merged_cfg.sandbox.logins {
        return Err(super::refused("agents cannot change a seat's login list"));
    }
    if !d.unboxed() {
        validate_logins(d, &mut merged_cfg.sandbox)?;
    }
    if let Some(caller) = caller {
        check_requested_mcps(caller, &merged_cfg.mcps, &retained)?;
        let merged_mcps = store
            .resolve_mcps(&params.name, &merged_cfg)
            .map_err(seat_error)?;
        check_seat_grants(d, caller, &merged_cfg, &merged_mcps, &retained)?;
    } else if params.sandbox.is_some() {
        check_folder_grants(d, &merged_cfg.sandbox.ro, &merged_cfg.sandbox.rw)?;
    } else {
        // Stale existing grants must not block unrelated person updates.
        check_folder_grants(d, &params.ro_add, &params.rw_add)?;
    }
    let mut view = store
        .write_update(&params, merged_cfg)
        .map_err(seat_error)?;
    view.running = is_running(d, &params.name)?;
    Ok(for_caller(from, view))
}

pub fn show(d: &Daemon, from: &Caller, params: SeatShowParams) -> Result<SeatView, WireError> {
    let store = SeatStore::new(d.config().paths.clone());
    let running = is_running(d, &params.name)?;
    let mut view = store.view(&params.name, running).map_err(seat_error)?;
    view.unboxed = d.unboxed();
    Ok(for_caller(from, view))
}

/// What an agent sees of a seat: every agent may show every seat (discovery), so what can hold secrets is hidden
/// from agents: MCP `args`, `env` and `headers` values, all of an MCP `url` but its scheme and host, and sandbox
/// `env` values. A person sees them all.
fn for_caller(from: &Caller, mut view: SeatView) -> SeatView {
    if let Caller::Agent(_) = from {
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

const HIDDEN: &str = "<hidden>";

/// `scheme://host[:port]` of `url`, without path, query or fragment, which can hold secrets; the rest shows as
/// `/<hidden>`. Strict on purpose, so no parser can read a secret as the host: a URL with sign-in details (`@`),
/// a `\`, or anything but a plain `host[:port]` before the path is `<hidden>` whole.
fn url_origin(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return HIDDEN.to_owned();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if url.contains(['@', '\\']) || !plain(scheme, "+-.") || !host_port(authority) {
        return HIDDEN.to_owned();
    }
    if rest.len() > authority.len() {
        format!("{scheme}://{authority}/{HIDDEN}")
    } else {
        format!("{scheme}://{authority}")
    }
}

/// `host`, `host:port`, `[ipv6]` or `[ipv6]:port`, with a host of ASCII letters, digits, `.` and `-`.
fn host_port(authority: &str) -> bool {
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !authority.ends_with(']') => (host, Some(port)),
        _ => (authority, None),
    };
    let host_ok = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(ipv6) => {
            plain(ipv6, ":.")
                && ipv6
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() || ":.".contains(c))
        }
        None => plain(host, ".-"),
    };
    host_ok && port.is_none_or(|port| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
}

/// Non-empty, and only ASCII letters, digits and `extra`.
fn plain(text: &str, extra: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

pub fn me(d: &Daemon, from: &Caller) -> Result<MeResult, WireError> {
    match from {
        Caller::Person(_) => Ok(MeResult::Person {
            address: from.address().to_string(),
            unboxed: d.unboxed(),
        }),
        Caller::Agent(record) => match &record.seat {
            Some(seat) => {
                let store = SeatStore::new(d.config().paths.clone());
                // Config may have changed since launch. Include only public fields as in seat.show. A read: no claim
                // of the seat, which its own start still holds while a startup hook asks.
                let mut view = for_caller(from, store.view(seat, true).map_err(seat_error)?);
                view.unboxed = d.unboxed() || record.unboxed;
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
                unboxed: d.unboxed() || record.unboxed,
                context: super::view::own_context(d, record),
            }),
        },
    }
}

pub fn rm(d: &Daemon, from: &Caller, params: SeatRmParams) -> Result<SeatRmResult, WireError> {
    let caller = editor(from, &params.name)?;
    let _claim = claim_seat(d, &params.name)?;
    let _tree = d.lock_seat_tree();
    let store = SeatStore::new(d.config().paths.clone());
    if !store.exists(&params.name) {
        return Err(seat_error(SeatError::NotFound(params.name.to_string())));
    }
    if let Some(caller) = caller {
        let cfg = load_for_mutation(&store, &params.name, true)?;
        check_below(&store, caller, &params.name)?;
        check_existing_seat_bounds(d, &store, caller, &params.name, &cfg, &[])?;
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

    let removed = store.remove(&params.name).map_err(seat_error)?;
    Ok(SeatRmResult {
        name: params.name,
        removed,
    })
}

/// Loads an existing seat config for `update` or `rm`; for agent callers, any unreadable/corrupt config is a refusal.
fn load_for_mutation(
    store: &SeatStore,
    name: &SeatName,
    is_agent: bool,
) -> Result<SeatConfig, WireError> {
    store
        .load_config(name)
        .map_err(|err| match (is_agent, &err) {
            (true, SeatError::NotFound(_)) | (false, _) => seat_error(err),
            (true, _) => WireError::new(
                code::REFUSED,
                format!("cannot verify grants of seat '{name}': {err}"),
            ),
        })
}

/// Checks existing grants before mutation. A metadata-only patch can retain owner-granted shared MCPs.
fn check_existing_seat_bounds(
    d: &Daemon,
    store: &SeatStore,
    caller: &Record,
    name: &SeatName,
    cfg: &SeatConfig,
    retained: &[ValidId],
) -> Result<(), WireError> {
    check_requested_mcps(caller, &cfg.mcps, retained)?;
    let mcps = store.resolve_mcps(name, cfg).map_err(|err| {
        WireError::new(
            code::REFUSED,
            format!("cannot verify MCPs of seat '{name}': {err}"),
        )
    })?;
    check_seat_grants(d, caller, cfg, &mcps, retained).map_err(|err| {
        if err.code == code::REFUSED {
            err
        } else {
            WireError::new(
                code::REFUSED,
                format!("cannot verify grants of seat '{name}': {}", err.message),
            )
        }
    })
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

/// Person callers do not run `check_seat_escalation`, but new folder grants must
/// still pass the same path rules used by sandbox resolution at start.
fn check_folder_grants(d: &Daemon, ro: &[PathBuf], rw: &[PathBuf]) -> Result<(), WireError> {
    if d.unboxed() {
        return Ok(());
    }
    for path in ro.iter().chain(rw) {
        check_seat_path("sandbox path", path)?;
        atm_sandbox::check_grant_dir(path, &d.config().host_home, &d.config().paths)
            .map_err(sandbox_error)?;
    }
    Ok(())
}

fn check_seat_path(label: &str, path: &Path) -> Result<(), WireError> {
    if !path.is_absolute() && !path.starts_with("~") {
        return Err(invalid_params(format!(
            "{label} '{}' must be absolute or ~-prefixed",
            path.display()
        )));
    }
    Ok(())
}

pub(crate) fn seat_error(error: SeatError) -> WireError {
    let code = match error {
        SeatError::BadConfig(_)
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
        let caller = Caller::Agent(Box::new(Record {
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
        }));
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
}
