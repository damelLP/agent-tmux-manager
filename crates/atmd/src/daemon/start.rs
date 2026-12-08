//! Start an agent and register it once the launcher reports its identity.

use super::{
    harness_kind, internal, route, sandbox_error, seat, stop, watch, Caller, Claim, Daemon,
};
use crate::harness::{self, SoulDelivery};
use crate::launcher::{self, Report, Spec};
use crate::procid::Held;
use crate::seat_runtime::{self, PreparedSeatRuntime};
use crate::seats::SeatStore;
use atm_core::harness::Harness;
use atm_core::id::AgentId;
use atm_core::id::SeatName;
use atm_core::limits::{GRACE, REPORT_WAIT, SETTLE};
use atm_core::registry::{Record, Starter};
use atm_core::seat::{ResolvedMcp, ResolvedSkill, SeatConfig, SkillSource};
use atm_protocol::{code, StartParams, StartResult, WireError};
use atm_sandbox::{EffectiveGrants, PreparedSandbox, SandboxConfig, SandboxSpec, SeatMounts};
use serde_json::{Map, Value};
use std::fs::{self, DirBuilder};
use std::io::{self, BufRead, BufReader};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc};
use std::thread;

/// A seat being started: its name, and the skills and MCPs its `seat.toml` resolved to.
struct Seat {
    name: SeatName,
    skills: Vec<ResolvedSkill>,
    mcps: Vec<ResolvedMcp>,
}

/// Start on behalf of the authenticated caller. Agent starts are bounded by their record.
pub fn start(d: &Arc<Daemon>, caller: &Caller, p: StartParams) -> Result<StartResult, WireError> {
    start_when(d, caller.authorize_start(&p.args)?, p, &|| true)
}

