//! The one place in atmd that names an adapter for an agent's screen.
//!
//! Every read takes the capture and the [`PaneBaseline`] recorded for the pane,
//! and answers Unknown (or `None`) unless the harness is positively the pane's
//! foreground program. All of it is pure: no I/O and no awaiting, so it is safe
//! inside a guard predicate of the control actor.
//!
//! The verdict only adds refusals. tmux reports a foreground command name, not
//! a process identity, so `Harness` never permits input on its own: callers
//! still require the adapter's exact screen, the pane tag and focus.

use crate::control::reservation::{CaptureFormat, PaneCapture, PaneKey};
use atm_claude_adapter::screen as claude;
use atm_codex_adapter::screen as codex;
use atm_core::harness_control::{
    ControlPolicy, ControlScreen, HookListEntry, ScreenInput, ScreenTextFormat,
};
use atm_core::{Harness, ScreenCursor, ScreenFacts, SessionDomain, StatusLineData};
use atm_pi_adapter::screen as pi;

/// What was recorded about a pane's processes when it was created or adopted.
///
/// Held in memory only: after a daemon restart it is derived again, and until
/// then [`PaneBaseline::unproven`] refuses every read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneBaseline {
    root_pid: Option<u32>,
    shell_command: Option<String>,
    harness_command: Option<String>,
}

impl PaneBaseline {
    /// Nothing is known about the pane: every verdict is `None`.
    #[must_use]
    pub fn unproven() -> Self {
        Self {
            root_pid: None,
            shell_command: None,
            harness_command: None,
        }
    }

    /// The pane's root is an idle shell showing `shell_command`; no harness yet.
    #[must_use]
    pub fn shell(root_pid: u32, shell_command: String) -> Self {
        Self {
            root_pid: Some(root_pid),
            shell_command: Some(shell_command),
            harness_command: None,
        }
    }

    /// An adopted pane: its shell's name, if it has a shell, was never seen.
    #[must_use]
    pub fn adopted(root_pid: u32) -> Self {
        Self {
            root_pid: Some(root_pid),
            shell_command: None,
            harness_command: None,
        }
    }

    /// Pin the harness's foreground command name. `None` when the pane is
    /// unproven, `command` is the shell's own name (the two can't be told
    /// apart), or a different name is already pinned: a pin is never replaced.
    #[must_use]
    pub fn with_harness(mut self, command: String) -> Option<Self> {
        self.root_pid?;
        if self.shell_command.as_ref() == Some(&command)
            || self.harness_command.as_ref().is_some_and(|h| *h != command)
        {
            return None;
        }
        self.harness_command = Some(command);
        Some(self)
    }

    /// The pinned harness command name, if any.
    #[must_use]
    pub fn harness_command(&self) -> Option<&str> {
        self.harness_command.as_deref()
    }
}

/// Which recorded program is in the pane's foreground.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Foreground {
    Harness,
    Shell,
}

/// Compare one capture's process facts with the baseline. `None` refuses: the
/// root process is unknown or not the recorded one, the command is unknown, or
/// it is neither recorded name.
#[must_use]
pub fn foreground(
    baseline: &PaneBaseline,
    root_pid: Option<u32>,
    command: Option<&str>,
) -> Option<Foreground> {
    if root_pid? != baseline.root_pid? {
        return None;
    }
    let command = command?;
    if baseline.shell_command.as_deref() == Some(command) {
        Some(Foreground::Shell)
    } else if baseline.harness_command.as_deref() == Some(command) {
        Some(Foreground::Harness)
    } else {
        None
    }
}

