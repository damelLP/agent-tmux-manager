//! Start an agent and register it once the launcher reports its identity.

use super::{
    available_harness, harness_kind, internal,
    isolation::{self, Job, Ready},
    route, seat, stop, watch, Caller, Claim, Daemon,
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
use atm_core::paths::Paths;
use atm_core::registry::{Record, Starter};
use atm_core::seat::{ResolvedMcp, ResolvedSkill, SeatConfig, SkillSource};
use atm_protocol::{code, StartParams, StartResult, WireError};
use atm_sandbox::{HarnessKind, SandboxConfig, SandboxError, SeatMounts};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

/// Give explicit starts a short chance to catch a failed initialization after exec.
const EARLY_EXIT: Duration = Duration::from_secs(2);

/// A background start can fail with diagnostics that are only safe for the owner or daemon log.
pub(super) const BACKGROUND_START_REFUSAL: &str = "ask the owner to check the atmd log";

#[derive(Clone, Copy)]
enum Startup<'a> {
    Explicit,
    Background,
    Rollover(&'a Record, &'a Path),
}

impl<'a> Startup<'a> {
    fn replacement(self) -> Option<(&'a Record, &'a Path)> {
        match self {
            Self::Rollover(record, login) => Some((record, login)),
            _ => None,
        }
    }
}

/// A seat being started: its name, and the skills and MCPs its `seat.toml` resolved to.
struct Seat {
    name: SeatName,
    skills: Vec<ResolvedSkill>,
    mcps: Vec<ResolvedMcp>,
}

/// Start on behalf of the authenticated caller. Agent starts are bounded by their record.
pub fn start(d: &Arc<Daemon>, caller: &Caller, p: StartParams) -> Result<StartResult, WireError> {
    start_while(
        d,
        caller.authorize_start(&p.args)?,
        p,
        &|| true,
        Startup::Explicit,
    )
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
    start_while(d, manager, p, still, Startup::Background)
}

fn start_while(
    d: &Arc<Daemon>,
    manager: Option<&Record>,
    p: StartParams,
    still: &dyn Fn() -> bool,
    startup: Startup<'_>,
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
    let explicit_harness = p.harness.as_deref().map(available_harness).transpose()?;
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
    launch_claimed(d, id, manager, p, seat, startup)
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
    launch_claimed(
        d,
        source.id.clone(),
        None,
        p,
        Some(seat),
        Startup::Background,
    )
    .map(drop)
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
        Startup::Rollover(source, target),
    )
    .map(drop)
}

