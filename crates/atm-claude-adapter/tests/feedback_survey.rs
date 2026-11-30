//! Captured: Claude Code 2.1.327, 2026-11-22, tmux capture-pane -p -e -N.

use atm_claude_adapter::screen::{
    inbox_survey_ready, legacy_send_veto, legacy_submit_veto, observe_control_screen,
    observe_screen,
};
use atm_core::harness_control::ControlDialog;
use atm_core::styled_screen::StyledScreen;
use atm_core::{DialogState, FreshEditorEvidence, InputState, ScreenInput, TurnState};

const SURVEY: &str = include_str!("fixtures/claude_feedback_survey_2.1.327.styled.txt");
// Captured: Claude Code 2.1.332, 2026-11-26, private fake-API resume with
// forced survey, tmux 3.8 capture-pane -p -e -N. Only the cwd was anonymized.
const SURVEY_WITH_EFFORT: &str = include_str!("fixtures/claude_feedback_survey_2.1.332.styled.txt");
// Captured: Claude Code 2.1.332, 2026-11-27, sealed fake API; resumed after native
// idle compaction with the survey display override, tmux 3.8 capture-pane -p -e -N.
// Same pane resized from 130 to 100 columns; fixture paths and IDs anonymized in place.
const COMPACTED_130: &str =
    include_str!("fixtures/claude_feedback_survey_idle_compacted_2.1.332_130.styled.txt");
const COMPACTED_100: &str =
    include_str!("fixtures/claude_feedback_survey_idle_compacted_2.1.332_100.styled.txt");
const HEADING: &str = "How is Claude doing this session? (optional)";
const DONE: &str = "Crunched for 27s · done 12:15";

