//! Table tests for the per-harness screen dispatch. No I/O.
//!
//! Screens are the adapters' real styled captures (each adapter's fixture
//! README records its `Captured:` line); process facts are hand-written.

use super::agent_screen::*;
use crate::control::reservation::{CaptureFormat, PaneCapture, PaneInspection};
use atm_core::harness_control::{ControlDialog, ControlScreen, HookListEntry};
use atm_core::{DialogState, Harness, InputState, ScreenFacts, ScreenInput, TurnState};

pub(super) const ROOT: u32 = 4100;

const CLAUDE_FRESH: &str = include_str!(
    "../../../atm-claude-adapter/tests/fixtures/screen_styled_u5b_rich-enabled-fresh_2.1.325.txt"
);
const CLAUDE_DRAFT: &str = include_str!(
    "../../../atm-claude-adapter/tests/fixtures/screen_styled_p1_B-auto-pasted-120x40_2.1.325.txt"
);
const CLAUDE_STATUS_80_FRESH: &str = include_str!(
    "../../../atm-claude-adapter/tests/fixtures/screen_styled_s1_status-80-fresh_2.1.325.txt"
);
const CLAUDE_STATUS_80_DRAFT: &str = include_str!(
    "../../../atm-claude-adapter/tests/fixtures/screen_styled_s1_status-80-draft_2.1.325.txt"
);
pub(super) const CLAUDE_STATUS_116_FRESH: &str = include_str!(
    "../../../atm-claude-adapter/tests/fixtures/screen_styled_s1_status-116-fresh_2.1.325.txt"
);
pub(super) const CLAUDE_STATUS_116_DRAFT: &str = include_str!(
    "../../../atm-claude-adapter/tests/fixtures/screen_styled_s1_status-116-draft_2.1.325.txt"
);
const CLAUDE_STATUS_160_FRESH: &str = include_str!(
    "../../../atm-claude-adapter/tests/fixtures/screen_styled_s1_status-160-fresh_2.1.325.txt"
);
const CLAUDE_STATUS_160_DRAFT: &str = include_str!(
    "../../../atm-claude-adapter/tests/fixtures/screen_styled_s1_status-160-draft_2.1.325.txt"
);
const CODEX_FRESH: &str = include_str!(
    "../../../atm-codex-adapter/tests/fixtures/screen_styled_u5b_rich-fresh_0.167.0.txt"
);
const CODEX_DRAFT: &str = include_str!(
    "../../../atm-codex-adapter/tests/fixtures/screen_styled_p1_c03-draft-before-100x24_0.167.0.txt"
);
const PI_FRESH: &str = include_str!(
    "../../../atm-pi-adapter/tests/fixtures/screen_styled_p1_B-fresh-120x40_1.5.0.txt"
);
const PI_DRAFT: &str = include_str!(
    "../../../atm-pi-adapter/tests/fixtures/screen_styled_p1_B-0-event-pasted-120x40_1.5.0.txt"
);

