//! Fixed reserved tmux operations. The owner actor supplies the checked fence.
//! Framing/focus/process formats verified on private tmux 3.6 and 3.8. The v1
//! captures remain in fixtures/tmux_3.8_reserved_observations.json; current v2
//! frames and real clients are in fixtures/tmux_{3.6,3.8}_reserved_v2.json.
//! Captured: tmux 3.6 and 3.8, 2026-11-14, private PTY focus/shell probes.
//! Neither version exposes a foreground PID: the v2 PID slot is deliberately empty,
//! never substituted with pane_pid (the root may be a shell wrapper).
//! Compound frames: tmux 3.8 and 3.6a (package 3.6a-2ubuntu0.2, reports 3.6),
//! 2026-11-16, sealed PTY renderer synchronized by wait-for; see compound fixtures.
use super::{
    state::{Fence, State},
    CaptureFormat, ExpectedTag, PaneCapture, PaneId, PaneInspection, PaneKey, ReservationError,
    ReservationKind,
};
use crate::control::{ControlError, SpawnContext};
use atm_org::AgentId;
use atm_tmux::{PaneDirection, PaneInfo, TmuxClient, TmuxError};
use std::{future::Future, pin::Pin};
use tokio::time::Instant;

pub(super) const FORMAT: &str = "ATM-PANE-v2\t#{pane_id}\t#{session_name}\t#{window_index}\t#{pane_pid}\t#{pane_width}\t#{pane_height}\t#{pane_active}\t#{pane_dead}\t#{pane_in_mode}\t#{bracket_paste_flag}\t#{cursor_x}\t#{cursor_y}\t\t#{?#{m/r:[[:cntrl:]],#{pane_current_command}},,#{pane_current_command}}\t#{pane_synchronized}\t#{pane_input_off}";
// tmux 3.6 prints argv[0] raw. Suppress control-bearing names inside tmux,
// before they can escape the tab/newline record. Mutations omit this field.
pub(super) const COMMAND: &str =
    "#{?#{m/r:[[:cntrl:]],#{pane_current_command}},,#{pane_current_command}}";
pub(super) const CLIENTS: &str = "#{client_flags}\t#{pane_id}";
pub(super) const CLIENTS_MARKER: &str = "ATM-CLIENTS-v1";
const END: &str = "ATM-END\t#{pane_id}";
pub(super) const CAPTURE_MARKER: &str = "ATM-CAPTURE-v1";
pub(super) const TAG_MARKER: &str = "ATM-TAG-v1";
pub(super) const TAG_END: &str = "ATM-TAG-END-v1";
pub(in crate::control) type Guard = Box<dyn FnOnce(&PaneCapture) -> bool + Send>;
pub(crate) type InputProof = Pin<Box<dyn Future<Output = bool> + Send>>;
pub(crate) type KillProof = (InputProof, Box<dyn FnOnce() -> bool + Send>);
pub(crate) enum Input {
    Key(PaneKey),
    LiteralKey(char),
    Paste(String),
}
pub(in crate::control) enum Action {
    Inspect(PaneId),
    Capture(PaneId, CaptureFormat),
    Tag(PaneId, ExpectedTag),
    Untag(PaneId, AgentId),
    Input {
        pane: PaneId,
        expected: AgentId,
        input: Input,
        guard: Option<(CaptureFormat, Guard, Option<InputProof>)>,
    },
    Split(SpawnContext, PaneDirection, String),
    Kill(
        PaneId,
        AgentId,
        serde_json::Value,
        chrono::DateTime<chrono::Utc>,
        Option<KillProof>,
    ),
}
pub(in crate::control) enum Output {
    Inspection(Option<PaneInspection>),
    Capture(PaneCapture),
    Pane(PaneId),
    Audit(std::sync::Arc<super::kill_audit::KillAudit>),
    Done,
}
impl Action {
    pub(super) fn audit(&self) -> Option<(atm_org::OrgCommand, chrono::DateTime<chrono::Utc>)> {
        match self {
            Self::Kill(pane, _, action, now, _) => Some((
                atm_org::OrgCommand::ControlKilled(atm_org::ControlAudit {
                    pane: pane.to_string(),
                    action: action.clone(),
                }),
                *now,
            )),
            _ => None,
        }
    }

