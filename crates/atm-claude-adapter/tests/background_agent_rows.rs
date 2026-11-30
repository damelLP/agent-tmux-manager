//! More than one helper row, and helper types other than `general-purpose`,
//! in Claude Code 2.1.330's background-agent list. Every frame is a real
//! capture; each `Synthetic:` twin changes one thing and says so.
use atm_claude_adapter::screen::{
    clear_veto, inbox_survey_ready, observe_control_screen, observe_screen, staged_draft_matches,
};
use atm_core::harness_control::ControlDialog;
use atm_core::styled_screen::StyledScreen;
use atm_core::{DialogState, FreshEditorEvidence, InputState, ScreenFacts, ScreenInput, TurnState};

// Captured: Claude Code 2.1.330, 2026-11-23, sealed rig (private user and network namespace,
// canned Messages API), tmux 3.8 capture-pane -p -e -N at 120x40, sanitized. One seat whose
// first turn started two helpers, `general-purpose` and `Explore`, and no background shell.
// `TWO`: both run and the main turn has ended. `TWO_SELECTED`: after three Downs the
// selection is on the second helper. `TWO_VIEW`: that helper's own view with the keys in
// its composer.
const TWO: &str =
    include_str!("fixtures/claude_background_agent_two_helpers_120x40_2.1.330.styled.txt");
const TWO_SELECTED: &str =
    include_str!("fixtures/claude_background_agent_two_helpers_selected_120x40_2.1.330.styled.txt");
const TWO_VIEW: &str =
    include_str!("fixtures/claude_background_agent_two_helpers_view_120x40_2.1.330.styled.txt");
// Same seat after its first helper ended. `TASKS_HINT`: 0.6 s later, the footer names
// `/tasks`. `EXPLORE`: about 30 s later the hint has gone. `EXPLORE_PILL`: after a
// background shell was added, the pill counts it and the helper.
const TASKS_HINT: &str =
    include_str!("fixtures/claude_background_agent_explore_tasks_hint_120x40_2.1.330.styled.txt");
const EXPLORE: &str =
    include_str!("fixtures/claude_background_agent_explore_120x40_2.1.330.styled.txt");
const EXPLORE_PILL: &str =
    include_str!("fixtures/claude_background_agent_explore_pill_120x40_2.1.330.styled.txt");

const REFERENCE: &str = "[m1] Read: atm inbox --id m1";
const FIRST: &str = "\x1b[38;5;246m◯ general-purpose\x1b[39m";
const SECOND: &str = "\x1b[38;5;246m◯ Explore\x1b[39m";
const FIRST_TASK: &str = "\x1b[38;5;246mFixture helper task\x1b[39m";
const SECOND_TASK: &str = "\x1b[38;5;246mFixture search task\x1b[39m";
const TELEMETRY: &str = "\x1b[38;5;246m0s · ↑ 4.8k tokens\x1b[39m";

fn body(fixture: &str) -> &str {
    match fixture.split_once('\n') {
        Some((label, frame)) if label.starts_with("Captured: ") => frame,
        _ => panic!("fixture without its provenance line"),
    }
}

fn two() -> &'static str {
    body(TWO)
}

/// One change to the two-helper capture: `from` must occur exactly once.
fn twin(from: &str, to: &str) -> String {
    assert_eq!(two().matches(from).count(), 1, "not one anchor: {from:?}");
    two().replacen(from, to, 1)
}

/// The two-helper capture with its rows changed; the helpers are the last two.
fn with_rows(change: impl FnOnce(&mut Vec<String>)) -> String {
    let mut rows: Vec<String> = two()
        .trim_end_matches('\n')
        .split('\n')
        .map(str::to_owned)
        .collect();
    change(&mut rows);
    let mut text = rows.join("\n");
    text.push('\n');
    text
}

fn unread(text: &str, why: &str) {
    let input = ScreenInput::Styled(text);
    assert_eq!(observe_screen(input, None), ScreenFacts::default(), "{why}");
    let control = observe_control_screen(input, None);
    assert_eq!(control.facts, ScreenFacts::default(), "{why}");
    assert_eq!(control.dialog, ControlDialog::Unknown, "{why}");
    assert_eq!(staged_draft_matches(input, REFERENCE), None, "{why}");
    assert!(!inbox_survey_ready(input), "{why}");
}