type Observe = fn(ScreenInput<'_>, Option<atm_core::ScreenCursor>) -> ScreenFacts;

/// (harness, its foreground name, a fresh editor, a staged draft and its text,
/// the adapter's own observer)
const CASES: [(Harness, &str, &str, &str, &str, Observe); 3] = [
    (
        Harness::ClaudeCode,
        "claude",
        CLAUDE_FRESH,
        CLAUDE_DRAFT,
        "B_AUTO_EVENT_SENTINEL",
        atm_claude_adapter::screen::observe_screen,
    ),
    (
        Harness::Codex,
        "codex",
        CODEX_FRESH,
        CODEX_DRAFT,
        "C_EXISTING_DRAFT:",
        atm_codex_adapter::screen::observe_screen,
    ),
    (
        Harness::Pi,
        "pi",
        PI_FRESH,
        PI_DRAFT,
        "B_SENTINEL_0_event",
        atm_pi_adapter::screen::observe_screen,
    ),
];

/// A fixture without its leading `Captured:` provenance line: what tmux returned.
pub(super) fn body(fixture: &str) -> &str {
    match fixture.split_once('\n') {
        Some((first, rest)) if first.starts_with("Captured:") => rest,
        _ => fixture,
    }
}

pub(super) fn capture(
    text: &str,
    format: CaptureFormat,
    root: Option<u32>,
    command: Option<&str>,
) -> PaneCapture {
    let text = body(text);
    let inspection = PaneInspection::new(
        atm_tmux::PaneInfo {
            pane_id: "%1".into(),
            session_name: "private".into(),
            window_index: 0,
            pane_pid: root.unwrap_or(0),
            width: 120,
            height: text.lines().count() as u16,
            is_active: false,
        },
        Some("p/lead".into()),
        false,
        false,
        Some(true),
        0,
        0,
    )
    .with_foreground_process(None, command.map(Into::into));
    PaneCapture::new(text.into(), inspection, format)
}

/// Synthetic: cursor per stock pi 1.5.2 renderer. Replay the given editor's
/// exact row/cell geometry; if no drawn cursor survived a plain capture,
/// replay the cursor at the end of the draft as in the offline editor probe.
/// This is opt-in test metadata, never a default for the shared capture rig.
pub(super) fn replay_pi_metadata(text: &str, inspection: &mut PaneInspection) {
    use atm_core::styled_screen::StyledScreen;
    use unicode_width::UnicodeWidthStr;

    let Ok(decoded) = StyledScreen::parse(text) else {
        return;
    };
    let rows: Vec<_> = decoded.text().lines().collect();
    let Some(lower) = rows.iter().rposition(|r| {
        let r = r.trim_end_matches(' ');
        !r.is_empty() && r.chars().all(|c| c == '─')
    }) else {
        return;
    };
    let Some(upper) = rows[..lower].iter().rposition(|r| r.starts_with("──")) else {
        return;
    };
    if upper + 1 == lower {
        return;
    }
    let width = rows[lower].trim_end_matches(' ').width();
    let mut offset = decoded
        .text()
        .split_inclusive('\n')
        .take(upper + 1)
        .map(str::len)
        .sum::<usize>();
    let drawn = (upper + 1..lower).find_map(|row| {
        let line = rows[row];
        let position = line
            .char_indices()
            .find(|(i, _)| decoded.inverse_at(offset + i) == Some(true));
        offset += line.len() + 1;
        position.map(|(i, _)| (line[..i].width(), row))
    });
    let (column, row) =
        drawn.unwrap_or_else(|| (rows[lower - 1].trim_end_matches(' ').width(), lower - 1));
    inspection.pane.width = width.try_into().unwrap();
    inspection.pane.height = rows.len().try_into().unwrap();
    inspection.cursor_column = column.try_into().unwrap();
    inspection.cursor_row = row.try_into().unwrap();
}

pub(super) fn replay_pi(mut frame: PaneCapture, harness: Harness) -> PaneCapture {
    if harness == Harness::Pi && frame.format == CaptureFormat::Ansi {
        replay_pi_metadata(&frame.text, &mut frame.inspection);
    }
    frame
}

fn front_capture(fixture: &str, harness: Harness, command: &str) -> PaneCapture {
    replay_pi(
        capture(fixture, CaptureFormat::Ansi, Some(ROOT), Some(command)),
        harness,
    )
}

// Only change identity: the text, cursor, and dimensions must stay the same.
fn with_identity(mut frame: PaneCapture, root: Option<u32>, command: Option<&str>) -> PaneCapture {
    frame.inspection.pane.pane_pid = root.unwrap_or(0);
    frame.inspection.foreground_command = command.map(Into::into);
    frame
}

pub(super) fn pinned(command: &str) -> PaneBaseline {
    PaneBaseline::shell(ROOT, "zsh".into())
        .with_harness(command.into())
        .unwrap()
}

/// The observations that must refuse for a baseline pinned on (ROOT, zsh, name):
/// (root pid, command, the verdict).
fn refusals(name: &'static str) -> [(Option<u32>, Option<&'static str>, Option<Foreground>); 5] {
    [
        (None, Some(name), None),
        (Some(ROOT + 1), Some(name), None),
        (Some(ROOT), None, None),
        (Some(ROOT), Some("zsh"), Some(Foreground::Shell)),
        (Some(ROOT), Some("node"), None),
    ]
}

#[test]
fn fixtures_are_read_without_their_provenance_line() {
    for (_, _, fresh, draft, _, _) in CASES {
        for fixture in [fresh, draft] {
            assert!(fixture.starts_with("Captured:"));
            assert!(!body(fixture).starts_with("Captured:"));
            assert_eq!(body(body(fixture)), body(fixture));
        }
        // The staged-draft fixtures are full `-N` captures with tmux's padding.
        assert!(body(draft).lines().any(|line| line.ends_with(' ')));
    }
}