/// Named settings are single values, never extra flags. The harness decides which words it accepts.
pub(super) fn validate_model_effort(
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<(), WireError> {
    for (name, value) in [("model", model), ("effort", effort)] {
        if value.is_some_and(|s| {
            s.is_empty()
                || s.starts_with('-')
                || s.chars().any(|c| c.is_whitespace() || c.is_control())
        }) {
            return Err(super::invalid_params(format!(
                "{name} must be a nonempty word with no leading '-' or whitespace or control characters"
            )));
        }
    }
    Ok(())
}

/// As [`start`], if `still` holds once the id is claimed: a start asked for by something a stop can end. Else
/// refused as busy (CONFLICT), with nothing written.
pub fn start_when(
    d: &Arc<Daemon>,
    manager: Option<&Record>,
    p: StartParams,
    still: &dyn Fn() -> bool,
) -> Result<StartResult, WireError> {
    let name: Option<SeatName> = p
        .seat
        .as_deref()
        .map(str::parse)
        .transpose()
        .map_err(super::invalid_params)?;
    if let (Some(name), Some(id)) = (&name, &p.id) {
        if name.as_str() != id {
            return Err(super::invalid_params(format!(
                "cannot rename seat '{name}' to '{id}'"
            )));
        }
    }
    let explicit_harness = p
        .harness
        .as_deref()
        .map(Harness::parse)
        .transpose()
        .map_err(super::invalid_params)?;
    let id = name
        .as_ref()
        .map(ToString::to_string)
        .or_else(|| p.id.clone());
    let (id, _claim) = claim_id(
        d,
        explicit_harness.unwrap_or(Harness::Claude),
        id,
        name.is_some(),
    )?;
    let mut p = p;
    let seat = name
        .as_ref()
        .map(|name| with_seat(d, name, manager, &mut p))
        .transpose()?;
    if !still() {
        return Err(WireError::new(
            code::CONFLICT,
            format!("{id} is no longer wanted"),
        ));
    }
    launch_claimed(d, id, manager, p, seat, None)
}

/// Fresh start after an explicit restart, not a rollover: the old run's flags and grants are not inherited.
/// The previous working folder is only a fallback for a seat which does not set `dir`.
pub(super) fn restart_claimed(
    d: &Arc<Daemon>,
    source: &Record,
    cfg: SeatConfig,
) -> Result<(), WireError> {
    let name = source
        .seat
        .as_ref()
        .ok_or_else(|| super::refused("only a seat can restart"))?;
    let mut p = StartParams {
        id: None,
        harness: None,
        model: None,
        effort: None,
        dir: source.dir.clone(),
        wrapper: Vec::new(),
        args: Vec::new(),
        manage: false,
        sandbox: Default::default(),
        seat: Some(name.to_string()),
        dir_explicit: false,
        auth_explicit: false,
        manage_explicit: None,
    };
    let store = SeatStore::new(d.config().paths.clone());
    let seat = with_seat_config(d, &store, name, None, &mut p, cfg)?;
    launch_claimed(d, source.id.clone(), None, p, Some(seat), None).map(drop)
}

pub(super) fn replacement(
    d: &Arc<Daemon>,
    source: &Record,
    target: &Path,
) -> Result<(), WireError> {
    let name = source
        .seat
        .as_ref()
        .ok_or_else(|| super::refused("only a seat rolls over"))?;
    let store = SeatStore::new(d.config().paths.clone());
    let cfg = store.load_config(name).map_err(seat::seat_error)?;
    let seat = Seat {
        name: name.clone(),
        skills: store.resolve_skills(name, &cfg).map_err(seat::seat_error)?,
        mcps: store.resolve_mcps(name, &cfg).map_err(seat::seat_error)?,
    };
    // Never pick up newly granted MCPs on a daemon-driven restart.
    if seat
        .mcps
        .iter()
        .any(|m| !source.mcps.contains(&m.name.to_string()))
    {
        return Err(super::refused("seat MCP grants changed since start"));
    }
    if seat
        .skills
        .iter()
        .any(|s| !source.skills.contains(&s.name.to_string()))
    {
        return Err(super::refused("seat skill grants changed since start"));
    }
    let p = StartParams {
        id: Some(source.id.to_string()),
        seat: Some(name.to_string()),
        harness: Some(source.harness.clone()),
        model: source.model.clone(),
        effort: source.effort.clone(),
        dir: source.dir.clone(),
        wrapper: source.wrapper.clone(),
        args: source.args.clone(),
        manage: source.manage,
        sandbox: source.sandbox.clone(),
        dir_explicit: true,
        manage_explicit: Some(source.manage),
        auth_explicit: false,
    };
    launch_claimed(
        d,
        source.id.clone(),
        None,
        p,
        Some(seat),
        Some((source, target)),
    )
    .map(drop)
}

fn launch_claimed(
    d: &Arc<Daemon>,
    id: AgentId,
    manager: Option<&Record>,
    mut p: StartParams,
    seat: Option<Seat>,
    replacement: Option<(&Record, &Path)>,
) -> Result<StartResult, WireError> {
    validate_model_effort(p.model.as_deref(), p.effort.as_deref())?;
    let harness =
        Harness::parse(p.harness.as_deref().unwrap_or("claude")).map_err(super::invalid_params)?;
    if !p.dir.is_absolute() || !p.dir.is_dir() {
        return Err(super::invalid_params(format!(
            "no such folder: {}",
            p.dir.display()
        )));
    }
    if d.unboxed() && manager.is_some_and(|record| !record.unboxed) {
        return Err(super::refused(
            "a boxed agent cannot start an unboxed agent",
        ));
    }
    // Before anything is written: a refused seat start leaves no trace.
    if !d.unboxed() && seat.is_some() {
        seat::refuse_personal(&p.sandbox)?;
    }
    p.harness = Some(harness.id().into());
    // Shared by ordinary starts, scheduled starts and rollover replacements. Validate before
    // modifying the previous run's files or starting a process.
    let soul = if let Some(seat) = &seat {
        SeatStore::new(d.config().paths.clone())
            .load_soul(&seat.name)
            .map_err(seat::seat_error)?
    } else {
        None
    };
    let soul_delivery = soul
        .as_deref()
        .and_then(|text| harness::soul_delivery(harness, text));
    if d.unboxed() {
        let prepared = prepare_unboxed(d, &id, &p, seat.as_ref(), harness, soul_delivery)
            .inspect_err(|_| {
                let _ = discard(d, &id, None);
                let _ = fs::remove_dir(d.config().paths.agent(&id));
            })?;
        return launch_prepared(d, id, manager, p, seat, None, prepared);
    }
    if let (Some(manager), Some(seat)) = (manager, &seat) {
        let asked = SeatConfig {
            harness: Some(harness.id().into()),
            dir: Some(p.dir.clone()),
            mcps: seat.mcps.iter().map(|mcp| mcp.name.clone()).collect(),
            manage: p.manage,
            sandbox: p.sandbox.clone(),
            ..SeatConfig::default()
        };
        seat::check_seat_escalation(d, manager, &asked, &seat.mcps)?;
    }
    let home = &d.config().host_home;
    let root = &d.config().paths.root;
    let kind = harness_kind(harness);
    let list = match replacement {
        Some((old, _)) => old.grants.logins.clone(),
        None => {
            inherit_login(manager, kind, &mut p.sandbox, home, root)?;
            atm_sandbox::login_list(&p.sandbox, home, root).map_err(sandbox_error)?
        }
    };
    if let Some(manager) = manager {
        let custom = p
            .sandbox
            .auth_dir
            .as_deref()
            .map(|path| atm_sandbox::check_login_dir(path, home, root))
            .transpose()
            .map_err(sandbox_error)?;
        atm_sandbox::check_login_grants(
            &manager.grants,
            Some(kind),
            custom.iter().chain(list.iter().flatten()),
        )
        .map_err(sandbox_error)?;
    }
    let mut mount = p.sandbox.clone();
    mount.logins = None;
    if let Some((old, target)) = replacement {
        mount.auth_dir =
            (old.grants.custom_auth_dir.is_some() || list.is_some()).then(|| target.to_owned());
    } else if let Some(dirs) = &list {
        let now = super::agent::now_ms();
        mount.auth_dir = Some(
            d.logins
                .choose(dirs, p.model.as_deref(), now)
                .map_err(|until| {
                    super::refused(format!(
                        "all allowed logins out of usage until {}",
                        until.unwrap_or(now)
                    ))
                })?
                .clone(),
        );
    } else if !(manager.is_none() && p.auth_explicit && mount.auth_dir.is_some()) {
        let actual = match &mount.auth_dir {
            Some(path) => {
                Some(atm_sandbox::check_login_dir(path, home, root).map_err(sandbox_error)?)
            }
            // A missing default cannot match an existing canonical login. Let ordinary
            // runtime/box validation report it in its usual order.
            None => atm_sandbox::default_auth_dir(kind, home).ok(),
        };
        if let Some(until) = actual.and_then(|path| {
            d.logins
                .until(&path, p.model.as_deref(), super::agent::now_ms())
        }) {
            return Err(super::refused(format!("login out of usage until {until}")));
        }
    }

    let scratch = d.config().paths.scratch(&id);
    let runtime_dir = d.config().paths.seat_runtime(&id);
    let discard = || discard(d, &id, replacement.map(|(old, _)| old));
    let auth_dir = mount.auth_dir.as_deref();
    let runtime = seat
        .as_ref()
        .map(|seat| {
            let runtime = seat_runtime::prepare_runtime(
                &runtime_dir,
                &d.config().host_home,
                auth_dir,
                harness,
                &seat.skills,
                &seat.mcps,
            )?;
            if let Some(SoulDelivery::Brief(text)) = &soul_delivery {
                seat_runtime::save_fallback_soul(&runtime_dir, text)
                    .map_err(|e| format!("cannot save fallback soul: {e}"))?;
            }
            Ok::<_, String>(runtime)
        })
        .transpose()
        .map_err(|why| {
            let _ = discard();
            WireError::new(code::REFUSED, why)
        })?;
    // Every agent hides the owner's personal setup: an agent without a seat gets a seat's with no skills and no MCPs,
    // its flags naming no file, unless its `[sandbox]` says `personal` (sandbox design, amended 3 Dec).
    let bare = (seat.is_none() && !p.sandbox.personal)
        .then(|| seat_runtime::bare_args(&d.config().host_home, auth_dir, harness))
        .transpose()
        .map_err(|why| {
            let _ = discard();
            WireError::new(code::REFUSED, why)
        })?;
    let (seat_args, allow) = match (&runtime, &bare) {
        (Some(runtime), _) => (&runtime.extra_args[..], &runtime.settings_allow[..]),
        (None, Some(bare)) => (&bare[..], &[][..]),
        (None, None) => (&[][..], &[][..]),
    };
    let harness_argv = own_args(d, harness, seat_args, allow, &p.args)
        .map(|mut args| {
            if let Some(SoulDelivery::Args(soul)) = soul_delivery {
                args.splice(..0, soul);
            }
            harness::argv(harness, p.model.as_deref(), p.effort.as_deref(), &args)
        })
        .inspect_err(|_| {
            let _ = discard();
        })?;
    let name = harness_argv.first().map(String::as_str).unwrap_or_default();
    let harness_bin = on_path(name).ok_or_else(|| {
        let _ = discard();
        WireError::new(code::REFUSED, format!("{name} is not on atmd's PATH"))
    })?;
    let seat_mounts = match (&seat, &runtime) {
        (Some(seat), Some(runtime)) => Some(seat_mounts(d, seat, runtime).inspect_err(|_| {
            let _ = discard();
        })?),
        // The masks alone: nothing from the state folder.
        _ if bare.is_some() => Some(SeatMounts {
            mask_harness_personal: true,
            ..SeatMounts::default()
        }),
        _ => None,
    };
    // There is no start without a box. `prepare` makes the scratch, and with it the agent's folder (0700).
    let spec = SandboxSpec {
        bwrap_program: d.config().bwrap_exe.clone(),
        host_home: d.config().host_home.clone(),
        state_root: d.config().paths.root.clone(),
        state_run: d.config().paths.run(),
        scratch_dir: scratch.clone(),
        image_inbox: Some(d.config().paths.image_inbox(&id)),
        atm_bin: d.config().atm_exe.clone(),
        harness: harness_kind(harness),
        harness_bin,
        dir: p.dir.clone(),
        // Inside the box, in front of the harness: a wrapper outside it would be a way around the box.
        wrapper: p.wrapper.clone(),
        harness_argv,
        manage: p.manage,
        config: mount.clone(),
        agent: Some((id.clone(), seat.as_ref().map(|seat| seat.name.clone()))),
        seat: seat_mounts,
    };
    // An agent gives no more than it has. Checked on what was resolved, never on what was asked for, and before
    // anything is written: a refused start leaves no placeholder in a folder outside the manager's grants.
    let mut prepared = atm_sandbox::resolve(&spec)
        .and_then(|resolved| {
            if (replacement.is_some() || list.is_some())
                && resolved.grants().custom_auth_dir != mount.auth_dir
            {
                return Err(atm_sandbox::SandboxError::BadLogins(
                    "selected login changed",
                ));
            }
            let mut child = resolved.grants().clone();
            child.logins = list.clone();
            if let Some(manager) = manager {
                atm_sandbox::check_subgrant(&manager.grants, &child)?;
            }
            if let Some((old, _)) = replacement {
                // The wrapper is unchanged, not newly delegated. Check all other mount grants
                // after canonicalization so a symlink edit cannot widen a daemon-driven launch.
                child.has_wrapper = false;
                atm_sandbox::check_bounds(&old.grants, &child)?;
            }
            let parent = manager.or(replacement.map(|(old, _)| old));
            let masks = list
                .iter()
                .flatten()
                .chain(parent.into_iter().flat_map(|p| {
                    p.grants
                        .hidden_logins
                        .iter()
                        .chain(p.grants.logins.iter().flatten())
                }));
            Ok(resolved.with_login_masks(masks.cloned()))
        })
        .and_then(|resolved| resolved.prepare())
        .map_err(|error| {
            let _ = discard();
            sandbox_error(error)
        })?;

    if replacement
        .is_some_and(|(_, target)| prepared.grants.active_login.as_deref() != Some(target))
    {
        let _ = discard();
        return Err(super::refused("login folder changed since start"));
    }
    prepared.grants.logins = list;
    launch_prepared(
        d,
        id,
        manager,
        p,
        seat,
        replacement.map(|(old, _)| old),
        prepared,
    )
}

fn prepare_unboxed(
    d: &Daemon,
    id: &AgentId,
    p: &StartParams,
    seat: Option<&Seat>,
    harness: Harness,
    soul: Option<SoulDelivery<'_>>,
) -> Result<PreparedSandbox, WireError> {
    let paths = &d.config().paths;
    let mut args = own_args(d, harness, &[], &[], &p.args)?;
    match soul {
        Some(SoulDelivery::Args(soul)) => drop(args.splice(..0, soul)),
        Some(SoulDelivery::Brief(soul)) => {
            seat_runtime::prepare_soul_only(&paths.seat_runtime(id), soul)
                .map_err(super::refused)?;
        }
        None => (),
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(paths.agent(id))
        .map_err(internal)?;
    if let Some(seat) = seat {
        ensure_seat_files(d, &seat.name)?;
    }
    let mut argv = p.wrapper.clone();
    argv.extend(harness::argv(
        harness,
        p.model.as_deref(),
        p.effort.as_deref(),
        &args,
    ));
    Ok(PreparedSandbox {
        argv,
        dir: p.dir.clone(),
        grants: EffectiveGrants {
            manage: p.manage,
            ..EffectiveGrants::default()
        },
        fds: Vec::new(),
    })
}

/// What a start that goes no further undoes, without removing any earlier outputs.
fn discard(d: &Daemon, id: &AgentId, replacement: Option<&Record>) -> io::Result<()> {
    let _ = atm_sandbox::clean_scratch(&d.config().paths.scratch(id));
    let _ = seat_runtime::clean_runtime(&d.config().paths.seat_runtime(id));
    match replacement {
        Some(old) => d.registry().put(old),
        None => d.registry().remove(id),
    }
}

fn launch_prepared(
    d: &Arc<Daemon>,
    id: AgentId,
    manager: Option<&Record>,
    p: StartParams,
    seat: Option<Seat>,
    replacement: Option<&Record>,
    prepared: PreparedSandbox,
) -> Result<StartResult, WireError> {
    let paths = &d.config().paths;
    let folder = paths.agent(&id);
    let discard = || discard(d, &id, replacement);
    let unboxed = d.unboxed();
    let atm_core_home = unboxed
        .then(|| paths.root.canonicalize())
        .transpose()
        .map_err(internal)?;
    keep_output(&paths.output(&id)).map_err(|error| {
        let _ = discard();
        internal(error)
    })?;

    let spec = Spec {
        dir: prepared.dir,
        argv: prepared.argv,
        atm_core_home,
        input: paths.input(&id),
        output: paths.output(&id),
        grace_ms: GRACE.as_millis() as u64,
        replacement: replacement
            .map(|_| launcher::Ticket::issue(&folder))
            .transpose()
            .map_err(internal)?,
        fds: prepared.fds.iter().map(|fd| fd.as_raw_fd()).collect(),
    };
    let report = launch(&d.config().launcher_exe, &folder, &spec);
    // The launcher has its own copies now, and `bwrap` gets them from it on boxed starts.
    drop(prepared.fds);
    let report = report.inspect_err(|_| {
        // The folder goes only if the launcher left nothing in it to inspect.
        let _ = atm_sandbox::clean_scratch(&paths.scratch(&id));
        let _ = seat_runtime::clean_runtime(&paths.seat_runtime(&id));
        let _ = fs::remove_dir(&folder);
    })?;
    let (launcher, agent) = match report {
        Report::Failed { error } => {
            // Only what this run made: earlier runs' `out.<n>` stay, and so does the folder that holds them.
            let removed = match fs::remove_file(&spec.output) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
            discard().and(removed).map_err(internal)?;
            return Err(WireError::new(code::REFUSED, error));
        }
        Report::Started { launcher, agent } => (launcher, agent),
    };
    let record = Record {
        id: id.clone(),
        harness: p.harness.unwrap_or_else(|| Harness::Claude.id().into()),
        model: p.model,
        effort: p.effort,
        dir: spec.dir,
        wrapper: p.wrapper,
        args: p.args,
        launcher,
        agent,
        input: spec.input,
        output: spec.output,
        manage: p.manage,
        sandbox: p.sandbox,
        unboxed,
        grants: prepared.grants,
        seat: seat.as_ref().map(|seat| seat.name.clone()),
        started_by: match replacement {
            Some(old) => old.started_by.clone(),
            None => Some(match manager {
                Some(record) => Starter::Agent {
                    id: record.id.clone(),
                    seat: record.seat.clone(),
                },
                None => Starter::Person,
            }),
        },
        skills: seat
            .iter()
            .flat_map(|seat| &seat.skills)
            .map(|s| s.name.to_string())
            .collect(),
        mcps: seat
            .iter()
            .flat_map(|seat| &seat.mcps)
            .map(|m| m.name.to_string())
            .collect(),
    };

    let settled = || match Held::open(launcher)? {
        Some(held) => held.exited(SETTLE).map(|exited| !exited),
        None => Ok(false),
    };
    let running = if replacement.is_some() {
        // A failed startup is not the generation to inherit the parked checkpoint.
        // Until it settles, the ticket (not record.json) owns this launcher on recovery.
        settled().and_then(|alive| {
            if alive {
                d.registry().put(&record)?;
            }
            Ok(alive)
        })
    } else {
        d.registry().put(&record).and_then(|()| settled())
    };
    if !matches!(running, Ok(true)) {
        let cleaned = stop::cleanup(&record);
        let removed = discard();
        running.map_err(internal)?;
        cleaned.map_err(internal)?;
        removed.map_err(internal)?;
        return Err(WireError::new(
            code::REFUSED,
            format!(
                "{id} exited at once; its output is in {}",
                record.output.display()
            ),
        ));
    }

    route::attach(d, &record, true);
    watch::watch(d, &record);
    Ok(StartResult {
        id: id.to_string(),
        pid: agent.pid,
        unboxed,
    })
}

/// Renames the last run's output to `out.<n>`, one above the highest kept there (1 if none).
fn keep_output(output: &Path) -> io::Result<()> {
    if !output.try_exists()? {
        return Ok(());
    }
    let folder = output
        .parent()
        .ok_or_else(|| io::Error::other("an output file has no folder"))?;
    let mut highest = 0;
    for entry in fs::read_dir(folder)? {
        let name = entry?.file_name();
        if let Some(n) = name
            .to_str()
            .and_then(|name| name.strip_prefix("out."))
            .and_then(|n| n.parse::<u64>().ok())
        {
            highest = highest.max(n);
        }
    }
    fs::rename(output, folder.join(format!("out.{}", highest + 1)))
}

/// Claims `id`, or the first free `<harness>-<n>`. A throwaway never takes a seat's name: asked for, it is refused;
/// generated, it is skipped. `seat`: `id` is the seat being started.
fn claim_id(
    d: &Daemon,
    harness: Harness,
    id: Option<String>,
    seat: bool,
) -> Result<(AgentId, Claim<'_>), WireError> {
    let seats = SeatStore::new(d.config().paths.clone());
    if let Some(id) = id {
        let id: AgentId = id.parse().map_err(|_| {
            super::invalid_params(format!(
                "bad id '{id}': use letters, digits, '.', '_' or '-', at most 64"
            ))
        })?;
        let claim = d
            .claim(&id)
            .ok_or_else(|| WireError::new(code::CONFLICT, format!("{id} is busy")))?;
        if !seat && seats.exists(&SeatName::from(&id)) {
            return Err(WireError::new(
                code::CONFLICT,
                format!("seat '{id}' exists; start it with --seat {id}"),
            ));
        }
        if let Some(record) = d.registry().get(&id).map_err(internal)? {
            return Err(WireError::new(
                code::CONFLICT,
                format!("{id} is already running (pid {})", record.agent.pid),
            ));
        }
        return Ok((id, claim));
    }

    for n in 1u64.. {
        let id: AgentId = format!("{}-{n}", harness.id()).parse().map_err(internal)?;
        if let Some(claim) = d.claim(&id) {
            if seats.exists(&SeatName::from(&id)) {
                continue;
            }
            match d.registry().get(&id) {
                Ok(None) => return Ok((id, claim)),
                // Skip unreadable records, but don't loop on failures to reach the agent folder.
                Err(error) if !d.config().paths.agent(&id).try_exists().unwrap_or(false) => {
                    return Err(internal(error));
                }
                _ => (),
            }
        }
    }
    Err(internal(format!("no free {} id", harness.id())))
}

/// Loads seat `name` and fills `p` from its `seat.toml` where the start did not say (start > `seat.toml`): the id is
/// the seat's name. A harness switch does not inherit the seat's model or effort.
fn with_seat(
    d: &Daemon,
    name: &SeatName,
    manager: Option<&Record>,
    p: &mut StartParams,
) -> Result<Seat, WireError> {
    let store = SeatStore::new(d.config().paths.clone());
    let cfg = {
        let _tree = manager.map(|_| d.lock_seat_tree());
        let cfg = store.load_config(name).map_err(seat::seat_error)?;
        if let Some(manager) = manager {
            let allowed = manager.seat.as_ref().is_some_and(|own| {
                store.load_config(own).is_ok_and(|cfg| cfg.lead.is_none())
                    || store.is_above(own, name)
            });
            if !allowed {
                return Err(super::refused(format!(
                    "{name} is not below you; ask its lead or the chief"
                )));
            }
        }
        cfg
    };
    with_seat_config(d, &store, name, manager, p, cfg)
}

fn with_seat_config(
    d: &Daemon,
    store: &SeatStore,
    name: &SeatName,
    manager: Option<&Record>,
    p: &mut StartParams,
    cfg: SeatConfig,
) -> Result<Seat, WireError> {
    let (skills, mcps) = if d.unboxed() {
        (Vec::new(), Vec::new())
    } else {
        let skills = store.resolve_skills(name, &cfg).map_err(seat::seat_error)?;
        let mcps = store.resolve_mcps(name, &cfg).map_err(seat::seat_error)?;
        seat::refuse_personal(&cfg.sandbox)?;
        if let Some(manager) = manager {
            seat::check_seat_escalation(d, manager, &cfg, &mcps)?;
        }
        (skills, mcps)
    };
    p.id = Some(name.to_string());

    // A seat with no harness runs claude, so its model and effort are claude's.
    let same_harness = match p.harness.as_deref() {
        None => true,
        Some(asked) => {
            Harness::parse(asked).ok()
                == Harness::parse(cfg.harness.as_deref().unwrap_or("claude")).ok()
        }
    };
    if same_harness {
        p.model = p.model.take().or(cfg.model);
        p.effort = p.effort.take().or(cfg.effort);
    }
    if p.harness.is_none() {
        p.harness = cfg.harness;
    }
    if let Some(dir) = cfg.dir.filter(|_| !p.dir_explicit) {
        p.dir = atm_core::paths::expand_tilde(&dir, &d.config().host_home);
    }
    p.manage = p.manage_explicit.unwrap_or(cfg.manage || p.manage);
    // `auth_dir` names one harness's login folder: on another harness the seat's is dropped (design, goal 5).
    let mut seat_sandbox = cfg.sandbox;
    if !same_harness {
        seat_sandbox.auth_dir = None;
        seat_sandbox.logins = None;
    }
    p.sandbox = merge_sandbox(seat_sandbox, std::mem::take(&mut p.sandbox));
    Ok(Seat {
        name: name.to_owned(),
        skills,
        mcps,
    })
}

/// A restricted same-harness manager passes its list down by default. Naming one login narrows it to one.
pub(super) fn inherit_login(
    manager: Option<&Record>,
    kind: atm_sandbox::HarnessKind,
    cfg: &mut SandboxConfig,
    home: &Path,
    root: &Path,
) -> Result<(), WireError> {
    if let Some(parent) = manager
        .filter(|p| p.grants.harness == Some(kind))
        .and_then(|p| p.grants.logins.as_ref())
    {
        if cfg.logins.is_none() {
            cfg.logins = Some(match cfg.auth_dir.take() {
                Some(p) => {
                    vec![atm_sandbox::check_login_dir(&p, home, root).map_err(sandbox_error)?]
                }
                None => parent.clone(),
            });
        }
    }
    Ok(())
}

/// `seat.toml`'s `[sandbox]` with the start's on top: `auth_dir` and `git` when given, `ro` and `rw` when not empty,
/// `env` key by key; offline if either says so.
fn merge_sandbox(seat: SandboxConfig, start: SandboxConfig) -> SandboxConfig {
    let mut env = seat.env;
    env.extend(start.env);
    SandboxConfig {
        ro: if start.ro.is_empty() {
            seat.ro
        } else {
            start.ro
        },
        rw: if start.rw.is_empty() {
            seat.rw
        } else {
            start.rw
        },
        logins: start
            .logins
            .clone()
            .or_else(|| start.auth_dir.is_none().then_some(seat.logins).flatten()),
        auth_dir: start
            .auth_dir
            .or_else(|| start.logins.is_none().then_some(seat.auth_dir).flatten()),
        offline: seat.offline || start.offline,
        personal: seat.personal || start.personal,
        git: start.git.or(seat.git),
        env,
    }
}

/// What the seat's box mounts: its config, responsibilities, shared skills and runtime read-only;
/// its `notes/`, local `skills/`, and `soul.md` writable; and the runtime's overlays.
fn seat_mounts(
    d: &Daemon,
    seat: &Seat,
    runtime: &PreparedSeatRuntime,
) -> Result<SeatMounts, WireError> {
    let name = &seat.name;
    let mut ro_paths = vec![d.config().paths.seat_config(name)];
    let responsibilities = d.config().paths.seat_responsibilities(name);
    if fs::symlink_metadata(&responsibilities).is_ok() {
        ro_paths.push(responsibilities);
    }
    ro_paths.extend(
        seat.skills
            .iter()
            .filter(|skill| skill.source != SkillSource::Local)
            .map(|skill| skill.dir.clone()),
    );
    ro_paths.extend(runtime.ro_mounts.iter().cloned());
    Ok(SeatMounts {
        ro_paths,
        rw_paths: ensure_seat_files(d, name)?,
        mask_harness_personal: true,
        overlays: runtime.overlays.clone(),
        pi_memory_home: runtime
            .pi_memory
            .then(|| d.config().paths.seat_notes(name).join("pi-memory")),
    })
}

fn ensure_seat_files(d: &Daemon, name: &SeatName) -> Result<Vec<PathBuf>, WireError> {
    let mut paths = vec![
        d.config().paths.seat_notes(name),
        d.config().paths.seat_skills(name),
    ];
    for dir in &paths {
        match DirBuilder::new().mode(0o700).create(dir) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                return Err(internal(error))
            }
            _ => {}
        }
    }
    let soul = SeatStore::new(d.config().paths.clone())
        .ensure_soul(name)
        .map_err(seat::seat_error)?;
    paths.push(soul);
    Ok(paths)
}

