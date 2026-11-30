use atm_claude_adapter::screen::{
    inbox_survey_ready, observe_control_screen, observe_screen, staged_draft_matches,
};
use atm_core::harness_control::ControlDialog;
use atm_core::{DialogState, FreshEditorEvidence, InputState, ScreenFacts, ScreenInput, TurnState};

// Captured: Claude Code 2.1.330, 2026-11-22, plain tmux viewport (sanitized; exact capture flags not recorded).
const FRAME: &str = include_str!("fixtures/claude_artifact_footer_2.1.330.txt");
const MODE: &str = "  ⏵⏵ auto mode on (shift+tab to cycle)";
const PILL: &str = " · ⧉ samplex";
const DRAFT: &str = "Sample text shown in the draft area";
const DONE: &str = "✻ Sautéed for 1s · done 23:28";
const REFERENCE: &str = "[m1] Read: atm inbox --id m1";

// Synthetic: reconstruct the passive renderer's attributes, not the incident's
// unknown attributes. Only the label is faint; the glyph is colored.
fn passive(frame: &str, label: &str) -> String {
    assert!(frame.contains(PILL));
    frame.replace(
        PILL,
        &format!(" · \x1b[38;5;110m⧉\x1b[39m \x1b[2m{label}\x1b[22m"),
    )
}

fn assert_facts(text: &str, input: InputState, turn: TurnState, dialog: ControlDialog) {
    let styled = ScreenInput::Styled(text);
    let want = (input, turn, DialogState::None, FreshEditorEvidence::Unknown);
    let ordinary = observe_screen(styled, None);
    assert_eq!(
        (
            ordinary.input,
            ordinary.turn,
            ordinary.dialog.clone(),
            ordinary.fresh_editor
        ),
        want,
    );
    let control = observe_control_screen(styled, None);
    assert_eq!(control.facts, ordinary);
    assert_eq!(control.dialog, dialog);
}

#[test]
fn captured_gray_artifact_preserves_idle_editor_facts() {
    // Captured: Claude Code 2.1.330, 2026-11-23, tmux capture-pane -e by
    // org/chief (sanitized: status line replaced). Only the final rows are retained.
    let frame = include_str!("fixtures/claude_artifact_footer_styled_2.1.330.txt");
    assert_facts(
        frame,
        InputState::Empty,
        TurnState::NotRunning,
        ControlDialog::None,
    );
}

#[test]
fn passive_artifact_preserves_editor_facts() {
    let bare = FRAME.replace(PILL, "");
    let faint = passive(FRAME, "samplex");
    let partly_faint = faint.replace("samplex", "sam\x1b[22mplex");
    // A Styled read checks inverse, not whether the label is uniformly faint.
    // Readers without styled capture provenance still take the Plain path.
    for frame in [bare, faint, partly_faint, FRAME.to_owned()] {
        assert_facts(
            &frame,
            InputState::Draft,
            TurnState::NotRunning,
            ControlDialog::None,
        );
        assert!(!inbox_survey_ready(ScreenInput::Styled(&frame)));
    }
}

#[test]
fn passive_artifact_retains_independent_input_and_turn_evidence() {
    // Synthetic: alter composer and transcript evidence independently of the pill.
    for (frame, input, turn, dialog) in [
        (
            FRAME.replace(DRAFT, ""),
            InputState::Empty,
            TurnState::NotRunning,
            ControlDialog::None,
        ),
        (
            FRAME.replace(DRAFT, "\x1b[2mSynthetic suggestion\x1b[22m"),
            InputState::Empty,
            TurnState::NotRunning,
            ControlDialog::None,
        ),
        (
            FRAME.replace(DONE, "✻ Julienning…"),
            InputState::Draft,
            TurnState::Running,
            ControlDialog::None,
        ),
        (
            FRAME.replace(DONE, ""),
            InputState::Draft,
            TurnState::Unknown,
            ControlDialog::Unknown,
        ),
    ] {
        for text in [frame.replace(PILL, ""), passive(&frame, "samplex")] {
            assert_facts(&text, input, turn, dialog.clone());
            assert!(!inbox_survey_ready(ScreenInput::Styled(&text)));
        }
    }
}

