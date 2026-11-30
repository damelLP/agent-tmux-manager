//! A task pill that holds the keyboard focus, and the footer row's inverse cells.
//!
//! Captured: Claude Code 2.1.331, 2026-11-24, sealed rig (private user and
//! network namespace, canned Messages API), tmux 3.8 capture-pane -p -e -N at
//! 120x40, sanitized. The seat ran one background shell (`! sleep`, then
//! ctrl+b), one monitor (the `Monitor` tool on a silent command), or both. One
//! Down moves the focus to the footer's task pill: the pill is drawn inverse
//! and the composer loses its cursor cell.
//!
//! - Over an empty composer `↓ to manage` becomes `enter to view tasks`. Those
//!   frames were refused by that wording already.
//! - Over a composer that holds text no hint is drawn. The row is the pill
//!   alone, which is the text the reader accepts over a draft, and Enter there
//!   opened the task view and left the draft unsubmitted. Only the inverse
//!   cells tell this frame from a draft that Enter would submit.
//!
//! Escape returns the passive frame. Each fixture's first line repeats the
//! capture; paths and task ids were replaced at equal width.
//!
//! So a footer row with an inverse cell is refused whatever its text says.
//! Every `Synthetic:` twin below keeps text the reader accepts and changes
//! only which cells are inverse. The shell pill's passive forms are pinned
//! here too, with the one known limit of its bare row.
use atm_claude_adapter::screen::{
    inbox_survey_ready, observe_control_screen, observe_screen, staged_draft_matches,
};
use atm_core::harness_control::{ControlDialog, ControlScreen};
use atm_core::styled_screen::StyledScreen;
use atm_core::{DialogState, InputState, ScreenFacts, ScreenInput, TurnState};

macro_rules! capture {
    ($name:literal) => {
        frame(include_str!(concat!(
            "fixtures/claude_",
            $name,
            "_120x40_2.1.331.styled.txt"
        )))
    };
}