    fn owned_pane(&self) -> Option<&PaneId> {
        match self {
            Self::Inspect(_) | Self::Split(..) => None,
            Self::Capture(p, _) | Self::Tag(p, _) | Self::Untag(p, _) | Self::Kill(p, ..) => {
                Some(p)
            }
            Self::Input { pane, .. } => Some(pane),
        }
    }
    fn expected(&self) -> Option<&AgentId> {
        match self {
            Self::Tag(_, ExpectedTag::Agent(agent))
            | Self::Untag(_, agent)
            | Self::Kill(_, agent, ..) => Some(agent),
            Self::Input { expected, .. } => Some(expected),
            _ => None,
        }
    }
    fn allowed(&self, kind: ReservationKind) -> bool {
        use ReservationKind::*;
        match self {
            Self::Inspect(_) | Self::Capture(..) => true,
            Self::Tag(..) => matches!(kind, Up | Adopt | Respawn),
            Self::Untag(..) | Self::Kill(..) => matches!(kind, Down | Respawn),
            Self::Input { guard, .. } => {
                matches!(kind, Up | Respawn | Clear | Delivery)
                    || (kind == Model && guard.is_some())
            }
            Self::Split(..) => matches!(kind, Up | Respawn),
        }
    }
}
fn invalid(reason: &str) -> ReservationError {
    ReservationError::InvalidRequest {
        reason: reason.into(),
    }
}
fn observation(pane: &PaneId, reason: &str) -> ReservationError {
    ReservationError::InvalidObservation {
        pane: pane.clone(),
        reason: reason.into(),
    }
}
fn tmux(pane: &PaneId, step: &str, source: TmuxError) -> ReservationError {
    ControlError::Tmux {
        context: format!("Failed to {step} for pane {pane}"),
        source,
    }
    .into()
}

