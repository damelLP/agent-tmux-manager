//! The managed monitor and mixed task pills once the composer holds text, and
//! beside a running turn.
//!
//! Captured: Claude Code 2.1.331, 2026-11-24, sealed rig (private user and
//! network namespace, canned Messages API), tmux 3.8 capture-pane -p -e -N at
//! 120x40, sanitized. The seat ran one monitor (the `Monitor` tool on a silent
//! command), and in the `shell_monitor` frames one background shell as well.
//! Each fixture's first line repeats this; paths and task ids were replaced at
//! equal width. The staged frames hold the reference a real daemon pasted.
use atm_claude_adapter::screen::{
    inbox_survey_ready, observe_control_screen, observe_screen, staged_draft_matches,
};
use atm_core::harness_control::{ControlDialog, ControlScreen};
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
    let Some((provenance, frame)) = fixture.split_once('\n') else {
        panic!("expected a provenance line and a frame");
    };
    assert!(provenance.starts_with("Captured: Claude Code 2.1.331, 2026-11-24, sealed rig"));
    frame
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

fn assert_unreadable(frame: &str) {
    let screen = ScreenInput::Styled(frame);
    assert_eq!(observe_screen(screen, None), ScreenFacts::default());
    assert_eq!(
        observe_control_screen(screen, None),
        ControlScreen::default()
    );
    assert!(!inbox_survey_ready(screen));
    assert_eq!(staged_draft_matches(screen, "draft text"), None);
}

/// One exact replacement; a twin that changed nothing would prove nothing.
fn twin(frame: &str, from: &str, to: &str) -> String {
    assert_eq!(frame.matches(from).count(), 1, "{from:?}");
    frame.replacen(from, to, 1)
}

// The pill as the footer draws it: cyan, then the row's reset or the grey hints.
const MONITOR: &str = "\x1b[38;5;44m1 monitor";
const MIXED: &str = "\x1b[38;5;44m1 shell, 1 monitor";
const HINT: &str = "\x1b[38;5;246m · ↓ to manage\x1b[39m";

#[test]
fn captured_idle_pills_read_ready() {
    // These read before this change too: the 2.1.331 forms of earlier captures.
    for idle in [capture!("monitor_idle"), capture!("shell_monitor_idle")] {
        assert_reads(idle, InputState::Empty, TurnState::NotRunning);
    }
}

#[test]
fn captured_draft_under_a_pill_without_its_hint_is_read() {
    // With text in the composer the footer drops `↓ to manage`.
    for draft in [capture!("monitor_draft"), capture!("shell_monitor_draft")] {
        assert_reads(draft, InputState::Draft, TurnState::NotRunning);
        let screen = ScreenInput::Styled(draft);
        assert_eq!(staged_draft_matches(screen, "draft text"), Some(true));
        assert_eq!(staged_draft_matches(screen, "draft"), Some(false));
    }
}

#[test]
fn captured_draft_typed_while_a_turn_runs_reads_running() {
    // With text in the composer the interrupt hint goes as well: the spinner
    // above the editor is then the only running evidence.
    let draft = capture!("monitor_running_draft");
    assert_reads(draft, InputState::Draft, TurnState::Running);
    let screen = ScreenInput::Styled(draft);
    assert_eq!(staged_draft_matches(screen, "draft text"), Some(true));
    // Synthetic: no capture shows the pill without `↓ to manage` and still
    // with the interrupt hint. Over a running turn nothing else refuses it.
    let hinted = twin(
        draft,
        &format!("{MONITOR}\x1b[39m"),
        &format!("{MONITOR}\x1b[38;5;246m · esc to interrupt\x1b[39m"),
    );
    assert_unreadable(&hinted);
}

#[test]
fn captured_staged_reference_under_a_pill_can_be_submitted() {
    // What the daemon reads between its paste and its Enter. Before this
    // change both frames read unknown and each delivery stayed "waiting for
    // Enter" for as long as the monitor ran.
    for (staged, reference) in [
        (capture!("monitor_staged"), "[m9] Read: atm inbox --id m9"),
        (
            capture!("shell_monitor_staged"),
            "[m17] Read: atm inbox --id m17",
        ),
    ] {
        assert_reads(staged, InputState::Draft, TurnState::NotRunning);
        let screen = ScreenInput::Styled(staged);
        assert_eq!(staged_draft_matches(screen, reference), Some(true));
        assert_eq!(staged_draft_matches(screen, "/clear"), Some(false));
    }
}

#[test]
fn captured_staged_clear_under_a_pill_can_be_submitted() {
    // The daemon's own `/clear`, pasted under a monitor pill: the completion
    // menu stands above the editor and the footer has lost its hint. Before
    // this change the clear was "typed and not submitted" and the agent stuck.
    // As for the other menus above the editor: the draft and the selected
    // command match, there is no dialog, and the menu rows leave the turn unread.
    let staged = capture!("monitor_clear_staged");
    let screen = ScreenInput::Styled(staged);
    assert_eq!(staged_draft_matches(screen, "/clear"), Some(true));
    for expected in ["/cleax", "/clearx", "/clear arg"] {
        assert_eq!(staged_draft_matches(screen, expected), Some(false));
    }
    let mut want = ScreenFacts::default();
    want.input = InputState::Draft;
    want.dialog = DialogState::None;
    assert_eq!(observe_screen(screen, None), want);
    let control = observe_control_screen(screen, None);
    assert_eq!(control.facts, want);
    assert_eq!(control.dialog, ControlDialog::None);
}