fn launch_claimed(
    d: &Arc<Daemon>,
    id: AgentId,
    manager: Option<&Record>,
    mut p: StartParams,
    seat: Option<Seat>,
    startup: Startup<'_>,
) -> Result<StartResult, WireError> {
    let replacement = startup.replacement();
    validate_model_effort(p.model.as_deref(), p.effort.as_deref())?;
    let harness = available_harness(p.harness.as_deref().unwrap_or("claude"))?;
    let seat_name = seat.as_ref().map(|seat| &seat.name);
    if !p.dir.is_absolute() || !p.dir.is_dir() {
        let detail = format!("no such folder: {}", p.dir.display());
        return Err(match manager.and(seat_name) {
            Some(name) => {
                seat::logged_refusal(name, detail, "the seat's working folder is not available")
            }
            None => super::invalid_params(detail),
        });
    }
    if !d.config().isolation.confines() && manager.is_some_and(|record| !record.unboxed) {
        return Err(super::refused(
            "a boxed agent cannot start an unboxed agent",
        ));
    }
    // Before anything is written: a refused seat start leaves no trace.
    if d.config().isolation.confines() && seat.is_some() {
        seat::refuse_personal(&p.sandbox)?;
    }
    p.harness = Some(harness.id().into());
    // Shared by ordinary starts, scheduled starts and rollover replacements. Validate before
    // modifying the previous run's files or starting a process.
    let soul = if let Some(name) = seat_name {
        SeatStore::new(d.config().paths.clone())
            .load_soul(name)
            .map_err(|err| seat::request_store_error(name, manager, err))?
    } else {
        None
    };
    let soul_delivery = soul
        .as_deref()
        .and_then(|text| harness::soul_delivery(harness, text));
    // A direct launch has no mount capability. Don't resolve logins, build overlays, or add the flags
    // that depend on them, regardless of which adapter supplies the command.
    let box_config = d
        .config()
        .isolation
        .confines()
        .then(|| select_box_logins(d, manager, &mut p, seat.as_ref(), harness, replacement))
        .transpose()?;
    let paths = &d.config().paths;
    let runtime_dir = paths.seat_runtime(&id);
    let discard = || discard(d, &id, replacement.map(|(old, _)| old));
    let clear_on_error = |_: &WireError| {
        let _ = discard();
    };
    let settings = prepare_seat_settings(
        d,
        &p,
        seat.as_ref(),
        harness,
        &runtime_dir,
        box_config.as_ref(),
    )
    .inspect_err(clear_on_error)?;
    if let Some(SoulDelivery::Brief(text)) = &soul_delivery {
        let saved = if matches!(settings, SeatSettings::Mounted(_)) {
            seat_runtime::save_fallback_soul(&runtime_dir, text)
                .map_err(|e| format!("cannot save fallback soul: {e}"))
        } else {
            seat_runtime::prepare_soul_only(&runtime_dir, text)
        };
        saved.map_err(super::refused).inspect_err(clear_on_error)?;
    }
    let (seat_args, allow) = match &settings {
        SeatSettings::Mounted(runtime) => (&runtime.extra_args[..], &runtime.settings_allow[..]),
        SeatSettings::Bare(args) => (&args[..], &[][..]),
        SeatSettings::Owner => (&[][..], &[][..]),
    };
    let mut args = harness::launch_args(
        harness,
        &d.config().atm_exe,
        &paths.run(),
        seat_args,
        allow,
        &p.args,
    )
    .map_err(super::invalid_params)
    .inspect_err(clear_on_error)?;
    if let Some(SoulDelivery::Args(soul)) = soul_delivery {
        args.splice(..0, soul);
    }
    let argv = harness::argv(harness, p.model.as_deref(), p.effort.as_deref(), &args);
    let mounts = box_config
        .map(
            |BoxConfig {
                 kind,
                 config,
                 logins,
             }| {
                let name = argv.first().map(String::as_str).unwrap_or_default();
                let executable = on_path(name)
                    .ok_or_else(|| super::refused(format!("{name} is not on atmd's PATH")))?;
                let seat = match (&seat, &settings) {
                    (Some(seat), SeatSettings::Mounted(runtime)) => {
                        Some(seat_mounts(d, seat, runtime)?)
                    }
                    // The masks alone: nothing from the state folder.
                    (_, SeatSettings::Bare(_)) => Some(SeatMounts {
                        mask_harness_personal: true,
                        ..SeatMounts::default()
                    }),
                    _ => None,
                };
                Ok(isolation::Mounts {
                    kind,
                    executable,
                    config,
                    logins,
                    seat,
                })
            },
        )
        .transpose()
        .inspect_err(clear_on_error)?;
    if let Some(name) = seat_name.filter(|_| mounts.is_none()) {
        ensure_seat_files(d, name).inspect_err(clear_on_error)?;
    }
    let job = Job::Agent(isolation::Agent {
        id: &id,
        seat: seat_name,
        dir: &p.dir,
        wrapper: &p.wrapper,
        argv,
        manage: p.manage,
        mounts,
        manager,
        replacement,
    });
    let prepared = d
        .config()
        .isolation
        .prepare(d, job)
        .inspect_err(clear_on_error)?;
    launch_prepared(d, id, manager, p, seat, startup, prepared)
}