#[test]
fn foreground_verdict_table() {
    let unproven = PaneBaseline::unproven();
    let shell = PaneBaseline::shell(ROOT, "zsh".into());
    let pinned = pinned("claude");
    let adopted = PaneBaseline::adopted(ROOT)
        .with_harness("claude".into())
        .unwrap();
    use Foreground::{Harness as H, Shell as S};
    for (name, baseline, root, command, expected) in [
        // Row 1: the root process is unknown, or not the recorded one.
        ("unproven", &unproven, Some(ROOT), Some("claude"), None),
        ("unproven, nothing seen", &unproven, None, None, None),
        ("root unknown", &pinned, None, Some("claude"), None),
        ("root reused", &pinned, Some(ROOT + 1), Some("claude"), None),
        (
            "root reused, shell name",
            &pinned,
            Some(ROOT + 1),
            Some("zsh"),
            None,
        ),
        // Row 2: the command is unknown.
        ("command unknown", &pinned, Some(ROOT), None, None),
        // Row 3: the recorded shell.
        ("shell", &pinned, Some(ROOT), Some("zsh"), Some(S)),
        (
            "shell, nothing pinned",
            &shell,
            Some(ROOT),
            Some("zsh"),
            Some(S),
        ),
        // Row 4: the pinned harness.
        ("harness", &pinned, Some(ROOT), Some("claude"), Some(H)),
        (
            "adopted harness",
            &adopted,
            Some(ROOT),
            Some("claude"),
            Some(H),
        ),
        // Row 5: anything else.
        ("another command", &pinned, Some(ROOT), Some("node"), None),
        ("nothing pinned", &shell, Some(ROOT), Some("claude"), None),
        ("case differs", &pinned, Some(ROOT), Some("Claude"), None),
        ("empty command", &pinned, Some(ROOT), Some(""), None),
        (
            "adopted, another command",
            &adopted,
            Some(ROOT),
            Some("zsh"),
            None,
        ),
    ] {
        assert_eq!(foreground(baseline, root, command), expected, "{name}");
    }
}

#[test]
fn verdict_adopted_root_harness_is_not_shell() {
    // A harness that is the pane's root process: no shell name was recorded, so
    // no command can read as Shell, the harness's own least of all.
    let baseline = PaneBaseline::adopted(ROOT)
        .with_harness("claude".into())
        .unwrap();
    for command in ["claude", "zsh", "bash", "sh"] {
        assert_ne!(
            foreground(&baseline, Some(ROOT), Some(command)),
            Some(Foreground::Shell),
            "{command}"
        );
    }
    assert_eq!(
        foreground(&baseline, Some(ROOT), Some("claude")),
        Some(Foreground::Harness)
    );
}

#[test]
fn with_harness_refuses_shell_name_and_repin() {
    let shell = PaneBaseline::shell(ROOT, "zsh".into());
    // A harness running under the shell's own name can't be told from the shell.
    assert_eq!(shell.clone().with_harness("zsh".into()), None);
    let pinned = shell.with_harness("node".into()).unwrap();
    // Never re-pinned: `node` stays, and `pi` then refuses.
    assert_eq!(pinned.clone().with_harness("pi".into()), None);
    assert_eq!(pinned.clone().with_harness("node".into()), Some(pinned));
    assert_eq!(PaneBaseline::unproven().with_harness("claude".into()), None);
    assert!(PaneBaseline::adopted(ROOT)
        .with_harness("zsh".into())
        .is_some());
}

#[test]
fn dispatch_covers_every_adapter_and_refuses_the_rest() {
    // `Harness` is non-exhaustive, so this follows the registry instead of a
    // match: discovery is enabled exactly for the harnesses that have an
    // adapter, and enabling it for a new one fails here until it has a screen.
    let mut adapters = Vec::new();
    for definition in atm_core::builtin_harnesses() {
        assert_eq!(
            agent_screen(definition.harness).is_some(),
            definition.discovery_enabled,
            "{:?}",
            definition.harness
        );
        if definition.discovery_enabled {
            adapters.push(definition.harness);
        }
    }
    adapters.sort_by_key(|harness| harness.short_tag());
    assert_eq!(adapters, [Harness::ClaudeCode, Harness::Codex, Harness::Pi]);
    assert!(agent_screen(Harness::Unknown).is_none());
}

#[test]
fn capture_format_follows_adapter_policy() {
    for (harness, policy) in [
        (
            Harness::ClaudeCode,
            atm_claude_adapter::screen::CONTROL_POLICY,
        ),
        (Harness::Pi, atm_pi_adapter::screen::CONTROL_POLICY),
        (Harness::Codex, atm_codex_adapter::screen::CONTROL_POLICY),
    ] {
        let screen = agent_screen(harness).unwrap();
        assert_eq!(*screen.policy(), policy, "{harness:?}");
        assert_eq!(
            screen.capture_format(),
            match policy.capture {
                atm_core::harness_control::ScreenTextFormat::Styled => CaptureFormat::Ansi,
                atm_core::harness_control::ScreenTextFormat::Plain => CaptureFormat::Plain,
            },
            "{harness:?}"
        );
    }
}