type LegacySendVeto = fn(ScreenInput<'_>, &str, Option<bool>) -> Option<&'static str>;
type StagedRead = fn(ScreenInput<'_>, &PaneCapture, &str) -> Option<bool>;
type ModelCommands = fn(&str, Option<&str>) -> Result<Vec<String>, &'static str>;

/// One harness's screen readers and lifecycle policy, as data.
pub struct AgentScreen {
    harness: Harness,
    policy: &'static ControlPolicy,
    staged: StagedRead,
    control: fn(ScreenInput<'_>, Option<&PaneCapture>) -> ControlScreen,
    inbox_paste: Option<fn(ScreenInput<'_>) -> bool>,
    legacy_send_veto: Option<LegacySendVeto>,
    legacy_submit_veto: Option<fn(ScreenInput<'_>, bool) -> Option<&'static str>>,
    /// Why a clear must wait although the editor is safe, where the harness has such a state.
    clear_veto: Option<fn(ScreenInput<'_>) -> Option<&'static str>>,
    pub(super) model_commands: Option<ModelCommands>,
    model_picker_miss: Option<fn(ScreenInput<'_>, &str) -> bool>,
    /// The key that clears a single-row draft, where a real capture proved it.
    retract: Option<PaneKey>,
    hooks_valid: fn(&[HookListEntry]) -> bool,
    pub(crate) version: fn(&SessionDomain) -> Option<&str>,
    pub(crate) remember_version: fn(&mut SessionDomain, &StatusLineData),
}

impl std::fmt::Debug for AgentScreen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("AgentScreen").field(&self.harness).finish()
    }
}

fn no_hook_list(_: &[HookListEntry]) -> bool {
    false
}

static SCREENS: [AgentScreen; 3] = [
    AgentScreen {
        harness: Harness::ClaudeCode,
        policy: &atm_claude_adapter::screen::CONTROL_POLICY,
        staged: |input, _, expected| claude::staged_draft_matches(input, expected),
        control: |input, _| claude::observe_control_screen(input, None),
        inbox_paste: Some(atm_claude_adapter::screen::inbox_survey_ready),
        legacy_send_veto: Some(atm_claude_adapter::screen::legacy_send_veto),
        legacy_submit_veto: Some(atm_claude_adapter::screen::legacy_submit_veto),
        clear_veto: Some(atm_claude_adapter::screen::clear_veto),
        model_commands: None,
        model_picker_miss: None,
        // Proven on real captures: see the adapter's `screen` module docs.
        retract: Some(PaneKey::CtrlU),
        hooks_valid: no_hook_list,
        version: atm_claude_adapter::status_line::session_version,
        remember_version: atm_claude_adapter::status_line::remember_session_version,
    },
    AgentScreen {
        harness: Harness::Pi,
        policy: &atm_pi_adapter::screen::CONTROL_POLICY,
        staged: |input, capture, expected| {
            pi::staged_in_viewport(input, viewport(capture), expected)
        },
        control: |input, capture| match capture {
            Some(capture) => pi::observe_control_viewport(input, viewport(capture)),
            None => pi::observe_control_screen(input, None),
        },
        inbox_paste: None,
        legacy_send_veto: None,
        legacy_submit_veto: None,
        clear_veto: None,
        model_commands: Some(pi::model_commands),
        model_picker_miss: Some(pi::model_picker_miss),
        retract: None,
        hooks_valid: no_hook_list,
        version: |_| None,
        remember_version: |_, _| {},
    },
    AgentScreen {
        harness: Harness::Codex,
        policy: &atm_codex_adapter::screen::CONTROL_POLICY,
        staged: |input, _, expected| codex::staged_draft_matches(input, expected),
        control: |input, _| codex::observe_control_screen(input, None),
        inbox_paste: None,
        legacy_send_veto: None,
        legacy_submit_veto: None,
        clear_veto: None,
        model_commands: None,
        model_picker_miss: None,
        retract: None,
        hooks_valid: atm_codex_adapter::screen::validate_hook_list,
        version: |_| None,
        remember_version: |_, _| {},
    },
];

/// The dispatch for `harness`; `None` refuses (no adapter reads its screen).
#[must_use]
pub fn agent_screen(harness: Harness) -> Option<&'static AgentScreen> {
    SCREENS.iter().find(|screen| screen.harness == harness)
}

/// An adapter may veto legacy input from the viewport alone. An unmanaged
/// pane need not have a baseline; this read never grants input or pins a harness.
pub(crate) fn legacy_send_veto(capture: &PaneCapture, text: &str) -> Option<&'static str> {
    SCREENS.iter().find_map(|screen| {
        (screen.legacy_send_veto?)(
            screen.input(capture)?,
            text,
            capture.inspection.bracketed_paste,
        )
    })
}

pub(crate) fn legacy_submit_veto(capture: &PaneCapture, moves: bool) -> Option<&'static str> {
    SCREENS
        .iter()
        .find_map(|screen| (screen.legacy_submit_veto?)(screen.input(capture)?, moves))
}

impl AgentScreen {
    pub(super) fn harness(&self) -> Harness {
        self.harness
    }

    /// The capture format this harness's adapter reads.
    #[must_use]
    pub fn capture_format(&self) -> CaptureFormat {
        match self.policy.capture {
            ScreenTextFormat::Styled => CaptureFormat::Ansi,
            ScreenTextFormat::Plain => CaptureFormat::Plain,
        }
    }

    #[must_use]
    pub fn policy(&self) -> &'static ControlPolicy {
        self.policy
    }

    /// The key that takes back atm's own unsent single-row reference; `None`
    /// leaves it in the editor (no key is proven for this harness).
    #[must_use]
    pub fn retract(&self) -> Option<PaneKey> {
        self.retract
    }

    #[must_use]
    pub fn foreground(&self, capture: &PaneCapture, baseline: &PaneBaseline) -> Option<Foreground> {
        foreground(
            baseline,
            capture.inspection.pane_root_pid(),
            capture.inspection.foreground_command.as_deref(),
        )
    }

    /// The facts of [`Self::control`]'s read: all Unknown unless the capture
    /// has this harness's format and the harness is in the foreground.
    #[must_use]
    pub fn facts(&self, capture: &PaneCapture, baseline: &PaneBaseline) -> ScreenFacts {
        self.control(capture, baseline).facts
    }

    /// `None` unless the harness is in the foreground; otherwise the adapter's
    /// exact match of the staged draft with `expected`.
    #[must_use]
    pub fn staged(
        &self,
        capture: &PaneCapture,
        baseline: &PaneBaseline,
        expected: &str,
    ) -> Option<bool> {
        (self.staged)(self.harness_input(capture, baseline)?, capture, expected)
    }

    /// Additional readiness only for bracketed paste of atm's inbox pointer.
    #[must_use]
    pub(super) fn inbox_paste(&self, capture: &PaneCapture, baseline: &PaneBaseline) -> bool {
        capture.inspection.bracketed_paste == Some(true)
            && self
                .inbox_paste
                .zip(self.harness_input(capture, baseline))
                .is_some_and(|(read, input)| read(input))
    }

    /// Whether this harness has a state in which [`Self::clear_veto`] answers.
    #[must_use]
    pub(super) fn vetoes_clear(&self) -> bool {
        self.clear_veto.is_some()
    }

    /// Why a clear must wait on this capture although its editor is safe; `None`
    /// vetoes nothing and never permits a clear by itself.
    #[must_use]
    pub(super) fn clear_veto(
        &self,
        capture: &PaneCapture,
        baseline: &PaneBaseline,
    ) -> Option<&'static str> {
        (self.clear_veto?)(self.harness_input(capture, baseline)?)
    }

    pub(super) fn model_miss(
        &self,
        capture: &PaneCapture,
        baseline: &PaneBaseline,
        model: &str,
    ) -> bool {
        self.model_picker_miss
            .zip(self.harness_input(capture, baseline))
            .is_some_and(|(read, input)| read(input, model))
    }

    /// The default (everything Unknown) unless the harness is in the foreground.
    #[must_use]
    pub fn control(&self, capture: &PaneCapture, baseline: &PaneBaseline) -> ControlScreen {
        self.harness_input(capture, baseline)
            .map(|input| (self.control)(input, Some(capture)))
            .unwrap_or_default()
    }

    /// Before a harness is pinned (a start, an adopt, the pass after a daemon
    /// restart): the command in the foreground and the adapter's read of the
    /// screen, when the pane's root is the recorded one and the command is known
    /// and not the recorded shell's. `None` otherwise, and always once a harness
    /// is pinned. The caller decides whether the screen is recognised and pins
    /// with [`PaneBaseline::with_harness`].
    #[must_use]
    pub fn start_candidate(
        &self,
        capture: &PaneCapture,
        baseline: &PaneBaseline,
    ) -> Option<(String, ControlScreen)> {
        if baseline.harness_command.is_some()
            || capture.inspection.pane_root_pid()? != baseline.root_pid?
        {
            return None;
        }
        let command = capture.inspection.foreground_command.as_ref()?;
        if baseline.shell_command.as_ref() == Some(command) {
            return None;
        }
        let input = self.input(capture)?;
        Some((command.clone(), (self.control)(input, Some(capture))))
    }

    /// Whether this harness's adapter recognises the capture as one of its
    /// screens, whatever is recorded as the pane's foreground program. A flow
    /// about to type into a shell requires that it does not.
    #[must_use]
    pub fn recognises(&self, capture: &PaneCapture) -> bool {
        self.input(capture).is_some_and(|input| {
            (self.control)(input, None).dialog != atm_core::harness_control::ControlDialog::Unknown
        })
    }

    /// Whether a complete hook review list is exactly atm's own. False for a
    /// harness without such a list.
    #[must_use]
    pub fn hooks_valid(&self, entries: &[HookListEntry]) -> bool {
        (self.hooks_valid)(entries)
    }

    fn input<'a>(&self, capture: &'a PaneCapture) -> Option<ScreenInput<'a>> {
        (capture.format == self.capture_format()).then(|| match capture.format {
            CaptureFormat::Ansi => ScreenInput::Styled(&capture.text),
            CaptureFormat::Plain => ScreenInput::Plain(&capture.text),
        })
    }

    fn harness_input<'a>(
        &self,
        capture: &'a PaneCapture,
        baseline: &PaneBaseline,
    ) -> Option<ScreenInput<'a>> {
        (self.foreground(capture, baseline) == Some(Foreground::Harness))
            .then(|| self.input(capture))
            .flatten()
    }
}

fn viewport(capture: &PaneCapture) -> (Option<ScreenCursor>, u16, u16) {
    let p = &capture.inspection;
    let cursor = ScreenCursor {
        column: p.cursor_column,
        row: p.cursor_row,
    };
    (Some(cursor), p.pane.width, p.pane.height)
}