/// Runs the launcher on `spec` and reads its report. `folder`, the agent's, is already there. The launcher alone
/// inherits `spec.fds`, the box's mount descriptors.
fn launch(exe: &Path, folder: &Path, spec: &Spec) -> Result<Report, WireError> {
    let mut command = Command::new(exe);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    launcher::inherit(&mut command, spec.fds.clone());
    let mut child = command.spawn().map_err(internal)?;
    let written = match child.stdin.take() {
        Some(stdin) => serde_json::to_writer(stdin, spec).map_err(internal),
        None => Err(internal("the launcher has no stdin")),
    };
    // Reap the original launcher even on a write error. Its exit status is not the report.
    let waited = child.wait();
    written?;
    waited.map_err(internal)?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| internal("the launcher has no stdout"))?;
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .spawn(move || {
            let mut line = Vec::new();
            let result = BufReader::new(stdout)
                .read_until(b'\n', &mut line)
                .map(|_| line);
            let _ = tx.send(result);
        })
        .map_err(internal)?;
    if let Ok(line) = rx.recv_timeout(REPORT_WAIT) {
        let line = line.map_err(internal)?;
        if line.ends_with(b"\n") {
            if let Ok(report) = serde_json::from_slice(&line) {
                return Ok(report);
            }
        }
    }
    // Without an identity from the launcher, there is no process we can safely signal.
    Err(internal(format!(
        "launcher did not report; left {} for inspection",
        folder.display()
    )))
}