#[test]
fn facts_are_unknown_unless_harness_is_foreground() {
    for (harness, name, fresh, _, _, observe) in CASES {
        let screen = agent_screen(harness).unwrap();
        let baseline = pinned(name);
        // The positive twin: the same frame with the harness in front.
        let front = front_capture(fresh, harness, name);
        let facts = screen.facts(&front, &baseline);
        // Exactly the adapter's read of the styled capture, which sees the
        // empty editor. (Claude's legacy observer leaves the turn Unknown on a
        // fresh screen; its control read, below, does not.)
        assert_eq!(
            facts,
            observe(ScreenInput::Styled(body(fresh)), None),
            "{harness:?}"
        );
        assert_eq!(facts.input, InputState::Empty, "{harness:?}");
        assert_eq!(facts.dialog, DialogState::None, "{harness:?}");
        for (root, command, verdict) in refusals(name) {
            let frame = with_identity(front.clone(), root, command);
            assert_eq!(screen.foreground(&frame, &baseline), verdict);
            assert_eq!(
                screen.facts(&frame, &baseline),
                ScreenFacts::default(),
                "{harness:?} {root:?} {command:?}"
            );
            let restored = with_identity(frame, Some(ROOT), Some(name));
            assert_eq!(
                screen.facts(&restored, &baseline),
                facts,
                "identity restored: {harness:?} {root:?} {command:?}"
            );
        }
        assert_eq!(
            screen.facts(&front, &PaneBaseline::unproven()),
            ScreenFacts::default()
        );
        assert_eq!(
            screen.facts(&front, &baseline),
            facts,
            "baseline restored: {harness:?}"
        );
    }
}

/// Real idle Claude editors in manual mode, which the adapter's legacy
/// observer reads all Unknown: three launches and one after a conversation.
const CLAUDE_MANUAL_IDLE: [&str; 4] = [
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/screen_control_p1_A80-ready-80x40_2.1.325.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/screen_control_p1_A120-ready-120x40_2.1.325.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/screen_control_p1_A200-ready-200x40_2.1.325.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/screen_control_p1_B-baseline-conversation-120x40_2.1.325.txt"
    ),
];

#[test]
fn facts_read_real_idle_claude_editors_as_the_control_read_does() {
    let screen = agent_screen(Harness::ClaudeCode).unwrap();
    let baseline = pinned("claude");
    for fixture in CLAUDE_MANUAL_IDLE {
        let frame = capture(fixture, CaptureFormat::Ansi, Some(ROOT), Some("claude"));
        let facts = screen.facts(&frame, &baseline);
        assert_eq!(facts, screen.control(&frame, &baseline).facts);
        assert_eq!(facts.input, InputState::Empty);
        assert_eq!(facts.turn, TurnState::NotRunning);
        assert_eq!(facts.dialog, DialogState::None);
        // Synthetic: a shell prompt below the same frame. The editor above it
        // is history now, so nothing may be read from it.
        let mutated = format!("{}\nshell$ ", body(fixture));
        let frame = capture(&mutated, CaptureFormat::Ansi, Some(ROOT), Some("claude"));
        assert_eq!(screen.facts(&frame, &baseline), ScreenFacts::default());
    }
}

/// Claude Code with its native cursor: a suggestion row is faint throughout.
const CLAUDE_NATIVE_SUGGESTIONS: [&str; 2] = [
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/screen_styled_s1_native-fresh-placeholder_2.1.325.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/screen_styled_s1_native-suggestion-after-turn_2.1.325.txt"
    ),
];

#[test]
fn facts_read_real_claude_suggestion_rows_as_an_empty_idle_editor() {
    let screen = agent_screen(Harness::ClaudeCode).unwrap();
    let baseline = pinned("claude");
    for fixture in CLAUDE_NATIVE_SUGGESTIONS {
        let frame = capture(fixture, CaptureFormat::Ansi, Some(ROOT), Some("claude"));
        let facts = screen.facts(&frame, &baseline);
        assert_eq!(facts, screen.control(&frame, &baseline).facts);
        assert_eq!(facts.input, InputState::Empty);
        assert_eq!(facts.turn, TurnState::NotRunning);
        assert_eq!(facts.dialog, DialogState::None);
        assert_eq!(
            screen.control(&frame, &baseline).dialog,
            ControlDialog::None
        );
        // A suggestion is not a staged line, whatever it says.
        assert_eq!(
            screen.staged(&frame, &baseline, "read the attached note.txt"),
            None
        );
    }
}