#[test]
fn passive_artifact_neither_grants_nor_suppresses_staging_or_survey_evidence() {
    // Synthetic: the inbox reference is typed, not a suggestion; surveying
    // is independently supported only with the complete survey and empty input.
    let staged = FRAME.replace(DRAFT, REFERENCE);
    let survey = FRAME.replace(DRAFT, "").replace(
        &format!("{DONE}\n\n"),
        &format!("{DONE}\n● How is Claude doing this session? (optional)\n  1: Bad    2: Fine   3: Good   0: Dismiss\n"),
    );
    for text in [staged.replace(PILL, ""), passive(&staged, "samplex")] {
        let input = ScreenInput::Styled(&text);
        assert_eq!(staged_draft_matches(input, REFERENCE), Some(true));
        assert_eq!(
            staged_draft_matches(input, "different reference"),
            Some(false)
        );
        assert!(!inbox_survey_ready(input));
    }
    for text in [survey.replace(PILL, ""), passive(&survey, "samplex")] {
        assert_facts(
            &text,
            InputState::Empty,
            TurnState::Unknown,
            ControlDialog::Unknown,
        );
        let input = ScreenInput::Styled(&text);
        assert!(inbox_survey_ready(input));
        assert_eq!(staged_draft_matches(input, REFERENCE), None);
    }
}

#[test]
fn passive_artifact_label_is_opaque() {
    // Synthetic: multiword Unicode stem, decimal count, elided label.
    let bare = FRAME.replace(PILL, "");
    let bare = ScreenInput::Styled(&bare);
    for label in ["Résumé 設計", "2", "A longer artifact titl…"] {
        // Retained grid spaces after SGR reset are not part of the label.
        let decorated = passive(FRAME, label).replace("\x1b[22m\n", "\x1b[22m   \n");
        let decorated = ScreenInput::Styled(&decorated);
        assert_eq!(
            observe_screen(decorated, None),
            observe_screen(bare, None),
            "{label}"
        );
        assert_eq!(
            observe_control_screen(decorated, None),
            observe_control_screen(bare, None),
            "{label}"
        );
    }
}

fn assert_unknown(input: ScreenInput<'_>, case: &str) {
    assert_eq!(
        observe_screen(input, None),
        ScreenFacts::default(),
        "{case}"
    );
    let control = observe_control_screen(input, None);
    assert_eq!(control.facts, ScreenFacts::default(), "{case}");
    assert_eq!(control.dialog, ControlDialog::Unknown, "{case}");
    assert!(!inbox_survey_ready(input), "{case}");
    assert_eq!(staged_draft_matches(input, DRAFT), None, "{case}");
}

