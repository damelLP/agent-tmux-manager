use atm_core::{
    harness_control::ControlDialog, styled_screen::StyledScreen, DialogState, FreshEditorEvidence,
    InputState, ScreenFacts, ScreenInput, TurnState,
};
use atm_pi_adapter::screen::{observe_control_screen, observe_screen, staged_draft_matches};

// Captured: pi version not recorded (eff-build-1 %355), 2026-11-24, tmux capture-pane -p -e by org/chief.
const CAPTURE: &str =
    include_str!("fixtures/screen_pi_clipped_history_version-not-recorded.styled.txt");
const REFERENCE: &str = "[m19] Read: atm inbox --id m19";
const HISTORY: &str = " fixture history";

fn assert_safe(text: &str, input: InputState) {
    let styled = ScreenInput::Styled(text);
    let facts = observe_screen(styled, None);
    let control = observe_control_screen(styled, None);
    assert_eq!(facts.input, input, "{facts:?}");
    assert_eq!(facts.turn, TurnState::NotRunning);
    assert_eq!(facts.dialog, DialogState::None);
    assert_eq!(facts.fresh_editor, FreshEditorEvidence::Unknown);
    assert_eq!(control.facts, facts);
    assert_eq!(control.dialog, ControlDialog::None);
}

fn assert_refused(label: &str, input: ScreenInput<'_>) {
    let facts = observe_screen(input, None);
    let control = observe_control_screen(input, None);
    for facts in [facts, control.facts] {
        assert_ne!(facts.input, InputState::Empty, "{label}: {facts:?}");
        assert_ne!(facts.turn, TurnState::NotRunning, "{label}: {facts:?}");
        assert_eq!(facts.fresh_editor, FreshEditorEvidence::Unknown, "{label}");
    }
    assert_eq!(control.dialog, ControlDialog::Unknown, "{label}");
    assert_eq!(staged_draft_matches(input, REFERENCE), None, "{label}");
}

#[test]
fn clipped_top_rule_beyond_editor_capacity_is_history() {
    assert_safe(CAPTURE, InputState::Empty);
    assert_eq!(
        staged_draft_matches(ScreenInput::Styled(CAPTURE), REFERENCE),
        None
    );
}

#[test]
fn clipped_history_allows_only_the_exact_staged_reference() {
    // Synthetic: stock CustomEditor 1.5.2 renders the same rule pair and a
    // single staged row ending in an inverse cursor. Replace only the blank
    // editor row with that rendered row's contents and retained grid padding.
    let mut rows: Vec<_> = CAPTURE.lines().map(str::to_owned).collect();
    rows[30] = format!(
        "\x1b[0m{REFERENCE}\x1b[7m \x1b[0m{}",
        " ".repeat(176 - REFERENCE.len())
    );
    let text = rows.join("\n") + "\n";
    assert_safe(&text, InputState::Draft);
    let styled = ScreenInput::Styled(&text);
    assert_eq!(staged_draft_matches(styled, REFERENCE), Some(true));
    assert_eq!(
        staged_draft_matches(styled, "[m18] Read: atm inbox --id m18"),
        Some(false)
    );
    assert_eq!(
        staged_draft_matches(styled, "atm inbox --id m19"),
        Some(false)
    );
}

// Synthetic: vary pane width/height and the distance from the leading rule to
// the footer-adjacent rule. Keep the unused viewport rows after the footer.
fn viewport(width: usize, height: usize, body_if_first_rule_were_top: usize) -> String {
    let rule = "─".repeat(width);
    let mut rows = vec![rule.as_str()];
    rows.extend(std::iter::repeat_n(
        HISTORY,
        body_if_first_rule_were_top - 2,
    ));
    rows.extend([
        rule.as_str(),
        "\x1b[7m \x1b[0m",
        rule.as_str(),
        "~/fixture",
        "5.0%/200k  fixture-model",
    ]);
    rows.resize(height, "");
    rows.join("\n") + "\n"
}