#[test]
fn captured_turn_running_beside_a_pill_reads_running() {
    // The footer keeps `esc to interrupt` before `↓ to manage`; the spinner
    // above the editor is what proves the turn.
    for running in [
        capture!("monitor_running"),
        capture!("shell_monitor_running"),
    ] {
        assert_reads(running, InputState::Empty, TurnState::Running);
    }
}

#[test]
fn captured_shell_command_in_front_of_a_monitor_is_no_finished_turn() {
    // A user's `!` command runs in the foreground: the same busy footer, and a
    // transcript that ends on that command. The editor is read; the turn is not.
    assert_reads(
        capture!("monitor_shell_foreground"),
        InputState::Empty,
        TurnState::Unknown,
    );
}

#[test]
fn a_pill_without_its_hint_is_read_only_over_a_composer_that_holds_text() {
    // Synthetic: no capture shows the hint-less pill over an empty composer, so
    // that frame stays unknown. Remove the draft and its cursor cell's text.
    for (draft, text) in [
        (capture!("monitor_draft"), "draft text"),
        (capture!("shell_monitor_draft"), "draft text"),
        (capture!("monitor_staged"), "[m9] Read: atm inbox --id m9"),
    ] {
        let empty = twin(draft, &format!("❯\u{a0}{text}"), "❯\u{a0}");
        assert_unreadable(&empty);
    }
    // Synthetic: a composer whose text is partly faint is neither a draft nor
    // a suggestion. The editor read calls it unknown, and so the row is not read.
    let unknown = twin(
        capture!("monitor_draft"),
        "❯\u{a0}draft text",
        "❯\u{a0}draft \x1b[2mtext\x1b[22m",
    );
    assert_unreadable(&unknown);
}

#[test]
fn a_pill_without_its_hint_keeps_its_exact_shape() {
    // Synthetic: each near miss of the captured draft footer stays unknown.
    let draft = capture!("monitor_draft");
    let footer = format!("{MONITOR}\x1b[39m");
    for changed in [
        // Counts that the pill never draws.
        "\x1b[38;5;44m0 monitors\x1b[39m",
        "\x1b[38;5;44m1 monitors\x1b[39m",
        "\x1b[38;5;44m02 monitors\x1b[39m",
        "\x1b[38;5;44m1 monitor, 1 shell\x1b[39m",
        "\x1b[38;5;44m1 shell,1 monitor\x1b[39m",
        "\x1b[38;5;44m1 shell,  1 monitor\x1b[39m",
        "\x1b[38;5;44m1 shell, 1 background agent\x1b[39m",
        // Hints in a form no capture shows.
        "\x1b[38;5;44m1 monitor\x1b[38;5;246m · esc to interrupt\x1b[39m",
        "\x1b[38;5;44m1 monitor\x1b[38;5;246m · ← for agents\x1b[39m",
        "\x1b[38;5;44m1 monitor\x1b[38;5;246m · enter to view tasks\x1b[39m",
        "\x1b[38;5;44m1 monitor\x1b[38;5;246m ·\x1b[39m",
        // A padded right-hand notice is no part of this row.
        "\x1b[38;5;44m1 monitor\x1b[39m      ide file",
    ] {
        assert_unreadable(&twin(draft, &footer, changed));
    }
    // The margin and the mode are exact as well.
    assert_unreadable(&twin(
        draft,
        "\x1b[39m  \x1b[38;5;220m⏵⏵",
        "\x1b[39m   \x1b[38;5;220m⏵⏵",
    ));
    assert_unreadable(&twin(
        draft,
        "\x1b[39m  \x1b[38;5;220m⏵⏵",
        "\x1b[39m \x1b[38;5;220m⏵⏵",
    ));
    assert_unreadable(&twin(
        draft,
        "⏵⏵ auto mode on\x1b[38;5;246m · \x1b[38;5;44m1 monitor",
        "⏸ manual mode on\x1b[38;5;246m · \x1b[38;5;44m1 monitor",
    ));
}

#[test]
fn a_busy_pill_supplies_no_turn_evidence_of_its_own() {
    // Synthetic: the captured busy footer over other transcripts.
    let running = capture!("shell_monitor_running");
    let busy = format!("{MIXED}\x1b[38;5;246m · esc to interrupt · ↓ to manage\x1b[39m");
    // Over a completed turn it contradicts the transcript.
    for idle in [capture!("shell_monitor_idle"), capture!("monitor_idle")] {
        let pill = if idle.contains(MIXED) { MIXED } else { MONITOR };
        let contradicted = twin(
            idle,
            &format!("{pill}{HINT}"),
            &format!("{pill}\x1b[38;5;246m · esc to interrupt · ↓ to manage\x1b[39m"),
        );
        assert_unreadable(&contradicted);
    }
    // Hints in another order, or with a segment no capture shows, stay unknown.
    for changed in [
        format!("{MIXED}\x1b[38;5;246m · ↓ to manage · esc to interrupt\x1b[39m"),
        format!("{MIXED}\x1b[38;5;246m · esc to interrupt · ← for agents · ↓ to manage\x1b[39m"),
        format!("{MIXED}\x1b[38;5;246m · ← for agents · ↓ to manage\x1b[39m"),
        format!("{MIXED}\x1b[38;5;246m · esc to interrupt\x1b[39m"),
        format!("{MIXED}\x1b[38;5;246m · esc to interupt · ↓ to manage\x1b[39m"),
    ] {
        assert_unreadable(&twin(running, &busy, &changed));
    }
}
