use atm_claude_adapter::screen::{
    inbox_survey_ready, observe_control_screen, observe_screen, staged_draft_matches,
};
use atm_core::harness_control::{ControlDialog, ControlScreen};
use atm_core::styled_screen::StyledScreen;
use atm_core::{DialogState, InputState, ScreenFacts, ScreenInput, TurnState};

// Captured: Claude Code not recorded, 2026-11-23, styled tmux viewport (exact flags not recorded).
// Retain the final native rows; replace the status text and artifact title.
const SHELLS_ARTIFACT: &str =
    include_str!("fixtures/claude_shells_artifact_version-not-recorded.styled.txt");
// Captured: Claude Code not recorded, 2026-11-23, styled tmux viewport (exact flags not recorded).
// Retain the final native rows and replace the status text.
const ARTIFACT_COUNT: &str =
    include_str!("fixtures/claude_artifact_count_version-not-recorded.styled.txt");
// Captured: Claude Code 2.1.332, 2026-11-26, live pane capture by org/chief.
// Retain the editor and spinner rows; anonymize the status row and title.
const BUSY_ARTIFACT_TITLE: &str =
    include_str!("fixtures/claude_artifact_busy_title_2.1.332.plain.txt");
const ARTIFACT_TITLE: &str = "Example: Artifact Review";
// Captured: Claude Code 2.1.327, 2026-11-23, styled tmux viewport (exact flags not recorded).
// Retain the final native rows and replace the status text.
const MIXED_TASKS: &str = include_str!("fixtures/claude_shells_monitors_2.1.327.styled.txt");
// Captured: Claude Code 2.1.327, 2026-11-24, tmux capture-pane -p -e of a lead seat
// with one background shell and an artifact pill; the composer is empty.
// Retain the final native rows; replace the status text and the artifact title.
const SHELL_ARTIFACT_IDLE: &str =
    include_str!("fixtures/claude_shell_artifact_idle_2.1.327.styled.txt");
// Captured: the same seat and command a moment later, with one character typed.
const SHELL_ARTIFACT_DRAFT: &str =
    include_str!("fixtures/claude_shell_artifact_draft_2.1.327.styled.txt");

// Captured: Claude Code 2.1.332, 2026-11-26, private fake-API interruption,
// tmux 3.8 capture-pane -p -e -N. Only the generated cwd was anonymized.
const INTERRUPTED: &str = include_str!("fixtures/claude_interrupted_2.1.332.styled.txt");
// Captured: Claude Code 2.1.332, 2026-11-27, private fake-API Bash tool call,
// tmux 3.8 capture-pane -p -e -N. Only the generated cwd was anonymized.
const MANUAL_ONE_SHELL_IDLE: &str =
    include_str!("fixtures/claude_one_shell_manual_idle_2.1.332.styled.txt");
const MANUAL_ONE_SHELL_BUSY: &str =
    include_str!("fixtures/claude_one_shell_manual_busy_2.1.332.styled.txt");

fn assert_empty_editor(frame: &str, turn: TurnState, dialog: ControlDialog) {
    let input = ScreenInput::Styled(frame);
    let mut want = ScreenFacts::default();
    want.input = InputState::Empty;
    want.turn = turn;
    want.dialog = DialogState::None;
    assert_eq!(observe_screen(input, None), want);
    let control = observe_control_screen(input, None);
    assert_eq!(control.facts, want);
    assert_eq!(control.dialog, dialog);
    assert!(!inbox_survey_ready(input));
    assert_eq!(staged_draft_matches(input, "/clear"), None);
}

fn assert_unreadable(input: ScreenInput<'_>) {
    assert_eq!(observe_screen(input, None), ScreenFacts::default());
    assert_eq!(
        observe_control_screen(input, None),
        ControlScreen::default()
    );
    assert!(!inbox_survey_ready(input));
    assert_eq!(staged_draft_matches(input, "/clear"), None);
}

#[test]
fn captured_interrupted_turn_leaves_idle_editor() {
    assert_empty_editor(INTERRUPTED, TurnState::NotRunning, ControlDialog::None);
    assert!(observe_control_screen(ScreenInput::Styled(INTERRUPTED), None).conversation);
}