pub(super) async fn execute(
    client: &dyn TmuxClient,
    state: &mut State,
    fence: &Fence,
    action: Action,
    now: Instant,
) -> Result<Output, ReservationError> {
    state.check(fence, action.owned_pane(), now)?;
    let (agent, kind) = state.owner(fence)?;
    if !action.allowed(kind) {
        return Err(invalid(
            "operation is not permitted by this reservation kind",
        ));
    }
    if action.expected().is_some_and(|expected| expected != &agent) {
        return Err(invalid("expected agent must equal the reservation agent"));
    }
    match action {
        Action::Inspect(pane) => Ok(Output::Inspection(inspect(client, &pane).await?)),
        Action::Capture(pane, format) => Ok(Output::Capture(capture(client, &pane, format).await?)),
        Action::Split(context, direction, size) => {
            state.can_split(fence)?;
            let pane = PaneId::parse(
                crate::control::split_spawn(client, &context, direction, &size).await?,
            )?;
            // No actor operation can interleave between creation and claiming.
            // A collision is uncertain ownership, never permission to kill it.
            state.claim(fence, pane.clone())?;
            Ok(Output::Pane(pane))
        }
        Action::Tag(pane, expected) => {
            if expected == ExpectedTag::Absent
                && kind != ReservationKind::Adopt
                && !state.created(fence, &pane)?
            {
                return Err(invalid(
                    "Absent is only permitted for adoption or this job's new pane",
                ));
            }
            check_tag(&pane, &expected, &present(client, &pane).await?)?;
            client
                .raw_command(
                    "set-option",
                    &["-p", "-t", pane.as_str(), "@atm-agent", &agent.to_string()],
                )
                .await
                .map_err(|source| tmux(&pane, "set local tag", source))?;
            Ok(Output::Done)
        }
        Action::Untag(pane, expected) => {
            check_tag(
                &pane,
                &ExpectedTag::Agent(expected),
                &present(client, &pane).await?,
            )?;
            client
                .raw_command(
                    "set-option",
                    &["-p", "-u", "-t", pane.as_str(), "@atm-agent"],
                )
                .await
                .map_err(|source| tmux(&pane, "remove local tag", source))?;
            Ok(Output::Done)
        }
        Action::Kill(pane, expected, _, _, proof) => {
            let check = if let Some((memory, check)) = proof {
                if !memory.await {
                    return Err(ReservationError::ScreenChanged { pane });
                }
                Some(check)
            } else {
                None
            };
            check_tag(
                &pane,
                &ExpectedTag::Agent(expected),
                &present(client, &pane).await?,
            )?;
            // Registry evidence can arrive during either the file or tag read.
            if check.is_some_and(|check| !check()) {
                return Err(ReservationError::ScreenChanged { pane });
            }
            client
                .kill_pane(pane.as_str())
                .await
                .map_err(|source| tmux(&pane, "kill", source))?;
            Ok(Output::Done)
        }
        Action::Input {
            pane,
            expected,
            input,
            guard,
        } => {
            let expected = ExpectedTag::Agent(expected);
            if let Some((format, check, proof)) = guard {
                let mut fresh = capture(client, &pane, format).await?;
                if let Some(proof) = proof {
                    check_tag(&pane, &expected, &fresh.inspection)?;
                    if !proof.await {
                        return Err(ReservationError::ScreenChanged { pane });
                    }
                    // File evidence can take time. Don't send against screen
                    // or focus evidence from before it, even in this actor turn.
                    fresh = capture(client, &pane, format).await?;
                }
                check_tag(&pane, &expected, &fresh.inspection)?;
                check_input(&pane, &fresh.inspection, &input)?;
                // A consumer predicate is required to be pure and quick. Treat a
                // violated contract (panic) as rejection, not loss of the actor.
                let approved =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(&fresh)))
                        .unwrap_or(false);
                if !approved {
                    return Err(ReservationError::ScreenChanged { pane });
                }
            } else {
                let fresh = present(client, &pane).await?;
                check_tag(&pane, &expected, &fresh)?;
                check_input(&pane, &fresh, &input)?;
            }
            match input {
                Input::Key(key) => {
                    client
                        .send_keys(
                            pane.as_str(),
                            match key {
                                PaneKey::Enter => "Enter",
                                PaneKey::Escape => "Escape",
                                PaneKey::Up => "Up",
                                PaneKey::Down => "Down",
                                PaneKey::CtrlU => "C-u",
                            },
                        )
                        .await
                }
                Input::LiteralKey(key) => {
                    // On tmux 3.8, a bare ';' returns success but delivers nothing,
                    // even after --; '\;' delivers ';'. Keep the escape to avoid
                    // reporting a key sent when none arrived (private raw-byte probe).
                    let encoded = if key == ';' {
                        "\\;".into()
                    } else {
                        key.to_string()
                    };
                    client
                        .raw_command("send-keys", &["-l", "-t", pane.as_str(), "--", &encoded])
                        .await
                        .map(|_| ())
                }
                Input::Paste(text) => client.paste_text(pane.as_str(), &text).await,
            }
            .map_err(|source| tmux(&pane, "send reserved input", source))?;
            Ok(Output::Done)
        }
    }
}
fn check_input(
    pane: &PaneId,
    inspection: &PaneInspection,
    input: &Input,
) -> Result<(), ReservationError> {
    let text = match input {
        Input::Paste(text) => Some(text.as_str()),
        Input::Key(_) | Input::LiteralKey(_) => None,
    };
    if text.is_some_and(crate::control::send::unsafe_paste) {
        return Err(ReservationError::UnsafePaste { pane: pane.clone() });
    }
    let reason = crate::control::send::input_refusal(
        inspection.in_mode,
        inspection.dead,
        inspection.bracketed_paste,
        text,
        inspection.synchronized,
        inspection.input_off,
    );
    match reason {
        Some(reason) => Err(ReservationError::PaneInputRefused {
            pane: pane.clone(),
            reason,
        }),
        None => Ok(()),
    }
}