/// The caller's harness arguments, after any atm adds: a seat's skill and MCP flags (`seat`), and for agy its
/// atm and socket folders. agy runs shell commands in its own sandbox, which sees only its workspace, `/tmp` and
/// `--add-dir` folders: in a box it would find neither `atm` nor atmd's socket, so every agy agent gets both folders
/// *(owner, 3 Dec: "Yes, add both automatically")*. Both are already visible in every box; this grants agy no
/// permission to run anything. A seat's MCP permissions (`allow`) join the caller's `--settings`, since agy takes one.
fn own_args(
    d: &Daemon,
    harness: Harness,
    seat: &[String],
    allow: &[String],
    args: &[String],
) -> Result<Vec<String>, WireError> {
    let mut own = Vec::new();
    if harness == Harness::Agy {
        for folder in [
            d.config().atm_exe.parent(),
            Some(d.config().paths.run().as_path()),
        ]
        .into_iter()
        .flatten()
        {
            own.push("--add-dir".to_owned());
            own.push(folder.to_string_lossy().into_owned());
        }
    }
    own.extend(seat.iter().cloned());
    if allow.is_empty() {
        own.extend(args.iter().cloned());
        return Ok(own);
    }
    let (settings, rest) = take_settings(args)?;
    own.push("--settings".to_owned());
    own.push(with_allowed(settings, allow)?.to_string());
    own.extend(rest);
    Ok(own)
}