#[test]
fn interrupted_turn_requires_native_tail_and_known_editor() {
    // Synthetic: vary the footer, exact tail, or composer of the same capture.
    let bare = replace_footer(INTERRUPTED, " · ← for agents", "");
    assert_empty_editor(&bare, TurnState::NotRunning, ControlDialog::None);
    let (body, _) = INTERRUPTED
        .trim_end_matches('\n')
        .rsplit_once('\n')
        .unwrap();
    assert_unreadable(ScreenInput::Styled(body));
    let unknown = replace_footer(INTERRUPTED, "auto mode on", "unknown mode");
    assert_unreadable(ScreenInput::Styled(&unknown));

    let tail = "  ⎿ \u{a0}Interrupted · What should Claude do instead?";
    for replacement in [
        "  ⎿  Interrupted · What should Claude do instead?",
        "  ⎿ \u{a0}Interrupted · What should Claude do next?",
        "● Quoting ⎿ \u{a0}Interrupted · What should Claude do instead?",
        "  ⎿ \u{a0}Interrupted · What should Claude do instead?\nUnhandled progress",
    ] {
        let altered = INTERRUPTED.replace(tail, replacement);
        assert_ne!(altered, INTERRUPTED);
        let facts = observe_screen(ScreenInput::Styled(&altered), None);
        assert_eq!(facts.turn, TurnState::Unknown, "{replacement:?}");
    }

    let busy = replace_footer(
        INTERRUPTED,
        " · ← for agents",
        " · esc to interrupt · ← for agents",
    );
    assert_unreadable(ScreenInput::Styled(&busy));
    let running = busy.replace(tail, "✻ Working…");
    assert_empty_editor(&running, TurnState::Running, ControlDialog::None);

    let draft = INTERRUPTED.replace("❯\u{a0}", "❯\u{a0}typed draft");
    assert_ne!(draft, INTERRUPTED);
    let facts = observe_screen(ScreenInput::Styled(&draft), None);
    assert_eq!(
        (facts.input, facts.turn),
        (InputState::Draft, TurnState::NotRunning)
    );
    let plain = StyledScreen::parse(INTERRUPTED).unwrap();
    assert_eq!(
        observe_screen(ScreenInput::Plain(plain.text()), None).input,
        InputState::Draft
    );
}

#[test]
fn captured_manual_one_shell_keeps_idle_and_busy_turns_distinct() {
    for (frame, turn) in [
        (MANUAL_ONE_SHELL_IDLE, TurnState::NotRunning),
        (MANUAL_ONE_SHELL_BUSY, TurnState::Running),
    ] {
        assert_empty_editor(frame, turn, ControlDialog::None);
        assert!(observe_control_screen(ScreenInput::Styled(frame), None).conversation);
        let plain = StyledScreen::parse(frame).unwrap();
        let facts = observe_screen(ScreenInput::Plain(plain.text()), None);
        assert_eq!((facts.input, facts.turn), (InputState::Draft, turn));
    }
}

#[test]
fn manual_one_shell_footer_is_not_turn_or_focus_evidence() {
    // Synthetic: keep the known footer and vary its optional agents hint or
    // transcript. The count and the manage hint cannot prove an ended turn.
    let idle = MANUAL_ONE_SHELL_IDLE;
    let without_agents = replace_footer(idle, " · ← for agents", "");
    assert_empty_editor(&without_agents, TurnState::NotRunning, ControlDialog::None);
    let completion = "Worked for 0s · done 7:46 AM · 1 shell still running";
    for tail in [
        "Unrecognized status",
        "Worked for 0s · done 7:46 AM\nLater status",
    ] {
        let altered = idle.replace(completion, tail);
        assert_ne!(altered, idle);
        assert_empty_editor(&altered, TurnState::Unknown, ControlDialog::Unknown);
    }
    let contradictory = replace_footer(
        idle,
        " · ← for agents",
        " · esc to interrupt · ← for agents",
    );
    assert_unreadable(ScreenInput::Styled(&contradictory));

    // Synthetic: manual plural shells, monitors and artifacts in this managed
    // layout were not captured; those forms stay unreadable.
    for (old, new) in [
        ("1 shell", "\x1b[7m1 shell\x1b[27m"),
        ("⏸ manual mode on", "⏸ plan mode on"),
        ("↓ to manage", "↓ to manage tasks"),
        ("1 shell", "01 shell"),
        ("1 shell", "2 shells"),
        ("1 shell", "1 monitor"),
        ("1 shell", "1 shell, 1 monitor"),
        ("1 shell", "1 shell · ⧉ sample"),
    ] {
        let altered = replace_footer(idle, old, new);
        assert_unreadable(ScreenInput::Styled(&altered));
    }
}