/// Claude Code seats whose main turn has ended while a helper runs. Under a
/// task pill (2.1.330): an idle lead pane's bottom rows and a sealed rig seat.
/// With no pill, as a helper without a background shell draws it: that rig
/// seat before its shell, and an earlier capture (version not recorded). Then
/// two helpers of two types, and an `Explore` helper alone and under a pill.
pub(super) const CLAUDE_HELPER_RUNNING: [&str; 7] = [
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_wait_2.1.330.styled.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_wait_tasks_120x40_2.1.330.styled.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_no_pill_120x40_2.1.330.styled.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_list_version-not-recorded.styled.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_two_helpers_120x40_2.1.330.styled.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_explore_120x40_2.1.330.styled.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_explore_pill_120x40_2.1.330.styled.txt"
    ),
];

/// The daemon's own reference pasted into such a seat's composer, with the
/// line each capture holds: under a pill, and with none.
const CLAUDE_HELPER_STAGED: [(&str, &str, &str); 2] = [
    (
        include_str!(
            "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_staged_120x40_2.1.330.styled.txt"
        ),
        "[m11] Read: atm inbox --id m11",
        "[m12] Read: atm inbox --id m12",
    ),
    (
        include_str!(
            "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_no_pill_staged_120x40_2.1.330.styled.txt"
        ),
        "[m12] Read: atm inbox --id m12",
        "[m11] Read: atm inbox --id m11",
    ),
];

/// Such seats while the keys are not in the main composer: the pill has
/// the focus, a list row is selected, or a helper's own view is open.
const CLAUDE_HELPER_KEYS_ELSEWHERE: [&str; 7] = [
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_pill_focused_120x40_2.1.330.styled.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_main_selected_120x40_2.1.330.styled.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_child_selected_120x40_2.1.330.styled.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_child_view_selected_120x40_2.1.330.styled.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_child_view_120x40_2.1.330.styled.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_two_helpers_selected_120x40_2.1.330.styled.txt"
    ),
    include_str!(
        "../../../atm-claude-adapter/tests/fixtures/claude_background_agent_two_helpers_view_120x40_2.1.330.styled.txt"
    ),
];

#[test]
fn facts_read_a_claude_seat_idle_beside_a_running_helper() {
    let screen = agent_screen(Harness::ClaudeCode).unwrap();
    let baseline = pinned("claude");
    let reference = "[m11] Read: atm inbox --id m11";
    for fixture in CLAUDE_HELPER_RUNNING {
        let frame = capture(fixture, CaptureFormat::Ansi, Some(ROOT), Some("claude"));
        let control = screen.control(&frame, &baseline);
        assert_eq!(screen.facts(&frame, &baseline), control.facts);
        assert_eq!(control.facts.input, InputState::Empty);
        assert_eq!(control.facts.turn, TurnState::NotRunning);
        assert_eq!(control.facts.dialog, DialogState::None);
        assert_eq!(control.dialog, ControlDialog::None);
        assert_eq!(screen.staged(&frame, &baseline, reference), None);
        // Like every read, it needs the harness in the pane's foreground.
        for (root, command, _) in refusals("zsh") {
            assert_eq!(
                screen.control(
                    &capture(fixture, CaptureFormat::Ansi, root, command),
                    &baseline
                ),
                ControlScreen::default(),
                "{root:?} {command:?}"
            );
        }
    }
    for (fixture, held, other) in CLAUDE_HELPER_STAGED {
        let staged = capture(fixture, CaptureFormat::Ansi, Some(ROOT), Some("claude"));
        let control = screen.control(&staged, &baseline);
        assert_eq!(control.facts.input, InputState::Draft);
        assert_eq!(control.facts.turn, TurnState::NotRunning);
        assert_eq!(control.dialog, ControlDialog::None);
        assert_eq!(screen.staged(&staged, &baseline, held), Some(true));
        assert_eq!(screen.staged(&staged, &baseline, other), Some(false));
    }
    for fixture in CLAUDE_HELPER_KEYS_ELSEWHERE {
        let frame = capture(fixture, CaptureFormat::Ansi, Some(ROOT), Some("claude"));
        assert_eq!(screen.control(&frame, &baseline), ControlScreen::default());
        assert_eq!(screen.staged(&frame, &baseline, reference), None);
    }
}