struct BoxConfig {
    kind: HarnessKind,
    config: SandboxConfig,
    logins: Option<Vec<PathBuf>>,
}

fn select_box_logins(
    d: &Daemon,
    manager: Option<&Record>,
    p: &mut StartParams,
    seat: Option<&Seat>,
    harness: Harness,
    replacement: Option<(&Record, &Path)>,
) -> Result<BoxConfig, WireError> {
    if let (Some(manager), Some(seat)) = (manager, seat) {
        let asked = SeatConfig {
            harness: Some(harness.id().into()),
            dir: Some(p.dir.clone()),
            mcps: seat.mcps.iter().map(|mcp| mcp.name.clone()).collect(),
            manage: p.manage,
            sandbox: p.sandbox.clone(),
            ..SeatConfig::default()
        };
        seat::check_seat_escalation(d, manager, &seat.name, &asked, &seat.mcps)?;
    }
    let agent_seat = manager.and(seat.map(|seat| &seat.name));
    let login_error = |err| seat::request_sandbox_error(agent_seat, err);
    let home = &d.config().host_home;
    let paths = &d.config().paths;
    let kind = harness_kind(harness);
    let list = match replacement {
        Some((old, _)) => old.grants.logins.clone(),
        None => {
            inherit_login(manager, kind, &mut p.sandbox, home, paths).map_err(login_error)?;
            atm_sandbox::login_list(&p.sandbox, home, paths).map_err(login_error)?
        }
    };
    if let Some(manager) = manager {
        let custom = p
            .sandbox
            .auth_dir
            .as_deref()
            .map(|path| atm_sandbox::check_login_dir(path, home, paths))
            .transpose()
            .map_err(login_error)?;
        atm_sandbox::check_login_grants(
            &manager.grants,
            Some(kind),
            custom.iter().chain(list.iter().flatten()),
        )
        .map_err(login_error)?;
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
                Some(atm_sandbox::check_login_dir(path, home, paths).map_err(login_error)?)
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

    Ok(BoxConfig {
        kind,
        config: mount,
        logins: list,
    })
}

enum SeatSettings {
    Mounted(PreparedSeatRuntime),
    Bare(Vec<String>),
    Owner,
}

fn prepare_seat_settings(
    d: &Daemon,
    p: &StartParams,
    seat: Option<&Seat>,
    harness: Harness,
    runtime_dir: &Path,
    box_config: Option<&BoxConfig>,
) -> Result<SeatSettings, WireError> {
    let Some(box_config) = box_config else {
        return Ok(SeatSettings::Owner);
    };
    let home = &d.config().host_home;
    let auth_dir = box_config.config.auth_dir.as_deref();
    if let Some(seat) = seat {
        let runtime = seat_runtime::prepare_runtime(
            runtime_dir,
            home,
            auth_dir,
            harness,
            &seat.skills,
            &seat.mcps,
        )
        .map_err(super::refused)?;
        return Ok(SeatSettings::Mounted(runtime));
    }
    // A boxed throwaway gets the empty seat flags unless the owner opted into personal setup.
    let bare = (!p.sandbox.personal)
        .then(|| seat_runtime::bare_args(home, auth_dir, harness))
        .transpose()
        .map_err(super::refused)?;
    Ok(bare.map_or(SeatSettings::Owner, SeatSettings::Bare))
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
    startup: Startup<'_>,
    prepared: Ready,
) -> Result<StartResult, WireError> {
    let replacement = startup.replacement().map(|(old, _)| old);
    let paths = &d.config().paths;
    let folder = paths.agent(&id);
    let discard = || discard(d, &id, replacement);
    // The run records what it was built for, not what the daemon would say if asked again.
    let unboxed = !prepared.isolation.confines();
    let atm_core_home = unboxed
        .then(|| paths.root.canonicalize())
        .transpose()
        .map_err(internal)?;
    keep_output(&paths.output(&id)).map_err(|error| {
        let _ = discard();
        internal(error)
    })?;

    let _ = fs::remove_file(paths.lock_kill(&id));
    let _ = fs::remove_file(paths.lock_watch_running(&id));
    let _ = fs::remove_file(paths.lock_watch_killed(&id));
    let boxed = prepared.boxed();
    let watch_locks = prepared.watch_locks;
    let bwrap_mount_sync = boxed && !watch_locks.is_empty();
    let lock_kill_report = (!watch_locks.is_empty()).then(|| paths.lock_kill(&id));
    let lock_watch_markers = (!watch_locks.is_empty()).then(|| launcher::LockWatchMarkers {
        running: paths.lock_watch_running(&id),
        killed: paths.lock_watch_killed(&id),
    });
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
        watch_locks,
        bwrap_mount_sync,
        lock_kill_report,
        lock_watch_markers,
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

    let wait = match startup {
        Startup::Explicit => EARLY_EXIT,
        _ => SETTLE,
    };
    let settled = || match Held::open(launcher)? {
        Some(held) => held.exited(wait).map(|exited| !exited),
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
        let mut reason = format!(
            "{id} exited at once; its output is in {}",
            record.output.display()
        );
        // Background start failures can become schedule notices. Keep raw diagnostics out of those.
        if matches!(startup, Startup::Explicit) {
            let _ = append_output_tail(&record.output, &mut reason);
        }
        return Err(WireError::new(code::REFUSED, reason));
    }

    if unboxed {
        eprintln!("atmd: {id}: mount-dependent login selection, rollover, and seat skill/MCP injection skipped (sandbox = none)");
    }
    route::attach(d, &record, true);
    watch::watch(d, &record);
    Ok(StartResult {
        id: id.to_string(),
        pid: agent.pid,
        unboxed,
    })
}

/// Show a bounded, inert excerpt; a missing log must not obscure why the start failed.
fn append_output_tail(path: &Path, reason: &mut String) -> io::Result<()> {
    const TAIL_BYTES: u64 = 4096;
    const TAIL_LINES: usize = 6;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Ok(());
    }
    file.seek(SeekFrom::Start(meta.len().saturating_sub(TAIL_BYTES)))?;
    let mut bytes = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<_> = text.lines().rev().take(TAIL_LINES).collect();
    if !lines.is_empty() {
        reason.push_str("\nLast output:");
        for line in lines.into_iter().rev() {
            reason.push_str("\n  ");
            reason.extend(line.escape_debug());
        }
    }
    Ok(())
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
        // Starting a saved seat does not create a name. Keep old seats usable.
        if !seat {
            super::check_new_agent_name(&id)?;
        }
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
        if super::check_new_agent_name(&id).is_err() {
            continue;
        }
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
        let cfg = store
            .load_config(name)
            .map_err(|err| seat::request_store_error(name, manager, err))?;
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
    available_harness(
        p.harness
            .as_deref()
            .or(cfg.harness.as_deref())
            .unwrap_or("claude"),
    )?;
    let (skills, mcps) = if !d.config().isolation.confines() {
        (Vec::new(), Vec::new())
    } else {
        let store_error = |err| seat::request_store_error(name, manager, err);
        let skills = store.resolve_skills(name, &cfg).map_err(store_error)?;
        let mcps = store.resolve_mcps(name, &cfg).map_err(store_error)?;
        seat::refuse_personal(&cfg.sandbox)?;
        if let Some(manager) = manager {
            seat::check_seat_escalation(d, manager, name, &cfg, &mcps)?;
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
    paths: &Paths,
) -> Result<(), SandboxError> {
    if let Some(parent) = manager
        .filter(|p| p.grants.harness == Some(kind))
        .and_then(|p| p.grants.logins.as_ref())
    {
        if cfg.logins.is_none() {
            cfg.logins = Some(match cfg.auth_dir.take() {
                Some(p) => vec![atm_sandbox::check_login_dir(&p, home, paths)?],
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