#[test]
fn captured_managed_shells_with_artifact_keeps_idle_editor_readable() {
    assert_empty_editor(SHELLS_ARTIFACT, TurnState::NotRunning, ControlDialog::None);
}

#[test]
fn captured_artifact_count_with_interrupt_keeps_running_editor_readable() {
    assert_empty_editor(ARTIFACT_COUNT, TurnState::Running, ControlDialog::None);
}

fn busy_artifact_title_with_passive_style() -> String {
    // Synthetic: apply passive styling seen on older captures, not a claim
    // about the styling of the saved 2.1.332 plain viewport.
    replace_footer(
        BUSY_ARTIFACT_TITLE,
        &format!("⧉ {ARTIFACT_TITLE}"),
        &format!("\x1b[38;5;110m⧉\x1b[39m \x1b[2m{ARTIFACT_TITLE}\x1b[22m"),
    )
}

#[test]
fn captured_busy_artifact_title_keeps_running_editor_readable() {
    assert_unreadable(ScreenInput::Plain(BUSY_ARTIFACT_TITLE));
    let frame = busy_artifact_title_with_passive_style();
    assert_empty_editor(&frame, TurnState::Running, ControlDialog::None);

    // Synthetic: a single-word title is also text, not a malformed count.
    let one_word = replace_footer(&frame, ARTIFACT_TITLE, "sample");
    assert_empty_editor(&one_word, TurnState::Running, ControlDialog::None);
}

#[test]
fn busy_artifact_title_does_not_supply_turn_evidence() {
    // Synthetic: remove the spinner but retain the exact interrupt footer.
    let frame = busy_artifact_title_with_passive_style();
    let (_, chrome) = frame.split_once('\n').expect("spinner above the editor");
    assert_empty_editor(chrome, TurnState::Unknown, ControlDialog::Unknown);
}

#[test]
fn busy_artifact_title_requires_an_exact_passive_terminal_footer() {
    // Synthetic: unknown chrome and a selected glyph/label still fail closed.
    let frame = busy_artifact_title_with_passive_style();
    let (body, _) = frame.trim_end_matches('\n').rsplit_once('\n').unwrap();
    assert_unreadable(ScreenInput::Styled(body));
    for (from, to) in [
        ("esc to interrupt", "unknown hint"),
        ("esc to interrupt", "esc to interrupt · extra hint"),
        (" · \x1b[38;5;110m⧉", "      \x1b[38;5;110m⧉"),
        ("⧉", "\x1b[7m⧉\x1b[27m"),
        ("\x1b[2mExample", "\x1b[2;7mExample"),
    ] {
        let altered = replace_footer(&frame, from, to);
        assert_unreadable(ScreenInput::Styled(&altered));
    }
}

#[test]
fn captured_shells_and_monitor_count_keeps_idle_editor_readable() {
    assert_empty_editor(MIXED_TASKS, TurnState::NotRunning, ControlDialog::None);
}

fn change_footer(frame: &str, change: impl FnOnce(&str) -> String) -> String {
    let Some((body, footer)) = frame.trim_end_matches('\n').rsplit_once('\n') else {
        panic!("expected editor rows and a footer");
    };
    let changed = change(footer);
    assert_ne!(changed, footer, "mutation did not change footer");
    format!("{body}\n{changed}\n")
}

fn replace_footer(frame: &str, from: &str, to: &str) -> String {
    change_footer(frame, |footer| footer.replacen(from, to, 1))
}

#[test]
fn artifact_footer_variants_require_styled_non_inverse_pills_in_the_final_row() {
    // Synthetic: insert a visible draft, then remove styled provenance, select
    // the glyph or label, or move the footer above a known editing hint.
    for (capture, label) in [(SHELLS_ARTIFACT, "sample"), (ARTIFACT_COUNT, "2")] {
        let frame = capture.replace("❯\u{a0}", "❯\u{a0}/clear");
        assert_eq!(
            staged_draft_matches(ScreenInput::Styled(&frame), "/clear"),
            Some(true),
        );
        let screen = StyledScreen::parse(&frame).unwrap();
        assert_unreadable(ScreenInput::Plain(screen.text()));
        for (from, to) in [
            ("⧉".to_owned(), "\x1b[7m⧉\x1b[27m".to_owned()),
            (
                format!("\x1b[38;5;246m{label}"),
                format!("\x1b[38;5;246m\x1b[7m{label}\x1b[27m"),
            ),
        ] {
            let selected = replace_footer(&frame, &from, &to);
            assert_unreadable(ScreenInput::Styled(&selected));
        }
        let nonterminal = format!("{frame}  Ctrl+Y to paste deleted text\n");
        assert_unreadable(ScreenInput::Styled(&nonterminal));
        let displaced = replace_footer(&frame, "  \x1b", "   \x1b");
        assert_unreadable(ScreenInput::Styled(&displaced));
    }
}