#[test]
fn clipped_history_respects_the_inclusive_editor_capacity() {
    // Independently checked on the stock renderer, including its five-row
    // floor. Each at-cap case stays refused even with a plausible last pair.
    for (width, height, max) in [(177, 34, 10), (80, 22, 6), (62, 15, 5)] {
        let at_cap = viewport(width, height, max);
        assert_refused("at cap", ScreenInput::Styled(&at_cap));
        assert_safe(&viewport(width, height, max + 1), InputState::Empty);
    }
}

#[test]
fn clipped_history_cannot_skip_an_intervening_editor_border() {
    // Synthetic: another possible editor top could make the apparent top part
    // of a draft. For all variants keep a nonempty body with an exact-looking
    // reference after the apparent top, not just a blank row.
    let mut rows: Vec<_> = CAPTURE.lines().map(str::to_owned).collect();
    rows[30] = format!("\x1b[0m{REFERENCE}\x1b[7m \x1b[0m");
    for prior in [
        "─".repeat(177),
        format!("── ⠋ Working {}", "─".repeat(164)),
        format!("── ↑ 2 more {}", "─".repeat(165)),
        "─ ↑ 2 mo...".to_owned(),
    ] {
        rows[25] = prior;
        let text = rows.join("\n") + "\n";
        assert_refused("intervening rule", ScreenInput::Styled(&text));
    }
}

#[test]
fn clipped_history_requires_the_first_visible_row() {
    // Synthetic: same extra rule but wholly on-screen, not clipped history.
    let mut rows: Vec<_> = CAPTURE.lines().collect();
    rows.swap(0, 1);
    let text = rows.join("\n") + "\n";
    assert_refused("interior orphan", ScreenInput::Styled(&text));
}

#[test]
fn clipped_history_does_not_admit_multiline_or_menu() {
    // Synthetic: swapped or extended editor body and menu variants.
    for body in [
        vec![" unfinished draft", REFERENCE],
        vec!["a wrapped draft ", REFERENCE],
        vec!["confirm action · enter select · esc cancel"],
    ] {
        let mut rows: Vec<_> = CAPTURE.lines().collect();
        rows.splice(30..31, body);
        let text = rows.join("\n") + "\n";
        assert_refused("multiline/menu", ScreenInput::Styled(&text));
    }
    let mut rows: Vec<_> = CAPTURE.lines().collect();
    let working = format!("── ⠋ Working {}", "─".repeat(164));
    rows[29] = &working;
    let text = rows.join("\n") + "\n";
    assert_refused("Working candidate", ScreenInput::Styled(&text));
    let mut rows: Vec<_> = CAPTURE.lines().collect();
    rows.insert(32, " autocomplete choice");
    let text = rows.join("\n") + "\n";
    assert_refused("autocomplete", ScreenInput::Styled(&text));
}

#[test]
fn clipped_history_does_not_prove_plain_narrow_or_malformed_frames() {
    // Synthetic: strip styles, use an unqualified narrow width, lose the
    // footer, substitute a malformed footer, or insert an unsupported control.
    let plain = StyledScreen::parse(CAPTURE).unwrap();
    let plain = plain
        .text()
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    assert_refused("Plain", ScreenInput::Plain(&plain));
    let narrow = viewport(28, 34, 15);
    assert_refused("narrow", ScreenInput::Styled(&narrow));
    let partial = CAPTURE.trim_end_matches('\n');
    assert_refused("incomplete last row", ScreenInput::Styled(partial));
    let (before_footer, _) = partial.rsplit_once('\n').unwrap();
    for (label, text) in [
        ("lost footer", before_footer.to_owned()),
        (
            "damaged footer",
            format!("{before_footer}\n0.0%/?  fixture-model\n"),
        ),
        ("unsupported control", format!("\x1b[31X{CAPTURE}")),
    ] {
        let input = ScreenInput::Styled(&text);
        assert_eq!(
            observe_screen(input, None),
            ScreenFacts::default(),
            "{label}"
        );
        assert_refused(label, input);
    }
}