/// Splits the caller's one `--settings <json>` (or `--settings=<json>`) out of `args`: `{}` if there is none.
fn take_settings(args: &[String]) -> Result<(Value, Vec<String>), WireError> {
    let mut settings = None;
    let mut rest = Vec::new();
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let given = match word.strip_prefix("--settings") {
            Some("") => Some(
                words
                    .next()
                    .map(String::as_str)
                    .ok_or_else(|| super::invalid_params("--settings needs a value"))?,
            ),
            Some(value) => value.strip_prefix('='),
            None => None,
        };
        let Some(given) = given else {
            rest.push(word.clone());
            continue;
        };
        if settings.is_some() {
            return Err(super::invalid_params("agy takes one --settings"));
        }
        let parsed: Value = serde_json::from_str(given)
            .map_err(|error| super::invalid_params(format!("--settings: {error}")))?;
        settings = Some(parsed);
    }
    Ok((settings.unwrap_or_else(|| Value::Object(Map::new())), rest))
}

/// `settings` with each of `allow` in its `permissions.allow` list (added after the caller's own, once).
fn with_allowed(mut settings: Value, allow: &[String]) -> Result<Value, WireError> {
    let not = |what: &str| super::invalid_params(format!("--settings: {what}"));
    let list = settings
        .as_object_mut()
        .ok_or_else(|| not("not a JSON object"))?
        .entry("permissions")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or_else(|| not("permissions is not an object"))?
        .entry("allow")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| not("permissions.allow is not a list"))?;
    for entry in allow {
        let entry = Value::String(entry.clone());
        if !list.contains(&entry) {
            list.push(entry);
        }
    }
    Ok(settings)
}

/// The first executable file called `program` in a folder of atmd's `PATH`.
fn on_path(program: &str) -> Option<PathBuf> {
    let executable = |file: &PathBuf| {
        fs::metadata(file)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(program))
        .find(executable)
}