fn check_tag(
    pane: &PaneId,
    expected: &ExpectedTag,
    inspection: &PaneInspection,
) -> Result<(), ReservationError> {
    let wanted = match expected {
        ExpectedTag::Absent => None,
        ExpectedTag::Agent(agent) => Some(agent.to_string()),
    };
    if inspection.local_agent_tag == wanted {
        Ok(())
    } else {
        Err(ReservationError::TagMismatch {
            pane: pane.clone(),
            expected: expected.clone(),
            actual: inspection.local_agent_tag.clone(),
        })
    }
}
async fn metadata(
    client: &dyn TmuxClient,
    pane: &PaneId,
    process: bool,
) -> Result<Option<PaneInspection>, ReservationError> {
    let filter = format!("#{{==:#{{pane_id}},{pane}}}");
    let format = if process {
        FORMAT.to_owned()
    } else {
        FORMAT.replace(COMMAND, "")
    };
    let output = client
        .raw_command("list-panes", &["-a", "-f", &filter, "-F", &format])
        .await
        .map_err(|source| tmux(pane, "read pane metadata", source))?;
    if output.is_empty() {
        Ok(None)
    } else {
        decode_metadata(pane, &output).map(Some)
    }
}
async fn tag(client: &dyn TmuxClient, pane: &PaneId) -> Result<Option<String>, ReservationError> {
    let output = client
        .raw_command(
            "show-options",
            &["-p", "-q", "-v", "-t", pane.as_str(), "@atm-agent"],
        )
        .await
        .map_err(|source| tmux(pane, "read local tag", source))?;
    decode_local_tag(pane, &output)
}
fn decode_local_tag(pane: &PaneId, output: &str) -> Result<Option<String>, ReservationError> {
    if output.is_empty() {
        return Ok(None);
    }
    output
        .strip_suffix('\n')
        .map(|s| Some(s.to_owned()))
        .ok_or_else(|| observation(pane, "unterminated local tag"))
}
pub(in crate::control) async fn inspect(
    client: &dyn TmuxClient,
    pane: &PaneId,
) -> Result<Option<PaneInspection>, ReservationError> {
    inspect_with_process(client, pane, true).await
}
async fn inspect_with_process(
    client: &dyn TmuxClient,
    pane: &PaneId,
    process: bool,
) -> Result<Option<PaneInspection>, ReservationError> {
    let Some(mut inspection) = metadata(client, pane, process).await? else {
        return Ok(None);
    };
    inspection.local_agent_tag = tag(client, pane).await?;
    Ok(Some(inspection))
}
async fn present(
    client: &dyn TmuxClient,
    pane: &PaneId,
) -> Result<PaneInspection, ReservationError> {
    inspect_with_process(client, pane, false)
        .await?
        .ok_or_else(|| ReservationError::PaneGone { pane: pane.clone() })
}
pub(in crate::control) async fn capture(
    client: &dyn TmuxClient,
    pane: &PaneId,
    format: CaptureFormat,
) -> Result<PaneCapture, ReservationError> {
    let filter = format!("#{{==:#{{pane_id}},{pane}}}");
    let metadata_format = FORMAT.replace(COMMAND, "");
    let mut args = vec![
        "-a",
        "-f",
        &filter,
        "-F",
        &metadata_format,
        ";",
        "display-message",
        "-p",
        CAPTURE_MARKER,
        ";",
        "display-message",
        "-p",
        "-t",
        pane.as_str(),
        FORMAT,
        ";",
        "capture-pane",
        "-p",
        "-N",
    ];
    if format == CaptureFormat::Ansi {
        args.push("-e");
    }
    args.extend([
        "-t",
        pane.as_str(),
        ";",
        "display-message",
        "-p",
        "-t",
        pane.as_str(),
        CLIENTS_MARKER,
        ";",
        "list-clients",
        "-F",
        CLIENTS,
        ";",
        "display-message",
        "-p",
        "-t",
        pane.as_str(),
        END,
        ";",
        "display-message",
        "-p",
        TAG_MARKER,
        ";",
        "show-options",
        "-p",
        "-q",
        "-v",
        "-t",
        pane.as_str(),
        "@atm-agent",
        ";",
        "display-message",
        "-p",
        TAG_END,
    ]);
    let output = match client.raw_command("list-panes", &args).await {
        Ok(output) => output,
        Err(source) => {
            // A failed command list may lose its stdout. Diagnose positive
            // absence only; never decode partial output or retry the capture.
            metadata(client, pane, false)
                .await?
                .ok_or_else(|| ReservationError::PaneGone { pane: pane.clone() })?;
            return Err(tmux(pane, "capture viewport", source));
        }
    };
    decode_compound_capture(pane, &output, format)
}