#[test]
fn managed_shells_with_artifact_requires_exact_segments() {
    // Synthetic: reorder or drop a segment, or let a near miss resemble a
    // legacy shell footer with a padded right-hand status column.
    for row in [
        "  ⏵⏵ auto mode on · 04 shells · ⧉ sample · ↓ to manage",
        "  ⏵⏵ auto mode on · 1 shells · ⧉ sample · ↓ to manage",
        "  ⏵⏵ auto mode on · 2 shells, 1 monitor · ⧉ sample · ↓ to manage",
        "  ⏵⏵ auto mode on · 4 shells · ⧉ sample  title · ↓ to manage",
        "  ⏵⏵ auto mode on · 4 shells · ⧉  · ↓ to manage",
        "  ⏵⏵ auto mode on · ⧉ sample · 4 shells · ↓ to manage",
        "  ⏵⏵ auto mode on · 4 shells · ⧉ sample · ↓ to manage · esc to interrupt",
        "  ⏵⏵ auto mode on · 4 shells · ⧉ sample · ← for agents · ↓ to manage",
        "  ⏵⏵ auto mode on · 4 shells · ⧉ sample",
        "  ⏵⏵ auto mode on · 4 shells      ⧉ sample",
    ] {
        let altered = change_footer(SHELLS_ARTIFACT, |_| row.to_owned());
        assert_unreadable(ScreenInput::Styled(&altered));
    }
}

#[test]
fn captured_shell_with_artifact_loses_its_hint_over_a_draft() {
    // With text in the composer the footer drops `↓ to manage` and keeps both
    // pills. A delivery's staged reference is such a draft: while this frame
    // read unknown, the paste was never submitted.
    assert_empty_editor(
        SHELL_ARTIFACT_IDLE,
        TurnState::NotRunning,
        ControlDialog::None,
    );
    let input = ScreenInput::Styled(SHELL_ARTIFACT_DRAFT);
    let mut want = ScreenFacts::default();
    want.input = InputState::Draft;
    want.turn = TurnState::NotRunning;
    want.dialog = DialogState::None;
    assert_eq!(observe_screen(input, None), want);
    let control = observe_control_screen(input, None);
    assert_eq!(control.facts, want);
    assert_eq!(control.dialog, ControlDialog::None);
    assert!(!inbox_survey_ready(input));
    assert_eq!(staged_draft_matches(input, "x"), Some(true));
    assert_eq!(staged_draft_matches(input, "y"), Some(false));
}

#[test]
fn shell_with_artifact_without_its_hint_is_read_only_over_a_draft() {
    // Synthetic: no capture shows the hint-less row over an empty composer.
    // Build it both ways: the draft removed, and the hint removed.
    let emptied = SHELL_ARTIFACT_DRAFT.replacen("❯\u{a0}x", "❯\u{a0}", 1);
    assert_ne!(emptied, SHELL_ARTIFACT_DRAFT);
    assert_unreadable(ScreenInput::Styled(&emptied));
    let unhinted = replace_footer(SHELL_ARTIFACT_IDLE, " · ↓ to manage", "");
    assert_unreadable(ScreenInput::Styled(&unhinted));

    // Synthetic: over the captured draft the row keeps its exact shape and
    // the artifact pill its styled, non-inverse glyph and label.
    for (from, to) in [
        ("⧉", "\x1b[7m⧉\x1b[27m"),
        (
            "\x1b[38;5;246msample",
            "\x1b[38;5;246m\x1b[7msample\x1b[27m",
        ),
        ("1 shell", "01 shells"),
        ("1 shell", "1 shells"),
        ("1 shell", "1 monitor"),
        ("1 shell", "2 shells, 1 monitor"),
        ("sample", "sample · esc to interrupt"),
        ("sample", "sample · ← for agents"),
        ("sample", "sample · ⧉ other"),
        ("sample", "sample  title"),
        ("⏵⏵ auto mode on", "⏸ manual mode on"),
        ("  \x1b[38;5;220m", "   \x1b[38;5;220m"),
    ] {
        let changed = replace_footer(SHELL_ARTIFACT_DRAFT, from, to);
        assert_unreadable(ScreenInput::Styled(&changed));
    }
    let screen = StyledScreen::parse(SHELL_ARTIFACT_DRAFT).unwrap();
    assert_unreadable(ScreenInput::Plain(screen.text()));
    let nonterminal = format!("{SHELL_ARTIFACT_DRAFT}  Ctrl+Y to paste deleted text\n");
    assert_unreadable(ScreenInput::Styled(&nonterminal));
}