fn viewport() -> String {
    SURVEY
        .lines()
        .skip(1)
        .map(|row| match row.strip_suffix('|') {
            Some(text) => text,
            None => panic!("expected a fixture row terminator"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn survey_permissions(input: ScreenInput<'_>) -> (bool, bool, bool) {
    (
        inbox_survey_ready(input),
        legacy_send_veto(input, "1", Some(true)).is_some(),
        legacy_submit_veto(input, true).is_some(),
    )
}

fn assert_compacted_survey(frame: &str) {
    let input = ScreenInput::Styled(frame);
    let control = observe_control_screen(input, None);
    assert_eq!(control.facts, observe_screen(input, None));
    assert_eq!(control.facts.input, InputState::Empty);
    assert_eq!(control.facts.turn, TurnState::Unknown);
    assert_eq!(control.facts.fresh_editor, FreshEditorEvidence::Unknown);
    assert_eq!(survey_permissions(input), (true, true, true));
    assert_eq!(
        StyledScreen::parse(frame).map(|s| survey_permissions(ScreenInput::Plain(s.text()))),
        Ok((false, false, false))
    );
}

#[test]
fn idle_compacted_survey_allows_only_paste_at_130_columns() {
    assert_compacted_survey(COMPACTED_130);
}

#[test]
fn idle_compacted_survey_allows_only_paste_at_100_columns() {
    assert_compacted_survey(COMPACTED_100);
}

#[test]
fn idle_compacted_survey_requires_native_tail_and_clear_editor() {
    let mut failures = Vec::new();
    for (width, frame) in [(100, COMPACTED_100), (130, COMPACTED_130)] {
        // Synthetic: vary only the indicated evidence; the survey stays visible.
        let rows: Vec<_> = frame.lines().collect();
        let row = |needle: &str| rows.iter().position(|s| s.contains(needle)).unwrap();
        let marker = rows[row("Compacted while idle")..=row("false in settings.json")].join("\n");
        let mut blanked = rows.clone();
        blanked[row("Conversation compacted")..row(HEADING)].fill("");
        for (label, altered) in [
            ("draft", frame.replace("❯\u{a0}", "❯\u{a0}draft")),
            (
                "busy footer",
                frame.replace(" · ← for agents", " · esc to interrupt · ← for agents"),
            ),
            ("no completed history", blanked.join("\n")),
            (
                "uncoloured notice",
                frame.replace(&marker, &marker.replace("\x1b[38;5;246m", "")),
            ),
            (
                "changed word",
                frame.replace("Compacted while idle", "Compacted while busy"),
            ),
            (
                "later row",
                frame.replace(&marker, &format!("{marker}\nNewer transcript row")),
            ),
        ] {
            assert_ne!(altered, frame, "{width} columns: {label}");
            let got = survey_permissions(ScreenInput::Styled(&altered));
            if got != (false, true, true) {
                failures.push((width, label, got));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "unexpected survey permissions: {failures:?}"
    );
}

#[test]
fn captured_332_survey_with_effort_restores_paste_only_readiness() {
    let input = ScreenInput::Styled(SURVEY_WITH_EFFORT);
    let ordinary = observe_screen(input, None);
    assert_eq!(
        (
            ordinary.input,
            ordinary.turn,
            &ordinary.dialog,
            ordinary.fresh_editor
        ),
        (
            InputState::Empty,
            TurnState::Unknown,
            &DialogState::None,
            FreshEditorEvidence::Unknown
        ),
    );
    let control = observe_control_screen(input, None);
    assert_eq!(control.facts, ordinary);
    assert_eq!(control.dialog, ControlDialog::None);
    assert!(control.conversation);
    assert_eq!(survey_permissions(input), (true, true, true));
}

#[test]
fn survey_with_effort_requires_exact_pair_and_completed_turn() {
    // Synthetic: vary only the survey suffix, completion, input, or footer.
    let frame = SURVEY_WITH_EFFORT;
    let effort = frame
        .split_inclusive('\n')
        .find(|row| row.contains("/effort"))
        .unwrap();
    for (label, altered, want) in [
        ("no effort", frame.replace(effort, ""), (true, true, true)),
        (
            "unknown effort",
            frame.replace("/effort", "/unseen"),
            (false, false, false),
        ),
        (
            "misaligned effort",
            frame.replace(effort, &format!(" {effort}")),
            (false, false, false),
        ),
        (
            "extra row",
            frame.replace(effort, &format!("unrecognized row\n{effort}")),
            (false, false, false),
        ),
        (
            "two effort rows",
            frame.replace(effort, &effort.repeat(2)),
            (false, false, false),
        ),
        (
            "different heading",
            frame.replace(HEADING, "Some other question"),
            (false, false, false),
        ),
        (
            "different choice",
            frame.replace(": Dismiss", ": Dismis"),
            (false, false, false),
        ),
        (
            "no completion",
            frame.replace("Sautéed for 0s · done 9:16 PM", "unproven history"),
            (false, true, true),
        ),
        (
            "draft",
            frame.replace("❯\u{a0}", "❯\u{a0}0"),
            (false, true, true),
        ),
        (
            "busy footer",
            frame.replace(" · ← for agents", " · esc to interrupt · ← for agents"),
            (false, true, true),
        ),
    ] {
        assert_ne!(altered, frame, "bad mutation: {label}");
        assert_eq!(
            survey_permissions(ScreenInput::Styled(&altered)),
            want,
            "{label}"
        );
    }
    let plain = StyledScreen::parse(frame).unwrap();
    assert_eq!(
        survey_permissions(ScreenInput::Plain(plain.text())),
        (false, false, false)
    );
}

#[test]
fn captured_survey_offers_only_opt_in_inbox_paste_readiness() {
    let frame = viewport();
    let styled = ScreenInput::Styled(&frame);
    let ordinary = observe_screen(styled, None);
    assert_eq!(
        (ordinary.input, ordinary.turn, &ordinary.dialog),
        (InputState::Empty, TurnState::Unknown, &DialogState::None)
    );
    assert_eq!(observe_control_screen(styled, None).facts, ordinary);
    assert!(inbox_survey_ready(styled));

    // Synthetic: no update notice, and the original banner has scrolled away.
    let no_banner_or_notice = frame
        .lines()
        .skip(4)
        .filter(|row| !row.contains("✔ Update installed"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(inbox_survey_ready(ScreenInput::Styled(
        &no_banner_or_notice
    )));
}

#[test]
fn the_survey_veto_does_not_require_inbox_paste_readiness() {
    let frame = viewport();
    // Synthetic: these same anchored survey rows stay visible; only the named
    // condition changes, and none gives the inbox scheduler paste permission.
    for altered in [
        frame.replace(DONE, "unproven history"),
        frame.replace(
            "(shift+tab to cycle)",
            "(shift+tab to cycle) · esc to interrupt",
        ),
        frame.replacen("❯\u{a0} ", "❯\u{a0}１", 1),
    ] {
        assert_ne!(altered, frame);
        let input = ScreenInput::Styled(&altered);
        assert!(!inbox_survey_ready(input));
        assert!(legacy_send_veto(input, "1", Some(true)).is_some());
    }
    assert!(legacy_send_veto(ScreenInput::Plain(&frame), "1", Some(true)).is_none());
}

#[test]
fn survey_refuses_single_character_choices_and_leaves_fours_alone() {
    let frame = viewport();
    let input = ScreenInput::Styled(&frame);
    // A missed normalized choice or layout alias would be pasted into the survey.
    for (choices, refused) in [
        ("0123", true),
        ("０１２３", true),
        ("₀₁₂₃", true),
        ("⓪①②③", true),
        ("⁰¹²³", true),
        ("&é\"à", true),
        ("'(４4", false),
    ] {
        for choice in choices.chars() {
            assert_eq!(
                legacy_send_veto(input, &choice.to_string(), Some(true)).is_some(),
                refused,
                "{choice:?}"
            );
        }
    }
}

#[test]
fn survey_vetoes_control_keys_in_non_choice_text_only_when_paste_might_be_raw() {
    let frame = viewport();
    let input = ScreenInput::Styled(&frame);
    for text in ["note\tcontinued", "note\rcontinued", "note\ncontinued"] {
        for (bracketed, refused) in [(Some(false), true), (None, true), (Some(true), false)] {
            assert_eq!(
                legacy_send_veto(input, text, bracketed).is_some(),
                refused,
                "text={text:?}, bracketed={bracketed:?}"
            );
        }
    }
}

#[test]
fn survey_veto_refuses_a_multirow_draft_but_not_digit_prefixed_prose() {
    let frame = viewport();
    // Synthetic: vary only the captured editor, preserving the survey rows.
    for (editor, refused) in [
        ("first row\n  second row", true),
        ("1 ordinary note", false),
    ] {
        let altered = frame.replacen("❯\u{a0} ", &format!("❯\u{a0}{editor}"), 1);
        let input = ScreenInput::Styled(&altered);
        assert_eq!(
            observe_screen(input, None).input,
            InputState::Draft,
            "{editor:?}"
        );
        assert_eq!(
            (
                legacy_send_veto(input, "ordinary text", Some(true)).is_some(),
                legacy_submit_veto(input, false).is_some(),
            ),
            (refused, refused),
            "{editor:?} (send, submit)"
        );
    }
}

#[test]
fn a_displaced_header_does_not_overwrite_ordinary_facts_with_a_busy_contradiction() {
    let frame = viewport();
    // Synthetic: preserve the captured header and an empty editor, but the
    // ordinary and control observers disagree about where the header starts.
    let header = frame.lines().skip(1).take(3).collect::<Vec<_>>().join("\n");
    let editor = frame
        .lines()
        .skip(115)
        .collect::<Vec<_>>()
        .join("\n")
        .replace(
            "(shift+tab to cycle)",
            "(shift+tab to cycle) · esc to interrupt",
        );
    let frame = format!("a prior row before the banner\n{header}\n{editor}");
    let facts = observe_control_screen(ScreenInput::Styled(&frame), None).facts;
    assert_eq!(
        (facts.input, facts.turn, facts.dialog),
        (InputState::Empty, TurnState::Unknown, DialogState::None)
    );
}

#[test]
fn inbox_survey_requires_the_exact_adjacent_pair_and_completed_turn() {
    let frame = viewport();
    let old_history = frame
        .lines()
        .flat_map(|row| {
            row.contains("✔ Update installed")
                .then_some("unrecognized history row")
                .into_iter()
                .chain([row])
        })
        .collect::<Vec<_>>()
        .join("\n");
    // Synthetic: change only the named row or slot. No unfamiliar layout,
    // missing turn evidence, or user's draft grants the opt-in readiness.
    for (label, altered) in [
        (
            "different question",
            frame.replace(HEADING, "Some other question"),
        ),
        ("partial choices", frame.replace(": Dismiss", ": Dismis")),
        (
            "misaligned heading",
            frame.replace("\n\x1b[38;5;153m●", "\n \x1b[38;5;153m●"),
        ),
        (
            "misaligned choices",
            frame.replace("\n  \x1b[38;5;153m1", "\n \x1b[38;5;153m1"),
        ),
        ("old history", old_history),
        ("no completed turn", frame.replace(DONE, "unrecognized row")),
        ("running turn", frame.replace(DONE, "Cooking…")),
        (
            "busy footer",
            frame.replace(
                "(shift+tab to cycle)",
                "(shift+tab to cycle) · esc to interrupt",
            ),
        ),
        ("draft", frame.replace("❯\u{a0}", "❯\u{a0}0")),
    ] {
        assert_ne!(altered, frame, "bad mutation: {label}");
        assert!(
            !inbox_survey_ready(ScreenInput::Styled(&altered)),
            "{label}"
        );
    }
    assert!(!inbox_survey_ready(ScreenInput::Plain(&frame)));
}