#[test]
fn staged_is_none_unless_harness_is_foreground() {
    for (harness, name, _, draft, text, _) in CASES {
        let screen = agent_screen(harness).unwrap();
        let baseline = pinned(name);
        let front = front_capture(draft, harness, name);
        assert_eq!(
            screen.staged(&front, &baseline, text),
            Some(true),
            "{harness:?}"
        );
        assert_eq!(
            screen.staged(&front, &baseline, &format!(" {text}")),
            Some(false),
            "{harness:?}: leading whitespace is part of the match"
        );
        for (root, command, _) in refusals(name) {
            let frame = with_identity(front.clone(), root, command);
            assert_eq!(
                screen.staged(&frame, &baseline, text),
                None,
                "{harness:?} {root:?} {command:?}"
            );
            let restored = with_identity(frame, Some(ROOT), Some(name));
            assert_eq!(
                screen.staged(&restored, &baseline, text),
                Some(true),
                "identity restored: {harness:?} {root:?} {command:?}"
            );
        }
    }
}

#[test]
fn control_is_unknown_unless_harness_is_foreground() {
    for (harness, name, fresh, _, _, _) in CASES {
        let screen = agent_screen(harness).unwrap();
        let baseline = pinned(name);
        let front = front_capture(fresh, harness, name);
        let control = screen.control(&front, &baseline);
        assert_eq!(control.dialog, ControlDialog::None, "{harness:?}");
        assert_eq!(control.facts.input, InputState::Empty, "{harness:?}");
        assert_eq!(
            control.facts.turn,
            atm_core::TurnState::NotRunning,
            "{harness:?}"
        );
        for (root, command, _) in refusals(name) {
            let frame = with_identity(front.clone(), root, command);
            assert_eq!(
                screen.control(&frame, &baseline),
                ControlScreen::default(),
                "{harness:?} {root:?} {command:?}"
            );
            let restored = with_identity(frame, Some(ROOT), Some(name));
            assert_eq!(
                screen.control(&restored, &baseline),
                control,
                "identity restored: {harness:?} {root:?} {command:?}"
            );
        }
    }
}

#[test]
fn wrong_capture_format_is_unknown() {
    for (harness, name, fresh, draft, text, _) in CASES {
        let screen = agent_screen(harness).unwrap();
        let baseline = pinned(name);
        // The same bytes, declared as a plain capture: the adapter asked for styled.
        let plain = capture(fresh, CaptureFormat::Plain, Some(ROOT), Some(name));
        assert_eq!(screen.facts(&plain, &baseline), ScreenFacts::default());
        assert_eq!(screen.control(&plain, &baseline), ControlScreen::default());
        assert_eq!(
            screen.staged(
                &capture(draft, CaptureFormat::Plain, Some(ROOT), Some(name)),
                &baseline,
                text
            ),
            None,
            "{harness:?}"
        );
        assert_eq!(
            screen.start_candidate(
                &capture(fresh, CaptureFormat::Plain, Some(ROOT), Some(name)),
                &PaneBaseline::shell(ROOT, "zsh".into())
            ),
            None,
            "{harness:?}"
        );
    }
}

#[test]
fn start_candidate_table() {
    for (harness, name, fresh, _, _, _) in CASES {
        let screen = agent_screen(harness).unwrap();
        let shell = PaneBaseline::shell(ROOT, "zsh".into());
        let frame =
            |root, command| replay_pi(capture(fresh, CaptureFormat::Ansi, root, command), harness);
        // The shell in front (right after the launch Enter, or a harness that
        // exited under a stale frame): nothing is read.
        assert_eq!(
            screen.start_candidate(&frame(Some(ROOT), Some("zsh")), &shell),
            None
        );
        assert_eq!(
            screen.start_candidate(&frame(Some(ROOT), None), &shell),
            None
        );
        assert_eq!(
            screen.start_candidate(&frame(None, Some(name)), &shell),
            None
        );
        assert_eq!(
            screen.start_candidate(&frame(Some(ROOT + 1), Some(name)), &shell),
            None
        );
        assert_eq!(
            screen.start_candidate(&frame(Some(ROOT), Some(name)), &PaneBaseline::unproven()),
            None
        );
        // Once pinned, the masked reads apply instead.
        assert_eq!(
            screen.start_candidate(&frame(Some(ROOT), Some(name)), &pinned(name)),
            None
        );
        // Another command: its name and the adapter's read, for the caller to judge.
        for baseline in [&shell, &PaneBaseline::adopted(ROOT)] {
            let (command, control) = screen
                .start_candidate(&frame(Some(ROOT), Some(name)), baseline)
                .unwrap();
            assert_eq!(command, name);
            assert_eq!(control.dialog, ControlDialog::None, "{harness:?}");
        }
        // A command that is not the shell's with a screen no adapter knows (the
        // `node` phase of an npm launch): the read is Unknown, so nothing pins.
        let (command, control) = screen
            .start_candidate(
                &capture("$ codex\n", CaptureFormat::Ansi, Some(ROOT), Some("node")),
                &shell,
            )
            .unwrap();
        assert_eq!(command, "node");
        assert_eq!(control, ControlScreen::default());
        // Until a harness is pinned, the masked reads stay Unknown.
        assert_eq!(
            screen.facts(&frame(Some(ROOT), Some(name)), &shell),
            ScreenFacts::default()
        );
    }
}