fn decode_compound_capture(
    pane: &PaneId,
    output: &str,
    format: CaptureFormat,
) -> Result<PaneCapture, ReservationError> {
    let fail = || observation(pane, "malformed compound capture");
    let (presence, frame) = output
        .split_once(&format!("{CAPTURE_MARKER}\n"))
        .ok_or_else(fail)?;
    if presence.is_empty() {
        return Err(fail());
    }
    decode_metadata(pane, presence)?;
    let (header, _) = frame.split_once('\n').ok_or_else(fail)?;
    let inspection = decode_metadata(pane, &format!("{header}\n"))?;
    // Skip the header and the entire viewport before recognizing trailers:
    // terminal text may contain every marker, including the pane's end marker.
    let viewport_end: usize = frame
        .split_inclusive('\n')
        .take(usize::from(inspection.pane.height) + 1)
        .map(str::len)
        .sum();
    let trailer = frame.get(viewport_end..).ok_or_else(fail)?;
    let tag_marker = format!("{TAG_MARKER}\n");
    let end = format!("ATM-END\t{pane}\n{tag_marker}");
    let (_, tag) = trailer.split_once(&end).ok_or_else(fail)?;
    let framed = frame
        .strip_suffix(tag)
        .and_then(|s| s.strip_suffix(&tag_marker))
        .ok_or_else(fail)?;
    let mut capture = decode_capture(pane, framed, format)?;
    let tag = tag.strip_suffix(&format!("{TAG_END}\n")).ok_or_else(fail)?;
    capture.inspection.local_agent_tag = decode_local_tag(pane, tag)?;
    Ok(capture)
}