fn ready(text: &str, why: &str) {
    let input = ScreenInput::Styled(text);
    let facts = observe_screen(input, None);
    let control = observe_control_screen(input, None);
    assert_eq!(control.facts, facts, "{why}");
    assert_eq!(
        (facts.input, facts.turn, facts.dialog, facts.fresh_editor),
        (
            InputState::Empty,
            TurnState::NotRunning,
            DialogState::None,
            FreshEditorEvidence::Unknown
        ),
        "{why}"
    );
    assert_eq!(control.dialog, ControlDialog::None, "{why}");
    assert_eq!(staged_draft_matches(input, REFERENCE), None, "{why}");
    assert!(!inbox_survey_ready(input), "{why}");
    // A message may go there; a clear may not.
    assert_eq!(
        clear_veto(input),
        Some("a background agent is still running"),
        "{why}"
    );
}

#[test]
fn real_frames_with_two_helpers_or_another_type_read_ready() {
    for (fixture, why) in [
        (TWO, "two helpers, no pill"),
        (EXPLORE, "an Explore helper, no pill"),
        (EXPLORE_PILL, "an Explore helper under the generic pill"),
    ] {
        ready(body(fixture), why);
    }
    // What the captures draw: the turn ended on the plural waiting line, each
    // helper has its own row, and the type labels are padded to one column.
    assert!(two().contains("Waiting for \x1b[1m2\x1b[0m\x1b[38;5;246m background agents to finish"));
    let screen = StyledScreen::parse(two()).unwrap();
    let rows: Vec<&str> = screen.text().lines().collect();
    assert!(rows[rows.len() - 3].starts_with("  ● main "));
    assert!(rows[rows.len() - 2].starts_with("  ◯ general-purpose  Fixture helper task "));
    assert!(rows[rows.len() - 1].starts_with("  ◯ Explore          Fixture search task "));
    assert!(body(EXPLORE).contains("◯ Explore\x1b[39m  \x1b[38;5;246mFixture search task"));
    assert!(body(EXPLORE_PILL).contains("2 background tasks\x1b[38;5;246m · ↓ to manage"));
}

#[test]
fn real_frames_with_the_keys_elsewhere_or_another_hint_stay_unread() {
    for (fixture, footer, why) in [
        (
            TWO_SELECTED,
            "  enter to view · x to stop · ctrl+x ctrl+k to stop all agents",
            "the second helper's row is selected",
        ),
        (
            TWO_VIEW,
            "  ⏵⏵ auto mode on (shift+tab to cycle) · esc to stop · ↓ to manage",
            "the second helper's view, keys in its composer",
        ),
        (
            TASKS_HINT,
            "  ⏵⏵ auto mode on (shift+tab to cycle) · /tasks to see subagents · ↓ to manage",
            "the /tasks hint just after a helper ended",
        ),
    ] {
        let frame = body(fixture);
        let screen = StyledScreen::parse(frame).unwrap();
        let rows: Vec<&str> = screen.text().lines().map(|row| row.trim_end()).collect();
        let list = if fixture == TASKS_HINT { 2 } else { 3 };
        assert_eq!(rows[rows.len() - list - 2], footer, "{why}");
        unread(frame, why);
    }
    // The second helper's view: main is hollow and grey, the first helper
    // stays passive, the viewed one is filled and bold.
    let view = StyledScreen::parse(body(TWO_VIEW)).unwrap();
    let rows: Vec<&str> = view.text().lines().collect();
    assert!(rows[rows.len() - 3].starts_with("  ◯ main"));
    assert!(rows[rows.len() - 2].starts_with("  ◯ general-purpose  "));
    assert!(rows[rows.len() - 1].starts_with("  ● Explore  "));
    let viewed = view.text().rfind("● Explore").unwrap();
    assert_eq!(view.bold_at(viewed), Some(true));
}