#[test]
fn custom_status_claude_dispatch() {
    let screen = agent_screen(Harness::ClaudeCode).unwrap();
    let baseline = pinned("claude");
    for (fresh, draft) in [
        (CLAUDE_STATUS_80_FRESH, CLAUDE_STATUS_80_DRAFT),
        (CLAUDE_STATUS_116_FRESH, CLAUDE_STATUS_116_DRAFT),
        (CLAUDE_STATUS_160_FRESH, CLAUDE_STATUS_160_DRAFT),
    ] {
        for (fixture, input) in [(fresh, InputState::Empty), (draft, InputState::Draft)] {
            let frame = capture(fixture, CaptureFormat::Ansi, Some(ROOT), Some("claude"));
            let facts = screen.facts(&frame, &baseline);
            assert_eq!(facts.input, input);
            // The real draft has a late, unsupported auto-mode disclaimer.
            assert_eq!(
                facts.turn,
                if input == InputState::Empty {
                    TurnState::NotRunning
                } else {
                    TurnState::Unknown
                }
            );
            assert_eq!(facts.dialog, DialogState::None);
            assert_eq!(
                screen.control(&frame, &baseline).dialog,
                ControlDialog::None
            );
            assert_eq!(
                screen.staged(&frame, &baseline, "[m42] Read: atm inbox --id m42"),
                (input == InputState::Draft).then_some(true)
            );
            assert_eq!(
                screen.facts(&frame, &PaneBaseline::unproven()),
                ScreenFacts::default()
            );
        }
    }
}

#[test]
fn hooks_valid_is_false_without_a_hook_list() {
    let entries = [HookListEntry::new("SessionStart".into(), 1, 1, None)];
    for harness in [Harness::ClaudeCode, Harness::Pi] {
        assert!(!agent_screen(harness).unwrap().hooks_valid(&entries));
        assert!(!agent_screen(harness).unwrap().hooks_valid(&[]));
    }
    // Codex's own validator decides; an empty list is not atm's eleven rows.
    assert!(!agent_screen(Harness::Codex).unwrap().hooks_valid(&[]));
}

pub(super) const PI_SEARCH_EMPTY: &str = include_str!(
    "../../../atm-pi-adapter/tests/fixtures/screen_focus_empty-search_1.5.2.styled.txt"
);
const PI_EDITOR_EMPTY: &str = include_str!(
    "../../../atm-pi-adapter/tests/fixtures/screen_focus_empty-editor_1.5.2.styled.txt"
);
const PI_SEARCH_DRAFT: &str = include_str!(
    "../../../atm-pi-adapter/tests/fixtures/screen_focus_draft-search_1.5.2.styled.txt"
);
const PI_EDITOR_DRAFT: &str = include_str!(
    "../../../atm-pi-adapter/tests/fixtures/screen_focus_draft-editor_1.5.2.styled.txt"
);
const PI_OCCLUDED: &str = include_str!(
    "../../../atm-pi-adapter/tests/fixtures/screen_focus_occluded_9x12_1.5.2.styled.txt"
);

pub(super) fn synthetic_body(fixture: &str) -> &str {
    let (label, text) = fixture.split_once('\n').expect("fixture provenance");
    assert!(label.starts_with("Synthetic:"));
    text
}

fn pi_viewport(fixture: &str, width: u16, (column, row): (u32, u32)) -> PaneCapture {
    let mut frame = capture(
        synthetic_body(fixture),
        CaptureFormat::Ansi,
        Some(ROOT),
        Some("pi"),
    );
    frame.inspection.pane.width = width;
    frame.inspection.cursor_column = column;
    frame.inspection.cursor_row = row;
    frame
}

#[test]
fn pi_viewport_empty_search_never_reads_ready_but_shell_recognition_survives() {
    // Synthetic: cursor per stock pi 1.5.2 renderer, before and after opening search.
    let screen = agent_screen(Harness::Pi).unwrap();
    let search = pi_viewport(PI_SEARCH_EMPTY, 80, (49, 2));
    let editor = pi_viewport(PI_EDITOR_EMPTY, 80, (0, 20));
    let baseline = pinned("pi");
    assert_eq!(
        screen.control(&editor, &baseline).facts.input,
        InputState::Empty
    );
    assert!(
        screen.recognises(&search),
        "shell refusal is not an input permit"
    );
    assert_eq!(screen.control(&search, &baseline), ControlScreen::default());
    let adopted = PaneBaseline::adopted(ROOT);
    let ready = screen.start_candidate(&editor, &adopted).unwrap().1;
    assert_eq!(ready, screen.control(&editor, &baseline));
    assert_eq!(
        screen.start_candidate(&search, &adopted).unwrap().1,
        ControlScreen::default()
    );
    assert_eq!(screen.staged(&search, &baseline, "fixture draft"), None);
}