fn decode_metadata(pane: &PaneId, output: &str) -> Result<PaneInspection, ReservationError> {
    let fail = || observation(pane, "malformed pane metadata");
    let mut lines = output.strip_suffix('\n').ok_or_else(fail)?.split('\n');
    let first = decode_metadata_line(pane, lines.next().ok_or_else(fail)?)?;
    for line in lines {
        let mut next = decode_metadata_line(pane, line)?;
        // Linked/grouped windows list the same pane once per session. Preserve
        // the first location, but require every pane-level observation to agree.
        next.pane.session_name.clone_from(&first.pane.session_name);
        next.pane.window_index = first.pane.window_index;
        if next != first {
            return Err(fail());
        }
    }
    Ok(first)
}
fn decode_metadata_line(pane: &PaneId, line: &str) -> Result<PaneInspection, ReservationError> {
    let fail = || observation(pane, "malformed pane metadata");
    if line.contains(['\r', '\0']) {
        return Err(fail());
    }
    let mut fields = line.split('\t');
    let extended = match fields.next() {
        Some("ATM-PANE-v1") => false,
        Some("ATM-PANE-v2") => true,
        _ => return Err(fail()),
    };
    if fields.next() != Some(pane.as_str()) {
        return Err(fail());
    }
    let session_name = fields
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(fail)?
        .to_owned();
    let window_index = fields
        .next()
        .ok_or_else(fail)?
        .parse()
        .map_err(|_| fail())?;
    let pid = fields.next().ok_or_else(fail)?;
    let pane_pid = if extended && pid.is_empty() {
        0
    } else {
        pid.parse().map_err(|_| fail())?
    };
    let width: u16 = fields
        .next()
        .ok_or_else(fail)?
        .parse()
        .map_err(|_| fail())?;
    let height: u16 = fields
        .next()
        .ok_or_else(fail)?
        .parse()
        .map_err(|_| fail())?;
    let boolean = |s: Option<&str>| match s {
        Some("0") => Ok(false),
        Some("1") => Ok(true),
        _ => Err(fail()),
    };
    let is_active = boolean(fields.next())?;
    let dead = boolean(fields.next())?;
    let in_mode = fields
        .next()
        .ok_or_else(fail)?
        .parse::<u32>()
        .map_err(|_| fail())?
        != 0;
    let bracketed_paste = match fields.next() {
        Some("") => None,
        value => Some(boolean(value)?),
    };
    let cursor_column: u32 = fields
        .next()
        .ok_or_else(fail)?
        .parse()
        .map_err(|_| fail())?;
    let cursor_row: u32 = fields
        .next()
        .ok_or_else(fail)?
        .parse()
        .map_err(|_| fail())?;
    let (foreground_pid, foreground_command) = if extended {
        let pid = fields.next().ok_or_else(fail)?;
        let command = fields.next().ok_or_else(fail)?;
        (
            pid.parse::<u32>().ok().filter(|pid| *pid > 0),
            (!command.is_empty()).then(|| command.to_owned()),
        )
    } else {
        (None, None)
    };
    let (synchronized, input_off) = if let Some(flag) = fields.next() {
        (boolean(Some(flag))?, boolean(fields.next())?)
    } else {
        (false, false) // Historical fixtures predate these formats.
    };
    if fields.next().is_some()
        || width == 0
        || height == 0
        || cursor_column > u32::from(width)
        || cursor_row >= u32::from(height)
    {
        return Err(fail());
    }
    let mut inspection = PaneInspection::new(
        PaneInfo {
            pane_id: pane.to_string(),
            session_name,
            window_index,
            pane_pid,
            width,
            height,
            is_active,
        },
        None,
        dead,
        in_mode,
        bracketed_paste,
        cursor_column,
        cursor_row,
    )
    .with_foreground_process(foreground_pid, foreground_command);
    inspection.synchronized = synchronized;
    inspection.input_off = input_off;
    Ok(inspection)
}
fn decode_capture(
    pane: &PaneId,
    output: &str,
    format: CaptureFormat,
) -> Result<PaneCapture, ReservationError> {
    let (metadata, rest) = output
        .split_once('\n')
        .ok_or_else(|| observation(pane, "missing frame metadata"))?;
    let inspection = decode_metadata(pane, &format!("{metadata}\n"))?;
    let end = format!("ATM-END\t{pane}\n");
    let rest = rest
        .strip_suffix(&end)
        .ok_or_else(|| observation(pane, "missing frame end marker"))?;
    let text_len = rest
        .split_inclusive('\n')
        .take(usize::from(inspection.pane.height))
        .map(str::len)
        .sum();
    let text = rest
        .get(..text_len)
        .ok_or_else(|| observation(pane, "incomplete viewport"))?;
    let trailer = rest
        .get(text_len..)
        .ok_or_else(|| observation(pane, "missing clients"))?;
    let focused = if trailer.is_empty() && metadata.starts_with("ATM-PANE-v1\t") {
        // Historical captures have no client section. Current frames must keep
        // its marker, or a truncated viewport could consume it as its last row.
        None
    } else {
        let clients = trailer
            .strip_prefix("ATM-CLIENTS-v1\n")
            .ok_or_else(|| observation(pane, "invalid frame trailer"))?;
        decode_focus(pane, clients)
    };
    if !text.ends_with('\n')
        || text.split_terminator('\n').count() != usize::from(inspection.pane.height)
        || text.contains('\0')
    {
        return Err(observation(pane, "incomplete viewport"));
    }
    Ok(PaneCapture::new(text.into(), inspection, format).with_focus(focused))
}

fn decode_focus(pane: &PaneId, output: &str) -> Option<bool> {
    if output.is_empty() {
        return Some(false);
    }
    let lines = output.strip_suffix('\n')?;
    let mut focused = false;
    for line in lines.split('\n') {
        let (flags, target) = line.split_once('\t')?;
        let target = PaneId::parse(target).ok()?;
        let mut client_focused = false;
        for flag in flags.split(',') {
            let (name, value) = flag
                .split_once('=')
                .map_or((flag, None), |(name, value)| (name, Some(value)));
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                || value.is_some_and(|value| {
                    value.is_empty() || !value.bytes().all(|b| b.is_ascii_graphic())
                })
            {
                return None;
            }
            client_focused |= flag == "focused";
        }
        focused |= client_focused && target == *pane;
    }
    Some(focused)
}

#[cfg(test)]
#[path = "pane_ops_tests.rs"]
mod tests;