#[test]
fn ambiguous_artifact_remains_unknown() {
    let frame = passive(FRAME, "samplex");
    assert_unknown(ScreenInput::Plain(FRAME), "plain only");
    // Synthetic: each mutation removes one piece of the passive footer proof.
    for (case, from, to) in [
        ("inverse glyph", "⧉", "\x1b[7m⧉\x1b[27m"),
        ("inverse label", "samplex", "\x1b[7msamplex\x1b[27m"),
        ("missing label", "samplex", ""),
        ("bad margin", MODE, MODE.trim_start()),
        (
            "three-space margin",
            MODE,
            "   ⏵⏵ auto mode on (shift+tab to cycle)",
        ),
        ("wrong mode", MODE, "  ⏸ manual mode on"),
        (
            "extra interrupt segment",
            "samplex",
            "samplex · esc to interrupt",
        ),
        ("extra companion pill", "samplex", "samplex · 1 shell"),
        ("extra glyph", "samplex", "samplex ⧉"),
        ("internal double space", "samplex", "sample  title"),
        ("extra Unicode whitespace", "samplex", "samplex\u{a0}"),
        ("wrapped", "samplex", "sam\n  plex"),
    ] {
        assert!(frame.contains(from), "{case}: no mutation");
        assert_unknown(ScreenInput::Styled(&frame.replacen(from, to, 1)), case);
    }
    let footer = frame.lines().last().unwrap();
    let body = frame.strip_suffix(&format!("{footer}\n")).unwrap();
    for (case, row) in [
        ("missing delimiter", footer.replacen(" · ", " ", 1)),
        (
            "compact double space after glyph",
            footer.replace("\x1b[39m ", "\x1b[39m  "),
        ),
        (
            "padded artifact in right column",
            footer.replacen(" · ", "     ", 1),
        ),
        ("padded right IDE pill", format!("{footer}      ide file")),
        (
            "IDE indicator in right column",
            format!("{MODE}      ⧉ In example"),
        ),
        ("extra terminal row", format!("{footer}\n  unexpected hint")),
        (
            "deleted-text hint after pill",
            format!("{footer}\n  Ctrl+Y to paste deleted text"),
        ),
        ("duplicated footer", format!("{footer}\n{footer}")),
    ] {
        assert_ne!(row, footer, "{case}: no mutation");
        assert_unknown(ScreenInput::Styled(&format!("{body}{row}\n")), case);
    }
    // Synthetic: Plain must not fall back to treating ⧉ as a right notice.
    for (case, row) in [
        ("plain padded artifact", format!("{MODE}     ⧉ samplex")),
        (
            "plain pill followed by padded IDE",
            format!("{MODE}{PILL}      ide file"),
        ),
        (
            "plain padded artifact and IDE",
            format!("{MODE}      ⧉ samplex      ide file"),
        ),
        (
            "plain padded IDE indicator",
            format!("{MODE}      ⧉ In example"),
        ),
    ] {
        assert_unknown(ScreenInput::Plain(&format!("{body}{row}\n")), case);
    }
    // Synthetic: the launch header lets the lifecycle reader recognize bare
    // manual mode, so the padded notice must not fall through to that read.
    let manual = format!(
        " ▐▛███▛█   Claude Code v2.1.330\n▝▜██████▀  Fixture model\n ▝▝   ▝▝   ~\n{body}  ⏸ manual mode on      ⧉ In example\n"
    );
    assert_unknown(ScreenInput::Styled(&manual), "styled padded manual");
    assert_unknown(ScreenInput::Plain(&manual), "plain padded manual");

    // Neither a second pill nor a bare mode row may turn the old pill into
    // the opaque status slot when that slot was previously empty.
    let without_status = body.lines().take(37).collect::<Vec<_>>().join("\n");
    for last in [MODE, footer] {
        assert_unknown(
            ScreenInput::Styled(&format!("{without_status}\n{footer}\n{last}\n")),
            "artifact before the terminal footer",
        );
    }
    let no_lower = frame
        .lines()
        .enumerate()
        .filter_map(|(index, row)| (index != 36).then_some(row))
        .collect::<Vec<_>>()
        .join("\n");
    assert_unknown(ScreenInput::Styled(&no_lower), "missing second rail");
    assert_unknown(
        ScreenInput::Styled(&format!("{footer}\n{body}")),
        "history only",
    );
}

#[test]
fn selected_artifact_cannot_fall_back_to_a_completion_menu() {
    // Synthetic: insert an above-editor /clear completion. The selected
    // artifact still owns focus, so even an exact draft must not be stageable.
    let menu = FRAME
        .replace(DRAFT, "/clear")
        .replace(&format!("{DONE}\n\n"), "  ❯ /clear  Clear conversation\n");
    let bare = menu.replace(PILL, "");
    assert_eq!(
        staged_draft_matches(ScreenInput::Styled(&bare), "/clear"),
        Some(true)
    );
    let selected = passive(&menu, "\x1b[7msamplex\x1b[27m");
    for text in [selected.clone(), selected.replace(" · ", "     ")] {
        let input = ScreenInput::Styled(&text);
        assert_eq!(staged_draft_matches(input, "/clear"), None);
        assert_eq!(
            observe_control_screen(input, None).dialog,
            ControlDialog::Unknown
        );
    }
}

#[test]
fn earlier_artifact_footer_vetoes_lifecycle_freshness() {
    // Synthetic: a former editor row before an otherwise fresh launch header.
    let fresh = format!(
        " ▐▛███▛█   Claude Code v2.1.330\n▝▜██████▀  Fixture model\n ▝▝   ▝▝   ~\n{}",
        FRAME.replace(DONE, "").replace(DRAFT, "").replace(PILL, "")
    );
    let control = |frame| observe_control_screen(ScreenInput::Styled(frame), None);
    assert_eq!(
        control(&fresh).facts.fresh_editor,
        FreshEditorEvidence::Present
    );
    let old_footer = passive(&format!("{MODE}{PILL}"), "samplex");
    let earlier = format!("{old_footer}\n{fresh}");
    let observed = control(&earlier);
    assert_eq!(observed.facts.fresh_editor, FreshEditorEvidence::Unknown);
    assert_eq!(observed.facts.input, InputState::Empty);
    assert_eq!(observed.dialog, ControlDialog::None);
}