/// The captured frame, without the fixture's provenance line.
fn frame(fixture: &'static str) -> &'static str {
    match fixture.split_once('\n') {
        Some((provenance, frame)) if provenance.starts_with("Captured: ") => frame,
        _ => panic!("expected a provenance line and a frame"),
    }
}

fn assert_reads(frame: &str, input: InputState, turn: TurnState) {
    let screen = ScreenInput::Styled(frame);
    let mut want = ScreenFacts::default();
    want.input = input;
    want.turn = turn;
    want.dialog = DialogState::None;
    assert_eq!(observe_screen(screen, None), want);
    let control = observe_control_screen(screen, None);
    assert_eq!(control.facts, want);
    assert_eq!(control.dialog, ControlDialog::None);
    assert!(!inbox_survey_ready(screen));
}

/// Nothing is read, and no staged text is confirmed for an Enter.
fn assert_unreadable(frame: &str, staged: &str, why: &str) {
    let screen = ScreenInput::Styled(frame);
    assert_eq!(
        observe_screen(screen, None),
        ScreenFacts::default(),
        "{why}"
    );
    assert_eq!(
        observe_control_screen(screen, None),
        ControlScreen::default(),
        "{why}"
    );
    assert!(!inbox_survey_ready(screen), "{why}");
    assert_eq!(staged_draft_matches(screen, staged), None, "{why}");
}

/// One exact replacement; a twin that changed nothing would prove nothing.
fn twin(frame: &str, from: &str, to: &str) -> String {
    assert_eq!(frame.matches(from).count(), 1, "{from:?}");
    frame.replacen(from, to, 1)
}

/// The pill drawn as the focused captures draw it: inverse, then a full reset.
fn focused(frame: &str, pill: &str) -> String {
    twin(
        frame,
        &format!("\x1b[38;5;44m{pill}"),
        &format!("\x1b[7m\x1b[38;5;44m{pill}\x1b[0m"),
    )
}

const MONITOR: &str = "1 monitor";
const MIXED: &str = "1 shell, 1 monitor";
const SHELL: &str = "1 shell";
const DRAFT: &str = "draft text";
const FOCUS_HINT: &str = " · enter to view tasks";
const MANAGE_HINT: &str = " · ↓ to manage";

#[test]
fn captured_focused_pills_are_not_read() {
    // These were refused before the inverse rule too, by `enter to view tasks`.
    for (frame, pill) in [
        (capture!("monitor_focused"), MONITOR),
        (capture!("shell_monitor_focused"), MIXED),
        (capture!("shell_focused"), SHELL),
    ] {
        assert!(
            frame.contains(&format!(
                "\x1b[7m\x1b[38;5;44m{pill}\x1b[0m\x1b[38;5;246m{FOCUS_HINT}\x1b[39m"
            )),
            "{pill}"
        );
        assert_unreadable(frame, DRAFT, pill);
        assert_only_the_pill_is_inverse(frame, pill);
    }
}

/// Every cell of the footer's pill is inverse and no other cell of the frame
/// is: the composer's cursor cell is gone.
fn assert_only_the_pill_is_inverse(frame: &str, pill: &str) {
    let Ok(screen) = StyledScreen::parse(frame) else {
        panic!("{pill}: the frame does not decode");
    };
    let Some(at) = screen.text().rfind(pill) else {
        panic!("{pill}: no such pill in the frame");
    };
    let inverse: Vec<_> = screen
        .text()
        .char_indices()
        .filter(|(i, _)| screen.inverse_at(*i) == Some(true))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(inverse, (at..at + pill.len()).collect::<Vec<_>>(), "{pill}");
}

#[test]
fn captured_pill_focused_over_a_draft_is_not_read() {
    // Down with text in the composer. No hint is drawn, so every character is
    // one the reader accepts over a draft: before the inverse rule these three
    // frames read Draft and confirmed the draft for Enter. On the real seat
    // Enter then opened the task view.
    for (frame, pill) in [
        (capture!("monitor_draft_focused"), MONITOR),
        (capture!("shell_monitor_draft_focused"), MIXED),
        (capture!("shell_draft_focused"), SHELL),
    ] {
        let screen = StyledScreen::parse(frame).unwrap();
        let text = screen.text().trim_end_matches([' ', '\n']);
        assert!(text.contains(&format!("\n❯\u{a0}{DRAFT}")), "{pill}");
        assert!(
            text.ends_with(&format!("\n  ⏵⏵ auto mode on · {pill}")),
            "{pill}"
        );
        assert_only_the_pill_is_inverse(frame, pill);
        assert_unreadable(frame, DRAFT, pill);
        // Synthetic: the same frame with the pill drawn passive, as the
        // captured draft frames draw it, is an ordinary draft again.
        let passive = twin(
            frame,
            &format!("\x1b[7m\x1b[38;5;44m{pill}\x1b[0m"),
            &format!("\x1b[38;5;44m{pill}\x1b[39m"),
        );
        assert_reads(&passive, InputState::Draft, TurnState::NotRunning);
        assert_eq!(
            staged_draft_matches(ScreenInput::Styled(&passive), DRAFT),
            Some(true),
            "{pill}"
        );
    }
}

#[test]
fn captured_pill_focused_over_a_draft_under_the_agent_list_is_not_read() {
    // The same key on a seat with a running helper, a background shell and a
    // custom status row. The idle frame is the one a real daemon delivered
    // under. The list reader refused an inverse footer cell from the start,
    // on a Synthetic twin; this is the frame it guarded against.
    assert_reads(
        capture!("background_agent_status_row"),
        InputState::Empty,
        TurnState::NotRunning,
    );
    let focused = capture!("background_agent_status_row_draft_pill_focused");
    assert_only_the_pill_is_inverse(focused, "2 background tasks");
    assert_unreadable(focused, DRAFT, "focused over a draft under the list");
}

#[test]
fn captured_clear_menu_stands_above_the_editor_beside_a_status_row() {
    // `/clear` typed by hand on a seat with a shell pill and a custom status
    // row. The completion menu is drawn above the editor and the status row
    // keeps its slot under it, so no menu row stands between the editor and
    // the footer, and both the draft and the selected command are checked.
    let typed = capture!("shell_status_row_clear_typed");
    let Ok(screen) = StyledScreen::parse(typed) else {
        panic!("the frame does not decode");
    };
    let rows: Vec<_> = screen.text().lines().map(str::trim_end).collect();
    let rows = rows.as_slice();
    assert!(rows.iter().any(|row| row.starts_with("  ❯ /clear  ")));
    let Some(rule) = rows.iter().rposition(|row| row.starts_with('─')) else {
        panic!("no editor rule");
    };
    assert_eq!(rows.get(rule - 1), Some(&"❯\u{a0}/clear"));
    assert_eq!(
        rows.get(rule + 1..rule + 3),
        Some(&["  Sample status", "  ⏵⏵ auto mode on · 1 shell"][..])
    );
    let input = ScreenInput::Styled(typed);
    assert_eq!(staged_draft_matches(input, "/clear"), Some(true));
    assert_eq!(staged_draft_matches(input, "/clear-all"), Some(false));
    assert_eq!(
        observe_control_screen(input, None).dialog,
        ControlDialog::None
    );
}

#[test]
fn captured_task_view_opened_from_a_focused_pill_is_not_read() {
    // Enter on the monitor pill focused over the draft: the monitor's view
    // took the editor's place, and the draft was not submitted.
    let view = capture!("monitor_task_view");
    assert!(view.contains("← to go back · x to stop · Enter/Space to close · Esc to close"));
    assert_unreadable(view, DRAFT, "the task view");
}

#[test]
fn captured_shell_pill_reads_idle_and_over_a_draft() {
    // The 2.1.331 forms of the shell pill, passive. Both read before the
    // inverse rule too: with text in the composer the row is the 2.1.325 one.
    assert_reads(
        capture!("shell_idle"),
        InputState::Empty,
        TurnState::NotRunning,
    );
    let draft = capture!("shell_draft");
    assert_reads(draft, InputState::Draft, TurnState::NotRunning);
    assert_eq!(
        staged_draft_matches(ScreenInput::Styled(draft), DRAFT),
        Some(true)
    );
    // Escape on a focused pill returned exactly the passive frame's footer.
    let passive = format!("\x1b[38;5;44m{SHELL}\x1b[38;5;246m{MANAGE_HINT}\x1b[39m");
    assert!(capture!("shell_idle").contains(&passive));
}

#[test]
fn captured_spaces_only_composer_reads_empty_and_its_paste_is_not_confirmed() {
    // A known limit, pinned on real frames. Three spaces typed under the shell
    // pill: Claude Code drops the hint as for any text. The bare shell row is
    // also the idle row of 2.1.325, and a composer of spaces reads Empty under
    // every footer, so this frame reads idle.
    let spaces = capture!("shell_spaces");
    assert!(spaces.contains("❯\u{a0}   \x1b[7m \x1b[0m"));
    assert!(spaces.contains(&format!("\x1b[38;5;44m{SHELL}\x1b[39m")));
    assert_reads(spaces, InputState::Empty, TurnState::NotRunning);
    // The staged check is what holds. The daemon pasted its reference after
    // the spaces; the row is not exactly the reference, and Enter was not sent.
    let staged = capture!("shell_spaces_staged");
    let reference = "[m47] Read: atm inbox --id m47";
    assert!(staged.contains(&format!("❯\u{a0}   {reference}\x1b[7m \x1b[0m")));
    assert_reads(staged, InputState::Draft, TurnState::NotRunning);
    assert_eq!(
        staged_draft_matches(ScreenInput::Styled(staged), reference),
        Some(false)
    );
}

#[test]
fn a_focused_pill_under_the_passive_hint_is_not_read() {
    // Synthetic: the captured focused frames with the passive hint's text. All
    // text is what an idle seat shows; only the inverse cells tell the focus.
    for (frame, pill) in [
        (capture!("monitor_focused"), MONITOR),
        (capture!("shell_monitor_focused"), MIXED),
        (capture!("shell_focused"), SHELL),
    ] {
        let passive_text = twin(frame, FOCUS_HINT, MANAGE_HINT);
        assert_unreadable(&passive_text, DRAFT, pill);
    }
}

#[test]
fn an_inverse_pill_is_not_read_over_an_empty_composer() {
    // Synthetic: the captured idle frames with the pill drawn inverse.
    for (frame, pill) in [
        (capture!("monitor_idle"), MONITOR),
        (capture!("shell_monitor_idle"), MIXED),
        (capture!("shell_idle"), SHELL),
    ] {
        assert_reads(frame, InputState::Empty, TurnState::NotRunning);
        assert_unreadable(&focused(frame, pill), DRAFT, pill);
    }
}

#[test]
fn an_inverse_pill_is_not_read_over_a_draft() {
    // Synthetic: the captured drafts, and the daemon's own staged reference
    // and `/clear`, with the pill drawn as the captures above draw a pill
    // focused over a draft. Enter would go to the pill, so none is confirmed.
    for (frame, pill, staged) in [
        (capture!("monitor_draft"), MONITOR, DRAFT),
        (capture!("shell_monitor_draft"), MIXED, DRAFT),
        (capture!("shell_draft"), SHELL, DRAFT),
        (
            capture!("monitor_staged"),
            MONITOR,
            "[m9] Read: atm inbox --id m9",
        ),
        (
            capture!("shell_monitor_staged"),
            MIXED,
            "[m17] Read: atm inbox --id m17",
        ),
        (capture!("monitor_clear_staged"), MONITOR, "/clear"),
    ] {
        assert_eq!(
            staged_draft_matches(ScreenInput::Styled(frame), staged),
            Some(true),
            "{pill}: {staged}"
        );
        assert_unreadable(&focused(frame, pill), staged, staged);
    }
}

#[test]
fn an_inverse_pill_is_not_read_beside_a_running_turn() {
    // Synthetic: the captured busy frames with the pill drawn inverse.
    for (frame, pill, input) in [
        (capture!("monitor_running"), MONITOR, InputState::Empty),
        (capture!("shell_monitor_running"), MIXED, InputState::Empty),
        (
            capture!("monitor_running_draft"),
            MONITOR,
            InputState::Draft,
        ),
    ] {
        assert_reads(frame, input, TurnState::Running);
        assert_unreadable(&focused(frame, pill), DRAFT, pill);
    }
}

#[test]
fn any_inverse_cell_on_the_footer_row_is_refused() {
    // Synthetic: the rule is the row's, not the pill's. One inverse cell in
    // the margin, the mode label, a separator, part of the pill, the hint or
    // the row's padding refuses the frame.
    let idle = capture!("shell_monitor_idle");
    for (from, to, why) in [
        (
            "  \x1b[38;5;220m⏵⏵ auto mode on",
            "\x1b[7m  \x1b[27m\x1b[38;5;220m⏵⏵ auto mode on",
            "the margin",
        ),
        (
            "\x1b[38;5;220m⏵⏵ auto mode on",
            "\x1b[7m\x1b[38;5;220m⏵⏵ auto mode on\x1b[27m",
            "the mode label",
        ),
        (
            "\x1b[38;5;220m⏵⏵ auto mode on",
            "\x1b[38;5;220m⏵⏵ auto mode o\x1b[7mn\x1b[27m",
            "one cell of the mode label",
        ),
        (
            "\x1b[38;5;246m · \x1b[38;5;44m1 shell, 1 monitor",
            "\x1b[38;5;246m \x1b[7m·\x1b[27m \x1b[38;5;44m1 shell, 1 monitor",
            "a separator",
        ),
        (
            "\x1b[38;5;44m1 shell, 1 monitor",
            "\x1b[38;5;44m1 shell, \x1b[7m1 monitor\x1b[27m",
            "the monitor count alone",
        ),
        (
            "\x1b[38;5;44m1 shell, 1 monitor",
            "\x1b[38;5;44m1 shell, 1 monito\x1b[7mr\x1b[27m",
            "the pill's last cell",
        ),
        (
            "\x1b[38;5;246m · ↓ to manage\x1b[39m",
            "\x1b[38;5;246m · \x1b[7m↓ to manage\x1b[27m\x1b[39m",
            "the hint",
        ),
        (
            "\x1b[38;5;246m · ↓ to manage\x1b[39m ",
            "\x1b[38;5;246m · ↓ to manage\x1b[39m\x1b[7m \x1b[27m",
            "a padding cell",
        ),
    ] {
        assert_unreadable(&twin(idle, from, to), DRAFT, why);
    }
    // The same over the staged reference, where the pill ends the row.
    let staged = capture!("monitor_staged");
    for (from, to, why) in [
        (
            "\x1b[38;5;220m⏵⏵ auto mode on\x1b[38;5;246m · \x1b[38;5;44m1 monitor",
            "\x1b[7m\x1b[38;5;220m⏵⏵ auto mode on\x1b[27m\x1b[38;5;246m · \x1b[38;5;44m1 monitor",
            "the mode label over a staged reference",
        ),
        (
            "\x1b[38;5;44m1 monitor\x1b[39m ",
            "\x1b[38;5;44m1 monitor\x1b[39m\x1b[7m \x1b[27m",
            "a padding cell over a staged reference",
        ),
    ] {
        assert_unreadable(&twin(staged, from, to), "[m9] Read: atm inbox --id m9", why);
    }
}

// Captured: claude 2.1.327, 2026-11-18, live capture-pane -p -e -N (lead), sanitized.
const SHELLS_2_1_327: &str = include_str!("fixtures/claude_shells_idle_2.1.327.styled.txt");
// Captured: Claude Code 2.1.325, 2026-11-15, read-only styled tmux lead capture.
const SHELLS_2_1_325: &str = include_str!("fixtures/screen_styled_lead-idle-shells_2.1.325.txt");
// Captured: claude 2.1.330, 2026-11-20, sealed rig, atm's reference staged under
// the bare mode footer.
const MODE_ONLY_STAGED: &str =
    include_str!("fixtures/claude_reference_staged_82x60_2.1.330.styled.txt");
// Captured: Claude Code not recorded and 2.1.327, 2026-11-23 and 2026-11-24, styled
// tmux viewports of lead seats (see `footer_variants.rs`): a shell count before
// an artifact pill, shells and a monitor, a numeric artifact pill beside a turn.
const SHELLS_ARTIFACT: &str =
    include_str!("fixtures/claude_shells_artifact_version-not-recorded.styled.txt");
const ARTIFACT_COUNT: &str =
    include_str!("fixtures/claude_artifact_count_version-not-recorded.styled.txt");
const MIXED_2_1_327: &str = include_str!("fixtures/claude_shells_monitors_2.1.327.styled.txt");
const SHELL_ARTIFACT_DRAFT: &str =
    include_str!("fixtures/claude_shell_artifact_draft_2.1.327.styled.txt");

#[test]
fn earlier_captured_footers_refuse_an_inverse_cell_too() {
    // Synthetic: one inverse segment on the footer row of each earlier layout.
    // Every base frame reads; none of its twins does.
    let read = |frame: &str| observe_screen(ScreenInput::Styled(frame), None);
    for (frame, from, to, staged, why) in [
        (
            frame(SHELLS_2_1_327),
            "\x1b[38;5;44m8 shells",
            "\x1b[7m\x1b[38;5;44m8 shells\x1b[0m",
            "/clear",
            "2.1.327 shell count",
        ),
        (
            frame(SHELLS_2_1_327),
            "\x1b[38;5;246m · ↓ to manage",
            "\x1b[38;5;246m · \x1b[7m↓ to manage\x1b[27m",
            "/clear",
            "2.1.327 manage hint",
        ),
        (
            frame(SHELLS_2_1_325),
            "\x1b[38;5;44m15 shells",
            "\x1b[7m\x1b[38;5;44m15 shells\x1b[0m",
            "/clear",
            "2.1.325 shell count, the row with no hint",
        ),
        (
            frame(MODE_ONLY_STAGED),
            "\x1b[38;5;246m (shift+tab to cycle)",
            "\x1b[38;5;246m \x1b[7m(shift+tab to cycle)\x1b[27m",
            "[m99330] Read: atm inbox --id m99330",
            "the bare mode footer over a staged reference",
        ),
        (
            SHELLS_ARTIFACT,
            "\x1b[38;5;44m4 shells",
            "\x1b[7m\x1b[38;5;44m4 shells\x1b[0m",
            "/clear",
            "shell count before an artifact pill",
        ),
        (
            SHELLS_ARTIFACT,
            "sample · ↓ to manage",
            "sample · \x1b[7m↓ to manage\x1b[27m",
            "/clear",
            "manage hint after an artifact pill",
        ),
        (
            SHELL_ARTIFACT_DRAFT,
            "\x1b[38;5;44m1 shell",
            "\x1b[7m\x1b[38;5;44m1 shell\x1b[0m",
            "x",
            "shell count before an artifact pill, over a draft",
        ),
        (
            MIXED_2_1_327,
            "\x1b[38;5;44m2 shells, 1 monitor",
            "\x1b[7m\x1b[38;5;44m2 shells, 1 monitor\x1b[0m",
            "/clear",
            "2.1.327 shells and a monitor",
        ),
        (
            ARTIFACT_COUNT,
            "2 · esc to interrupt",
            "2 · \x1b[7mesc to interrupt\x1b[27m",
            "/clear",
            "interrupt hint after a numeric artifact pill",
        ),
    ] {
        assert_ne!(read(frame), ScreenFacts::default(), "{why}");
        assert_unreadable(&twin(frame, from, to), staged, why);
    }
}