#[test]
fn busy_cycle_artifact_footer_rejects_malformed_counts_and_segments() {
    // Synthetic: text titles are allowed, but malformed counts, duplicate
    // pills and padded status text alongside the interrupt hint still fail.
    for label in ["", "0", "02", "２", "2  ide file", "2 · ⧉ 1"] {
        let altered = replace_footer(ARTIFACT_COUNT, "m2 · ", &format!("m{label} · "));
        assert_unreadable(ScreenInput::Styled(&altered));
    }
    let padded = replace_footer(ARTIFACT_COUNT, "interrupt", "interrupt     ide file");
    assert_unreadable(ScreenInput::Styled(&padded));
}

#[test]
fn managed_mixed_counts_match_only_canonical_shell_then_monitor() {
    // Synthetic: vary both counts without changing the verified row shape.
    // The generic pill is read as well: 2.1.330 rig captures draw it in this layout.
    for counts in [
        "1 shell, 1 monitor",
        "12 shells, 3 monitors",
        "3 background tasks",
    ] {
        let altered = replace_footer(MIXED_TASKS, "2 shells, 1 monitor", counts);
        assert_empty_editor(&altered, TurnState::NotRunning, ControlDialog::None);
    }
    for counts in [
        "2 shells, 0 monitors",
        "2 shells, 1 monitors",
        "1 shells, 1 monitor",
        "2 shells, 02 monitors",
        "2 shells,1 monitor",
        "2 shells,  1 monitor",
        "1 monitor, 2 shells",
        "2 shells, 1 background agent",
    ] {
        let altered = replace_footer(MIXED_TASKS, "2 shells, 1 monitor", counts);
        assert_unreadable(ScreenInput::Styled(&altered));
    }
    let without_manage = replace_footer(MIXED_TASKS, " · ↓ to manage", "");
    assert_unreadable(ScreenInput::Styled(&without_manage));
}

fn with_history(frame: &str, history: &str) -> String {
    let Some((_, chrome)) = frame.split_once('\n') else {
        panic!("expected the history row and editor chrome");
    };
    format!("{history}\n{chrome}")
}

#[test]
fn footer_variants_do_not_supply_turn_evidence() {
    // Synthetic: the brief quotes the shell/artifact form with the native
    // interrupt hint; the saved capture is the idle form without that hint.
    let busy = replace_footer(
        SHELLS_ARTIFACT,
        " · ↓ to manage",
        " · esc to interrupt · ↓ to manage",
    );
    assert_unreadable(ScreenInput::Styled(&busy)); // contradicts real completion
    let running = with_history(&busy, "✻ Working…");
    assert_empty_editor(&running, TurnState::Running, ControlDialog::None);

    // Synthetic: this form must not confuse completed history for idle either.
    let contradictory = with_history(ARTIFACT_COUNT, "✻ Worked for 5s · done 23:00");
    assert_unreadable(ScreenInput::Styled(&contradictory));
    for frame in [&busy, SHELLS_ARTIFACT, ARTIFACT_COUNT, MIXED_TASKS] {
        assert_empty_editor(
            &with_history(frame, ""),
            TurnState::Unknown,
            ControlDialog::Unknown,
        );
    }

    // Synthetic twin of a form captured since (Claude Code 2.1.331, see
    // tests/task_pill_drafts.rs): beside a running turn the mixed pill keeps the
    // interrupt hint. This expectation was "unreadable" while no capture showed
    // it. It still proves nothing by itself: the transcript decides the turn.
    let busy_mixed = replace_footer(
        MIXED_TASKS,
        " · ↓ to manage",
        " · esc to interrupt · ↓ to manage",
    );
    assert_unreadable(ScreenInput::Styled(&busy_mixed)); // contradicts real completion
    assert_empty_editor(
        &with_history(&busy_mixed, "✻ Working…"),
        TurnState::Running,
        ControlDialog::None,
    );
    assert_empty_editor(
        &with_history(&busy_mixed, ""),
        TurnState::Unknown,
        ControlDialog::Unknown,
    );
}