#[test]
fn every_cell_of_every_helper_row_must_be_passive() {
    // Synthetic: one part of the two-helper capture redrawn as Claude Code
    // draws a selected row (suggestion colour 153, telemetry in the default
    // colour) or a viewed one (bold). The text all still matches.
    for (from, to, why) in [
        (
            SECOND,
            "\x1b[38;5;153m◯ Explore\x1b[39m",
            "second label selected",
        ),
        (SECOND, "\x1b[1m◯ Explore\x1b[0m", "second label bold"),
        (SECOND, "◯ Explore", "second label in the default colour"),
        (
            FIRST,
            "\x1b[38;5;153m◯ general-purpose\x1b[39m",
            "first label selected",
        ),
        (
            SECOND_TASK,
            "\x1b[38;5;153mFixture search task\x1b[39m",
            "second description selected",
        ),
        (
            FIRST_TASK,
            "\x1b[7;38;5;246mFixture helper task\x1b[0m",
            "first description inverse",
        ),
        (
            FIRST_TASK,
            "\x1b[1;38;5;246mFixture helper task\x1b[0m",
            "first description bold",
        ),
        (
            FIRST_TASK,
            "Fixture helper task",
            "first description uncoloured",
        ),
    ] {
        unread(&twin(from, to), why);
    }
    // Both rows end in the same telemetry cells: change each row's in turn.
    assert_eq!(two().matches(TELEMETRY).count(), 2);
    let plain = "0s · ↑ 4.8k tokens";
    let first = two().replacen(TELEMETRY, plain, 1);
    unread(&first, "first telemetry in the default colour");
    let at = two().rfind(TELEMETRY).unwrap();
    let second = format!("{}{plain}{}", &two()[..at], &two()[at + TELEMETRY.len()..]);
    unread(&second, "second telemetry in the default colour");
}

#[test]
fn helper_rows_are_read_by_shape() {
    // Synthetic: other type labels Claude Code offers, read by shape, and a
    // third helper. Labels in one frame are padded to a common column.
    for label in [
        "Plan",
        "claude",
        "claude-code-guide",
        "feature-dev:code-explorer",
    ] {
        let text = twin(SECOND, &format!("\x1b[38;5;246m◯ {label}\x1b[39m"));
        ready(&text, label);
    }
    ready(
        &with_rows(|rows| rows.push(rows[rows.len() - 1].clone())),
        "three helpers",
    );
    // Synthetic: one change that is not a helper row as Claude Code draws it.
    for (text, why) in [
        (
            twin(SECOND, "\x1b[38;5;246m◯ code reviewer\x1b[39m"),
            "a label of two words",
        ),
        (twin(SECOND, "\x1b[38;5;246m◯\x1b[39m"), "no label"),
        (
            twin(SECOND, "\x1b[38;5;246m● Explore\x1b[39m"),
            "a filled marker on a helper",
        ),
        (
            twin(
                "\x1b[39m          \x1b[38;5;246mFixture search",
                "\x1b[39m \x1b[38;5;246mFixture search",
            ),
            "one space before the description",
        ),
        (twin(SECOND_TASK, ""), "no description"),
        (
            with_rows(|rows| {
                let last = rows.len() - 1;
                rows[last] = rows[last].replacen("  \x1b[38;5;246m◯", "  ├ \x1b[38;5;246m◯", 1)
            }),
            "a tree row",
        ),
        (
            with_rows(|rows| rows.push("  \x1b[38;5;246m↑ 2 more\x1b[39m".into())),
            "a row that is no helper",
        ),
        (
            with_rows(|rows| rows.insert(rows.len() - 1, String::new())),
            "a blank row between helpers",
        ),
        (
            with_rows(|rows| {
                let last = rows.len() - 1;
                rows.swap(last - 2, last)
            }),
            "main below a helper",
        ),
        (
            with_rows(|rows| {
                let last = rows.len() - 1;
                rows[last - 1] = rows[last - 1].replacen("0s · ↑ 4.8k tokens", "0s", 1)
            }),
            "the first helper without its tokens",
        ),
    ] {
        unread(&text, why);
    }
}