#[test]
fn pi_viewport_search_draft_never_matches_staged() {
    // Synthetic: cursor per stock pi 1.5.2 renderer for the same editor draft.
    let screen = agent_screen(Harness::Pi).unwrap();
    let baseline = pinned("pi");
    let search = pi_viewport(PI_SEARCH_DRAFT, 80, (49, 2));
    let editor = pi_viewport(PI_EDITOR_DRAFT, 80, (13, 20));
    assert_eq!(
        screen.control(&editor, &baseline).facts.input,
        InputState::Draft
    );
    assert_eq!(
        screen.staged(&editor, &baseline, "fixture draft"),
        Some(true)
    );
    assert_eq!(
        screen.staged(&editor, &baseline, "other draft"),
        Some(false)
    );
    assert_eq!(screen.staged(&search, &baseline, "fixture draft"), None);
    assert_eq!(screen.control(&search, &baseline), ControlScreen::default());
}

#[test]
fn pi_viewport_occluded_search_is_refused_even_when_text_is_identical() {
    // Synthetic: cursor per stock pi 1.5.2 renderer with all search chrome occluded.
    let screen = agent_screen(Harness::Pi).unwrap();
    let baseline = pinned("pi");
    let editor = pi_viewport(PI_OCCLUDED, 9, (0, 8));
    let search = pi_viewport(PI_OCCLUDED, 9, (8, 3));
    assert_eq!(
        screen.control(&editor, &baseline).facts.input,
        InputState::Empty
    );
    assert_eq!(screen.control(&search, &baseline), ControlScreen::default());
    assert_eq!(screen.staged(&search, &baseline, "fixture draft"), None);
}

#[test]
fn pi_viewport_width_only_resize_refuses_even_with_in_body_cursor() {
    // Synthetic: unchanged editor bytes/cursor with the 100-cell pane before repaint.
    let screen = agent_screen(Harness::Pi).unwrap();
    let baseline = pinned("pi");
    let resized_empty = pi_viewport(PI_EDITOR_EMPTY, 100, (0, 20));
    let resized_draft = pi_viewport(PI_EDITOR_DRAFT, 100, (13, 20));
    for frame in [resized_empty, resized_draft] {
        assert_eq!(screen.control(&frame, &baseline), ControlScreen::default());
        assert_eq!(screen.staged(&frame, &baseline, "fixture draft"), None);
    }
}

#[test]
fn pi_viewport_old_origin_and_off_grid_cursors_are_refused() {
    let screen = agent_screen(Harness::Pi).unwrap();
    let baseline = pinned("pi");
    // Synthetic: old scripted metadata, with the real fresh and staged viewports.
    for (fixture, expected) in [
        (PI_FRESH, "B_SENTINEL_0_event"),
        (PI_DRAFT, "B_SENTINEL_0_event"),
    ] {
        let frame = capture(fixture, CaptureFormat::Ansi, Some(ROOT), Some("pi"));
        assert_eq!(screen.control(&frame, &baseline), ControlScreen::default());
        assert_eq!(screen.staged(&frame, &baseline, expected), None);
    }
    // Synthetic: top/lower border, one-past x, and one-past y in an otherwise valid draft.
    for cursor in [(0, 19), (0, 21), (80, 20), (0, 24)] {
        let frame = pi_viewport(PI_EDITOR_DRAFT, 80, cursor);
        assert_eq!(
            screen.control(&frame, &baseline),
            ControlScreen::default(),
            "{cursor:?}"
        );
        assert_eq!(
            screen.staged(&frame, &baseline, "fixture draft"),
            None,
            "{cursor:?}"
        );
    }
}

// s3-5c. Break: atm sends a line-clearing key to a harness for which no real
// capture proved one (pi, Codex), or Claude loses the key its captures proved
// (2.1.325 P3 fixtures; 2.1.327 and 2.1.330 rig captures): its own failed
// reference would then hold every later delivery.
#[test]
fn retract_key_is_data_per_harness() {
    use crate::control::reservation::PaneKey;
    let key = |harness| agent_screen(harness).unwrap().retract();
    assert_eq!(key(Harness::ClaudeCode), Some(PaneKey::CtrlU));
    assert_eq!(key(Harness::Pi), None);
    assert_eq!(key(Harness::Codex), None);
}
