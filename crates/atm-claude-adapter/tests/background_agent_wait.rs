//! Claude Code 2.1.330's background-agent list under a task pill: a helper
//! runs while the main turn has ended. Every frame is a real capture; each
//! `Synthetic:` twin changes one anchor, field or attribute and says so. The
//! selection and helper-view captures were taken before the seat had a shell,
//! so they show no pill; `background_agent_list.rs` reads the list without one.
use atm_claude_adapter::screen::{
    clear_veto, inbox_survey_ready, observe_control_screen, observe_screen, staged_draft_matches,
};
use atm_core::harness_control::ControlDialog;
use atm_core::styled_screen::StyledScreen;
use atm_core::{DialogState, FreshEditorEvidence, InputState, ScreenFacts, ScreenInput, TurnState};

// Captured: Claude Code 2.1.330, 2026-11-23, tmux capture-pane -p -e -N of an idle lead pane (bottom 12 rows), sanitized.
const LEAD: &str = include_str!("fixtures/claude_background_agent_wait_2.1.330.styled.txt");
// Captured: Claude Code 2.1.330, 2026-11-23, sealed rig (private user and network namespace,
// canned Messages API), tmux 3.8 capture-pane -p -e -N at 120x40, sanitized. After Down: the
// selection sits on the main row, then on the helper's row.
const MAIN_SELECTED: &str =
    include_str!("fixtures/claude_background_agent_main_selected_120x40_2.1.330.styled.txt");
const CHILD_SELECTED: &str =
    include_str!("fixtures/claude_background_agent_child_selected_120x40_2.1.330.styled.txt");
// Same rig. Enter on the helper's row shows its transcript; Escape then returns the
// keys to the composer, which now addresses the helper.
const CHILD_VIEW_SELECTED: &str =
    include_str!("fixtures/claude_background_agent_child_view_selected_120x40_2.1.330.styled.txt");
const CHILD_VIEW: &str =
    include_str!("fixtures/claude_background_agent_child_view_120x40_2.1.330.styled.txt");

// Same rig, a later moment: the seat also has one background shell. The pill
// counts the shell and the helper together; the helper has not used a tool
// yet, so its tokens carry the up arrow. `TASKS` is idle, `MAIN_RUNNING` is a
// main turn in flight, `FINISHED` is just after the helper ended.
const TASKS: &str =
    include_str!("fixtures/claude_background_agent_wait_tasks_120x40_2.1.330.styled.txt");
const MAIN_RUNNING: &str =
    include_str!("fixtures/claude_background_agent_main_running_120x40_2.1.330.styled.txt");
const FINISHED: &str =
    include_str!("fixtures/claude_background_agent_finished_120x40_2.1.330.styled.txt");
// A second run of the same rig. `STAGED`: atm's own reference pasted into the
// composer; with a draft there Claude Code drops `↓ to manage`. `RUNNING_DRAFT`:
// a draft typed while a main turn runs; the interrupt hint is gone too.
// `PILL_FOCUSED`: after one Down the pill itself has the focus (drawn inverse,
// `enter to view tasks`) while both list rows still look passive.
const STAGED: &str =
    include_str!("fixtures/claude_background_agent_staged_120x40_2.1.330.styled.txt");
const RUNNING_DRAFT: &str =
    include_str!("fixtures/claude_background_agent_running_draft_120x40_2.1.330.styled.txt");
const PILL_FOCUSED: &str =
    include_str!("fixtures/claude_background_agent_pill_focused_120x40_2.1.330.styled.txt");
// A third run, on the daemon before the clear veto: `atm agent clear` pasted `/clear`
// beside the running helper. `CLEAR_STAGED` is what it left on the seat.
const CLEAR_STAGED: &str =
    include_str!("fixtures/claude_background_agent_clear_staged_120x40_2.1.330.styled.txt");

const REFERENCE: &str = "[m1] Read: atm inbox --id m1";
const PILL: &str = "3 shells";
const MAIN: &str = "  \x1b[1m● main\x1b[0m";
const CHILD: &str = "  \x1b[38;5;246m◯ general-purpose\x1b[39m";
const DESCRIPTION: &str = "Fixture helper description";
const TELEMETRY: &str = "3s · ↓ 47.9k tokens";
const WAITING: &str = "\x1b[38;5;246m✻\x1b[39m \x1b[38;5;246mWaiting for \x1b[1m1\x1b[0m\x1b[38;5;246m background agent to finish\x1b[39m";
const FOOTER_TAIL: &str = " · ↓ to manage";

fn body(fixture: &str) -> &str {
    match fixture.split_once('\n') {
        Some((label, frame)) if label.starts_with("Captured: ") => frame,
        _ => panic!("fixture without its provenance line"),
    }
}

fn lead() -> &'static str {
    body(LEAD)
}

/// One change to the lead capture: `from` must occur exactly once.
fn twin(from: &str, to: &str) -> String {
    assert_eq!(lead().matches(from).count(), 1, "not one anchor: {from:?}");
    lead().replacen(from, to, 1)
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

fn editor_read(text: &str, why: &str) {
    let facts = observe_screen(ScreenInput::Styled(text), None);
    assert_eq!(
        (facts.input, facts.dialog),
        (InputState::Empty, DialogState::None),
        "{why}"
    );
    assert!(!inbox_survey_ready(ScreenInput::Styled(text)), "{why}");
}

#[test]
fn captured_counted_list_exposes_the_editor() {
    editor_read(lead(), "the capture");
    // The measured render: bold main in the default colour, the helper's
    // marker and name in indexed grey.
    let screen = StyledScreen::parse(lead()).unwrap();
    let main = screen.text().find("● main").unwrap();
    let child = screen.text().find("◯ general-purpose").unwrap();
    assert_eq!(screen.bold_at(main), Some(true));
    assert_eq!(screen.foreground_index_at(main), Some(None));
    assert_eq!(screen.bold_at(child), Some(false));
    assert_eq!(screen.faint_at(child), Some(false));
    assert_eq!(screen.foreground_index_at(child), Some(Some(246)));
}

#[test]
fn counted_list_accepts_the_shapes_claude_code_draws() {
    // Synthetic: values vary by shape. Counts are the bundle's `1 shell` /
    // `N shells`; elapsed is its `Ns`, `Nm Ns`, `Nh Nm Ns` or `Nd Nh Nm`.
    for (from, to) in [
        (PILL, "1 shell"),
        (PILL, "4 shells"),
        (PILL, "12 shells"),
        (TELEMETRY, "0s · ↓ 47.9k tokens"),
        (TELEMETRY, "59s · ↓ 7 tokens"),
        (TELEMETRY, "1m 0s · ↓ 1.0k tokens"),
        (TELEMETRY, "29m 29s · ↓ 238.2k tokens"),
        (TELEMETRY, "1h 2m 3s · ↓ 999 tokens"),
        (TELEMETRY, "2d 3h 4m · ↓ 47.9k tokens"),
        (DESCRIPTION, "Checking 3 things · really"),
        (DESCRIPTION, "x"),
        // The hint is chrome: Claude Code drops it when the composer holds
        // text (the staged capture below). It is not tied to the editor here.
        (FOOTER_TAIL, ""),
        // Another helper type; `background_agent_rows.rs` has the real frames.
        (CHILD, "  \x1b[38;5;246m◯ Explore\x1b[39m"),
    ] {
        editor_read(&twin(from, to), &format!("{from:?} → {to:?}"));
    }
    // Synthetic: the capture's helper row twice, as a second helper.
    let rows: Vec<&str> = lead().trim_end_matches('\n').split('\n').collect();
    let two = format!("{}\n{}\n", rows.join("\n"), rows[rows.len() - 1]);
    editor_read(&two, "a second helper row");
}

#[test]
fn real_selection_and_helper_view_frames_stay_unread() {
    for (fixture, why) in [
        (MAIN_SELECTED, "selection on the main row"),
        (CHILD_SELECTED, "selection on the helper's row"),
        (CHILD_VIEW_SELECTED, "helper's view, selection in the list"),
        (CHILD_VIEW, "helper's view, keys in its composer"),
    ] {
        unread(body(fixture), why);
    }
    // What the captures draw, so the twins below copy real attributes: the
    // pointer and the selected row use the suggestion colour, index 153.
    let selected = StyledScreen::parse(body(CHILD_SELECTED)).unwrap();
    let row = selected.text().find("❯ ◯ general-purpose").unwrap();
    assert_eq!(selected.foreground_index_at(row), Some(Some(153)));
    assert_eq!(
        selected.foreground_index_at(row + "❯ ".len()),
        Some(Some(153))
    );
    let main = StyledScreen::parse(body(MAIN_SELECTED)).unwrap();
    let row = main.text().find("❯ ● main").unwrap() + "❯ ".len();
    assert_eq!(main.foreground_index_at(row), Some(Some(153)));
    assert_eq!(main.bold_at(row), Some(true));
    // The helper's view: main is hollow and grey, the helper bold.
    let view = StyledScreen::parse(body(CHILD_VIEW)).unwrap();
    assert!(view.text().contains("\n  ◯ main"));
    let helper = view.text().find("● general-purpose").unwrap();
    assert_eq!(view.bold_at(helper), Some(true));
    assert_eq!(view.foreground_index_at(helper), Some(None));
}

#[test]
fn the_colours_alone_refuse_a_selected_or_viewed_row() {
    // Synthetic: the capture's text with one row's attributes changed to a
    // render Claude Code draws for selection (153) or view (bold), or to a
    // colour it does not draw at all. The text anchors all still match.
    for (from, to, why) in [
        (CHILD, "  ◯ general-purpose", "helper in the default colour"),
        (
            CHILD,
            "  \x1b[38;5;153m◯ general-purpose\x1b[39m",
            "helper in the suggestion colour",
        ),
        (
            CHILD,
            "  \x1b[38;5;245m◯ general-purpose\x1b[39m",
            "another grey",
        ),
        (
            CHILD,
            "  \x1b[90m◯ general-purpose\x1b[39m",
            "a basic colour",
        ),
        (
            CHILD,
            "  \x1b[38;2;148;148;148m◯ general-purpose\x1b[39m",
            "a direct colour",
        ),
        (
            CHILD,
            "  \x1b[38;5;246m◯ \x1b[39mgeneral-purpose",
            "only the marker grey",
        ),
        (
            CHILD,
            "  \x1b[1;38;5;246m◯ general-purpose\x1b[0m",
            "bold helper",
        ),
        (
            CHILD,
            "  \x1b[2;38;5;246m◯ general-purpose\x1b[0m",
            "faint helper",
        ),
        (
            CHILD,
            "  \x1b[7;38;5;246m◯ general-purpose\x1b[0m",
            "inverse helper",
        ),
        (MAIN, "  ● main", "main not bold"),
        (
            MAIN,
            "  \x1b[1m\x1b[38;5;153m● main\x1b[0m",
            "main in the suggestion colour",
        ),
        (MAIN, "  \x1b[1;38;5;246m● main\x1b[0m", "main in grey"),
        (
            MAIN,
            "  \x1b[1;38;5;153m●\x1b[39m main\x1b[0m",
            "coloured marker",
        ),
        (MAIN, "  \x1b[1;2m● main\x1b[0m", "faint main"),
        (MAIN, "  \x1b[1;7m● main\x1b[0m", "inverse main"),
        (MAIN, "  \x1b[1m● \x1b[22mmain\x1b[0m", "half-bold main"),
    ] {
        unread(&twin(from, to), why);
    }
}

#[test]
fn main_in_a_colour_without_an_index_reads_as_the_default() {
    // Synthetic: the limit of the indexed-foreground read. A basic or direct
    // colour on the main row is not told from the default. Claude Code's
    // 256-colour render, which the grey helper proves, draws neither.
    for to in [
        "  \x1b[1;31m● main\x1b[0m",
        "  \x1b[1;38;2;177;185;249m● main\x1b[0m",
    ] {
        editor_read(&twin(MAIN, to), to);
    }
}

#[test]
fn counted_list_is_only_the_exact_styled_suffix() {
    let plain = StyledScreen::parse(lead()).unwrap();
    assert_eq!(
        observe_screen(ScreenInput::Plain(plain.text()), None),
        ScreenFacts::default()
    );
    let child_row = lead().lines().last().unwrap();
    // Synthetic: one text anchor or field of the capture changed.
    for (from, to) in [
        (PILL, "0 shells"),
        (PILL, "04 shells"),
        (PILL, "1 shells"),
        (PILL, "2 shell"),
        (PILL, "shells"),
        (PILL, "1 monitor"),
        (PILL, "3 shells\x1b[38;5;246m · ← for agents"),
        (PILL, "3 shells\x1b[38;5;246m · esc to stop"),
        (PILL, "3 shells\x1b[38;5;246m · /tasks to see subagents"),
        ("↓ to manage", "↓ to manage more"),
        (" · ↓ to manage", " · enter to view tasks"),
        (" · ↓ to manage", " · ↓ to resume subagent"),
        ("  \x1b[38;5;220m⏵⏵", "   \x1b[38;5;220m⏵⏵"),
        ("⏵⏵ auto mode on", "⏸ manual mode on"),
        ("\n\n  \x1b[1m", "\n  \x1b[1m"),
        ("\n\n  \x1b[1m", "\n\n\n  \x1b[1m"),
        (MAIN, "\x1b[38;5;153m❯\x1b[39m \x1b[1m● main\x1b[0m"),
        (MAIN, "  \x1b[1m◯ main\x1b[0m"),
        (MAIN, "  \x1b[1m● mainx\x1b[0m"),
        (
            CHILD,
            "\x1b[38;5;153m❯\x1b[39m \x1b[38;5;246m◯ general-purpose\x1b[39m",
        ),
        (CHILD, "  \x1b[38;5;246m● general-purpose\x1b[39m"),
        (CHILD, "   \x1b[38;5;246m◯ general-purpose\x1b[39m"),
        (DESCRIPTION, ""),
        (TELEMETRY, "3 · ↓ 47.9k tokens"),
        (TELEMETRY, "3s ·"),
        (TELEMETRY, "3s"),
        (TELEMETRY, "3s · ↓"),
        (TELEMETRY, "3s · ↑"),
        (TELEMETRY, "3s · ↓ 47.9k"),
        (TELEMETRY, "3s · ↓ 47.95k tokens"),
        (TELEMETRY, "3s · ↓ k tokens"),
        (TELEMETRY, "3s · ↓ 47.9k tokens extra"),
        (TELEMETRY, "03s · ↓ 47.9k tokens"),
        (TELEMETRY, "1h 2m · ↓ 47.9k tokens"),
        (TELEMETRY, "2m · ↓ 47.9k tokens"),
        (TELEMETRY, "1m 2s 3s · ↓ 47.9k tokens"),
        (TELEMETRY, "1d 2h 3m 4s · ↓ 47.9k tokens"),
        (TELEMETRY, "3x · ↓ 47.9k tokens"),
        (TELEMETRY, "idle · ↓ 47.9k tokens"),
        ("❯\u{a0}", "? "),
    ] {
        unread(&twin(from, to), &format!("{from:?} → {to:?}"));
    }
    // Synthetic: rows missing, repeated or out of order.
    let suffix = format!("{MAIN}{}\n{child_row}\n", " ".repeat(101));
    let prefix = lead().strip_suffix(&suffix).unwrap();
    for (text, why) in [
        (format!("{prefix}{child_row}\n"), "no main row"),
        (format!("{prefix}{child_row}\n{MAIN}\n"), "rows swapped"),
        (format!("{prefix}{MAIN}\n"), "no helper row"),
        (format!("{}\n  unexpected tail\n", lead()), "a row below"),
        (
            lead().lines().skip(6).collect::<Vec<_>>().join("\n"),
            "no composer",
        ),
    ] {
        unread(&text, why);
    }
}

#[test]
fn counted_list_in_scrollback_does_not_own_the_editor() {
    // Synthetic: the same list, now history above a finished turn and an
    // ordinary footer. It must not hold delivery.
    let (history, editor) = lead().split_once("\x1b[38;5;244m─").unwrap();
    let rows: Vec<&str> = lead().lines().collect();
    let list = rows[rows.len() - 4..].join("\n");
    let ordinary = editor.rsplit_once("\n\n  \x1b[1m").unwrap().0.replace(
        " · \x1b[38;5;44m3 shells\x1b[38;5;246m · ↓ to manage",
        " (shift+tab to cycle)",
    );
    let text = format!(
        "{list}\n{history}✻ Brewed for 19s · done 1000 tokens\n\x1b[38;5;244m─{ordinary}\n"
    );
    let control = observe_control_screen(ScreenInput::Styled(&text), None);
    assert_eq!(control.facts.input, InputState::Empty);
    assert_eq!(control.facts.turn, TurnState::NotRunning);
    assert_eq!(control.dialog, ControlDialog::None);
}

/// The lead capture without its blank, main and helper rows: the same footer,
/// now the last row. Synthetic: Claude Code draws this when no list is shown.
fn without_list(frame: &str) -> String {
    let rows: Vec<&str> = frame.trim_end_matches('\n').split('\n').collect();
    let mut text = rows[..rows.len() - 3].join("\n");
    text.push('\n');
    text
}

fn read(text: &str) -> (InputState, TurnState, DialogState, FreshEditorEvidence) {
    let facts = observe_screen(ScreenInput::Styled(text), None);
    assert_eq!(
        observe_control_screen(ScreenInput::Styled(text), None).facts,
        facts
    );
    (facts.input, facts.turn, facts.dialog, facts.fresh_editor)
}

const READY: (InputState, TurnState, DialogState, FreshEditorEvidence) = (
    InputState::Empty,
    TurnState::NotRunning,
    DialogState::None,
    FreshEditorEvidence::Unknown,
);
const UNPROVEN: (InputState, TurnState, DialogState, FreshEditorEvidence) = (
    InputState::Empty,
    TurnState::Unknown,
    DialogState::None,
    FreshEditorEvidence::Unknown,
);

#[test]
fn waiting_for_background_agents_ends_the_turn() {
    // The capture's own last transcript row, under its footer without a list.
    let idle = without_list(lead());
    assert!(idle.contains(WAITING));
    assert_eq!(read(&idle), READY);
    let control = observe_control_screen(ScreenInput::Styled(&idle), None);
    assert_eq!(control.dialog, ControlDialog::None);
    let staged = idle.replacen("❯\u{a0}", &format!("❯\u{a0}{REFERENCE}"), 1);
    assert_eq!(
        staged_draft_matches(ScreenInput::Styled(&staged), REFERENCE),
        Some(true)
    );
    // Synthetic: the bundle's plural, with the count in the capture's bold.
    for agents in ["2", "12", "100"] {
        let plural = idle
            .replacen("\x1b[1m1\x1b[0m", &format!("\x1b[1m{agents}\x1b[0m"), 1)
            .replacen("background agent to", "background agents to", 1);
        assert_eq!(read(&plural), READY, "{agents}");
    }
}

#[test]
fn only_the_exact_waiting_line_as_the_tail_ends_the_turn() {
    let idle = without_list(lead());
    let plain_waiting = "✻ Waiting for 1 background agent to finish";
    assert_eq!(read(&idle.replacen(WAITING, plain_waiting, 1)), READY);
    // Synthetic: one change to the line. The workflow, budget and hidden
    // message forms come from the offline bundle read and were not captured.
    for line in [
        "✻ Waiting for 2 background agent to finish",
        "✻ Waiting for 1 background agents to finish",
        "✻ Waiting for 01 background agents to finish",
        "✻ Waiting for 0 background agents to finish",
        "✻ Waiting for background agents to finish",
        "✻ Waiting for 1 background agent",
        "✻ Waiting for 1 background agent to finish.",
        "✻ Waiting for 1 background agent to finish · 3 messages hidden (/focus to show)",
        "✻ Waiting for 1 background agent to finish · 1 shell still running",
        "✻ Waiting for 1 background agent and 1 dynamic workflow to finish",
        "✻ Waiting for 1 dynamic workflow to finish",
        "✻ Waiting for 1 background task to finish",
        "✻ waiting for 1 background agent to finish",
        "✻ Waiting for 1 background agent to finish…",
        "✻  Waiting for 1 background agent to finish",
        "● Waiting for 1 background agent to finish",
        "Waiting for 1 background agent to finish",
    ] {
        assert_eq!(read(&idle.replacen(WAITING, line, 1)), UNPROVEN, "{line:?}");
    }
    // Synthetic: the line is history once anything follows it.
    for (after, turn) in [
        ("● A later reply row", TurnState::Unknown),
        ("❯ a later prompt", TurnState::Unknown),
        ("✽ Stewing…", TurnState::Running),
        ("✶ Julienning… (12s · ↓ 4.8k tokens)", TurnState::Running),
    ] {
        let later = idle.replacen(WAITING, &format!("{WAITING}\n\n{after}"), 1);
        assert_eq!(read(&later).1, turn, "{after:?}");
    }
}

#[test]
fn the_waiting_line_does_not_outvote_a_busy_footer() {
    // Synthetic: the interrupt hint contradicts the finished turn, as it does
    // for a done line. The read fails closed.
    let busy =
        without_list(lead()).replacen(FOOTER_TAIL, &format!(" · esc to interrupt{FOOTER_TAIL}"), 1);
    unread(&busy, "interrupt hint over a waiting line");
}

#[test]
fn the_waiting_line_does_not_widen_the_other_finished_turn_rules() {
    let idle = without_list(lead());
    let (history, editor) = idle.split_once("\x1b[38;5;244m─").unwrap();
    let notice = history.lines().last().unwrap();
    let before = history.strip_suffix(&format!("{notice}\n")).unwrap();
    let columns = notice.chars().count() - "\x1b[38;5;114m\x1b[39m".len();
    let with_tail = |tail: &str| format!("{before}{tail}\n\x1b[38;5;244m─{editor}");
    // Synthetic: each tail needs a done line before it. The waiting line is
    // not one: these rules are unchanged.
    let survey = with_tail(
        "● How is Claude doing this session? (optional)\n  1: Bad    2: Fine   3: Good   0: Dismiss",
    );
    assert_eq!(read(&survey).1, TurnState::Unknown);
    assert!(!inbox_survey_ready(ScreenInput::Styled(&survey)));
    let warning = "Stop hook error occurred · ctrl+o to see";
    let stop = with_tail(&format!(
        "{}{warning}",
        " ".repeat(columns - 2 - warning.chars().count())
    ));
    assert_eq!(read(&stop).1, TurnState::Unknown);
    let compact = with_tail("❯ /compact\n  ⎿  Compacted (ctrl+o to see full summary)");
    assert_eq!(read(&compact).1, TurnState::Unknown);
    // The same tails after a done line are finished turns already.
    for (text, ready) in [(survey, true), (stop, false), (compact, false)] {
        let done = text.replacen(WAITING, "✻ Brewed for 19s · done 1000 tokens", 1);
        if ready {
            assert!(inbox_survey_ready(ScreenInput::Styled(&done)));
        } else {
            assert_eq!(read(&done).1, TurnState::NotRunning);
        }
    }
}

const HEADER: &str = " ▐▛███▛█   Claude Code v9.8.7\n▝▜██████▀  Fixture model\n ▝▝   ▝▝   ~\n";
const DONE: &str = "✻ Brewed for 19s · done 1000 tokens";
const SURVEY: &str =
    "● How is Claude doing this session? (optional)\n  1: Bad    2: Fine   3: Good   0: Dismiss";

/// Synthetic: `draft` in the frame's composer. As in the staged capture, a
/// footer above a list loses its `↓ to manage` once the composer holds text.
fn with_draft(frame: &str, draft: &str) -> String {
    assert_eq!(frame.matches("❯\u{a0}").count(), 1);
    let typed = frame.replacen("❯\u{a0}", &format!("❯\u{a0}{draft}"), 1);
    if typed.contains("◯ general-purpose") && !typed.contains("(shift+tab to cycle)") {
        assert_eq!(typed.matches(FOOTER_TAIL).count(), 1);
        typed.replacen(FOOTER_TAIL, "", 1)
    } else {
        typed
    }
}

fn staged(text: &str, expected: &str) -> Option<bool> {
    staged_draft_matches(ScreenInput::Styled(text), expected)
}

fn control_dialog(text: &str) -> ControlDialog {
    observe_control_screen(ScreenInput::Styled(text), None).dialog
}

#[test]
fn counted_agent_wait_reads_ready() {
    // The capture: the main turn has ended, the keys go to its empty composer.
    assert_eq!(read(lead()), READY);
    assert_eq!(control_dialog(lead()), ControlDialog::None);
    assert_eq!(staged(lead(), REFERENCE), None, "nothing is staged yet");
    assert!(!inbox_survey_ready(ScreenInput::Styled(lead())));
    // Synthetic: the reference pasted into the capture's composer.
    let pasted = with_draft(lead(), REFERENCE);
    assert_eq!(read(&pasted).0, InputState::Draft);
    assert_eq!(read(&pasted).1, TurnState::NotRunning);
    assert_eq!(staged(&pasted, REFERENCE), Some(true));
    assert_eq!(control_dialog(&pasted), ControlDialog::None);
}

#[test]
fn counted_agent_wait_keeps_independent_editor_and_turn_evidence() {
    // Synthetic: one change to the capture each.
    let owner = with_draft(lead(), "an unsent owner draft");
    assert_eq!(read(&owner).0, InputState::Draft, "never typed over");
    assert_eq!(staged(&owner, REFERENCE), Some(false));
    let near = with_draft(lead(), &format!(" {REFERENCE}"));
    assert_eq!(staged(&near, REFERENCE), Some(false), "leading space");

    for (tail, turn, dialog) in [
        ("✽ Stewing…", TurnState::Running, ControlDialog::None),
        (
            "✶ Julienning… (12s · ↓ 4.8k tokens)",
            TurnState::Running,
            ControlDialog::None,
        ),
        (
            "● A later reply row",
            TurnState::Unknown,
            ControlDialog::Unknown,
        ),
        ("", TurnState::Unknown, ControlDialog::Unknown),
        (DONE, TurnState::NotRunning, ControlDialog::None),
    ] {
        let text = twin(WAITING, tail);
        assert_eq!(read(&text).0, InputState::Empty, "{tail:?}");
        assert_eq!(read(&text).1, turn, "{tail:?}");
        assert_eq!(control_dialog(&text), dialog, "{tail:?}");
    }

    // The interrupt hint: a spinner still reads Running, and a finished
    // transcript under it fails closed.
    let busy = twin(FOOTER_TAIL, &format!(" · esc to interrupt{FOOTER_TAIL}"));
    unread(&busy, "interrupt hint over a waiting line");
    let running = busy.replacen(WAITING, "✽ Stewing…", 1);
    assert_eq!(read(&running).1, TurnState::Running);
}

#[test]
fn counted_agent_wait_proves_neither_a_fresh_editor_nor_the_survey_opt_in() {
    // Synthetic: a startup header over the capture's editor with no history.
    let prose = lead().lines().next().unwrap();
    let empty = format!(
        "{HEADER}{}",
        twin(WAITING, "").replacen(prose, &" ".repeat(prose.chars().count()), 1)
    );
    assert_eq!(
        observe_screen(ScreenInput::Styled(&without_list(&empty)), None).fresh_editor,
        FreshEditorEvidence::Present,
        "the same frame without the list is fresh"
    );
    assert_eq!(read(&empty), READY, "both readers: not fresh");
    assert_eq!(control_dialog(&empty), ControlDialog::None);

    // Synthetic: the feedback survey over the capture's editor.
    let survey = twin(WAITING, &format!("{DONE}\n{SURVEY}"));
    assert!(inbox_survey_ready(ScreenInput::Styled(&without_list(
        &survey
    ))));
    assert!(!inbox_survey_ready(ScreenInput::Styled(&survey)));
    assert_eq!(read(&survey).1, TurnState::Unknown);
}

#[test]
fn the_control_reader_keeps_its_own_header_rule_under_the_list() {
    // Synthetic: a shell line above the startup header, no transcript yet,
    // and the capture's editor. Only the control reader looks for a header
    // below other rows; the list must not switch that rule off.
    let prose = lead().lines().next().unwrap();
    let empty = twin(WAITING, "").replacen(prose, &" ".repeat(prose.chars().count()), 1);
    let launched = format!("$ claude\n{HEADER}{empty}");
    for (text, fresh) in [
        (without_list(&launched), FreshEditorEvidence::Present),
        (launched, FreshEditorEvidence::Unknown),
    ] {
        let input = ScreenInput::Styled(&text);
        assert_eq!(observe_screen(input, None).turn, TurnState::Unknown);
        let control = observe_control_screen(input, None);
        assert_eq!(control.facts.input, InputState::Empty);
        assert_eq!(control.facts.turn, TurnState::NotRunning);
        assert_eq!(control.facts.fresh_editor, fresh);
        assert_eq!(control.dialog, ControlDialog::None);
    }
}

#[test]
fn counted_agent_wait_judges_a_completion_menu_as_an_ordinary_frame() {
    // Synthetic: an above-editor completion on the capture's editor. Drop the
    // history so that the whole block above the border is the menu.
    let (_, border_and_body) = lead().split_once("\n\x1b[38;5;244m").unwrap();
    let menu = |row: &str| with_draft(&format!("{row}\n\x1b[38;5;244m{border_and_body}"), "/clear");
    let clear = menu("  ❯ /clear  Clear conversation");
    for text in [without_list(&clear), clear] {
        assert_eq!(staged(&text, "/clear"), Some(true));
        assert_eq!(staged(&text, "/compact"), Some(false));
        assert_eq!(control_dialog(&text), ControlDialog::None);
    }
    let other = menu("  ❯ /compact  Compact conversation");
    for text in [without_list(&other), other] {
        assert_eq!(staged(&text, "/clear"), Some(false));
    }
    // A damaged menu refuses staging and control, as on an ordinary frame.
    let damaged = menu("  ❯ /clear");
    for text in [without_list(&damaged), damaged] {
        assert_eq!(staged(&text, "/clear"), None);
        assert_eq!(control_dialog(&text), ControlDialog::Unknown);
    }
}

#[test]
fn rig_frames_with_the_generic_pill_read_as_the_seat_was() {
    // Idle: the main turn ended on the waiting line, the keys in its composer.
    let idle = body(TASKS);
    assert!(idle.contains("2 background tasks") && idle.contains("4m 49s · ↑ 4.8k tokens"));
    assert_eq!(read(idle), READY);
    assert_eq!(control_dialog(idle), ControlDialog::None);
    assert!(!inbox_survey_ready(ScreenInput::Styled(idle)));
    // Synthetic: the reference pasted before the capture's drawn cursor.
    let pasted = with_draft(idle, REFERENCE);
    assert_eq!(read(&pasted).0, InputState::Draft);
    assert_eq!(staged(&pasted, REFERENCE), Some(true));
    assert_eq!(
        staged(&with_draft(idle, "an owner draft"), REFERENCE),
        Some(false)
    );

    // A main turn in flight beside the helper: spinner, tip and interrupt hint.
    let running = body(MAIN_RUNNING);
    assert!(running.contains("2 background tasks\x1b[38;5;246m · esc to interrupt · ↓ to manage"));
    assert_eq!(
        read(running),
        (
            InputState::Empty,
            TurnState::Running,
            DialogState::None,
            FreshEditorEvidence::Unknown
        )
    );
    assert_eq!(control_dialog(running), ControlDialog::None);
    // Synthetic: the interrupt hint over the idle frame's finished transcript.
    let contradicted = idle.replacen(FOOTER_TAIL, &format!(" · esc to interrupt{FOOTER_TAIL}"), 1);
    unread(&contradicted, "interrupt hint over a waiting line");
}

#[test]
fn generic_pill_and_token_arrow_take_only_the_drawn_shapes() {
    let idle = body(TASKS);
    let change = |from: &str, to: &str| {
        assert_eq!(idle.matches(from).count(), 1, "not one anchor: {from:?}");
        idle.replacen(from, to, 1)
    };
    // Synthetic: the bundle's singular and other counts; either arrow.
    for (from, to) in [
        ("2 background tasks", "1 background task"),
        ("2 background tasks", "3 background tasks"),
        ("2 background tasks", "12 background tasks"),
        ("2 background tasks", "4 shells"),
        ("4m 49s · ↑ 4.8k tokens", "4m 49s · ↓ 4.8k tokens"),
        ("4m 49s · ↑ 4.8k tokens", "0s · ↑ 7 tokens"),
    ] {
        assert_eq!(read(&change(from, to)), READY, "{from:?} → {to:?}");
    }
    assert_eq!(
        read(&twin(TELEMETRY, "3s · ↑ 47.9k tokens")),
        READY,
        "up arrow under the shell count"
    );
    // Synthetic: one change that Claude Code does not draw.
    for (from, to) in [
        ("2 background tasks", "0 background tasks"),
        ("2 background tasks", "02 background tasks"),
        ("2 background tasks", "1 background tasks"),
        ("2 background tasks", "2 background task"),
        ("2 background tasks", "background tasks"),
        ("2 background tasks", "2 background agents"),
        ("2 background tasks", "2 tasks"),
        ("4m 49s · ↑ 4.8k tokens", "4m 49s · ↑"),
        ("4m 49s · ↑ 4.8k tokens", "4m 49s · ↑ tokens"),
        ("4m 49s · ↑ 4.8k tokens", "4m 49s · → 4.8k tokens"),
        ("4m 49s · ↑ 4.8k tokens", "4m 49s · ↑↓ 4.8k tokens"),
        ("4m 49s · ↑ 4.8k tokens", "4m 49s"),
    ] {
        unread(&change(from, to), &format!("{from:?} → {to:?}"));
    }
    // Synthetic: the same pill as the last row, with no list. The pill is
    // chrome; the transcript still decides the turn.
    let bare = without_list(idle);
    assert_eq!(read(&bare), READY);
    assert_eq!(control_dialog(&bare), ControlDialog::None);
    // The capture holds earlier turns' waiting lines too. Only the tail counts.
    assert_eq!(bare.matches(WAITING).count(), 3);
    let earlier = bare.replacen(WAITING, "● A later reply row", 1);
    assert_eq!(read(&earlier), READY, "an older waiting line is history");
    let tail = bare.rfind(WAITING).unwrap();
    let (before, after) = bare.split_at(tail);
    let replaced = format!("{before}● A later reply row{}", &after[WAITING.len()..]);
    assert_eq!(read(&replaced).1, TurnState::Unknown);
}

#[test]
fn real_frames_this_reader_does_not_cover_stay_unread() {
    // For some seconds after the helper ends the footer names `/tasks`.
    let finished = body(FINISHED);
    assert!(finished.contains("1 shell\x1b[38;5;246m · /tasks to see subagents · ↓ to manage"));
    unread(finished, "the /tasks hint after a helper ended");
}

#[test]
fn real_staged_reference_under_the_list_matches_exactly() {
    // atm's own paste, as the sealed rig drew it: no `↓ to manage` any more.
    let staged_frame = body(STAGED);
    assert!(staged_frame.contains("2 background tasks\x1b[39m"));
    assert!(!staged_frame.contains(FOOTER_TAIL));
    assert_eq!(
        read(staged_frame),
        (
            InputState::Draft,
            TurnState::NotRunning,
            DialogState::None,
            FreshEditorEvidence::Unknown
        )
    );
    assert_eq!(control_dialog(staged_frame), ControlDialog::None);
    assert_eq!(
        staged(staged_frame, "[m11] Read: atm inbox --id m11"),
        Some(true)
    );
    assert_eq!(
        staged(staged_frame, "[m1] Read: atm inbox --id m1"),
        Some(false)
    );
    assert_eq!(staged(staged_frame, REFERENCE), Some(false));
    // The helper-built twins follow that capture.
    assert!(!with_draft(body(TASKS), REFERENCE).contains(FOOTER_TAIL));
    assert!(!with_draft(lead(), REFERENCE).contains(FOOTER_TAIL));
}

#[test]
fn real_draft_beside_a_running_main_turn_reads_running() {
    // With a draft the footer shows neither hint; the spinner is the evidence.
    let running = body(RUNNING_DRAFT);
    assert!(running.contains("2 background tasks\x1b[39m"));
    assert!(!running.contains("esc to interrupt") && !running.contains(FOOTER_TAIL));
    assert_eq!(
        read(running),
        (
            InputState::Draft,
            TurnState::Running,
            DialogState::None,
            FreshEditorEvidence::Unknown
        )
    );
    assert_eq!(staged(running, REFERENCE), Some(false));
}

#[test]
fn a_focused_pill_is_refused_by_its_text_and_by_its_inverse_cells() {
    let focused = body(PILL_FOCUSED);
    assert!(focused.contains("\x1b[7m\x1b[38;5;44m2 background tasks\x1b[0m"));
    assert!(focused.contains(" · enter to view tasks"));
    unread(focused, "the pill has the focus");
    // Both list rows are drawn exactly as when the composer has the keys.
    let screen = StyledScreen::parse(focused).unwrap();
    let main = screen.text().find("  ● main").unwrap() + 2;
    let child = screen.text().find("  ◯ general-purpose").unwrap() + 2;
    assert_eq!(screen.bold_at(main), Some(true));
    assert_eq!(screen.foreground_index_at(main), Some(None));
    assert_eq!(screen.foreground_index_at(child), Some(Some(246)));
    assert_eq!(
        screen.inverse_at(screen.text().find("2 background tasks").unwrap()),
        Some(true)
    );
    // Synthetic: only the inverse cells, on text the reader accepts.
    let pill = "\x1b[38;5;44m2 background tasks\x1b[38;5;246m";
    let inverse = "\x1b[7m\x1b[38;5;44m2 background tasks\x1b[0m\x1b[38;5;246m";
    for (frame, why) in [
        (body(TASKS), "idle, hint kept"),
        (body(MAIN_RUNNING), "main running"),
    ] {
        assert_eq!(frame.matches(pill).count(), 1, "{why}");
        unread(&frame.replacen(pill, inverse, 1), why);
    }
    let staged_frame = body(STAGED);
    let pill = "\x1b[38;5;44m2 background tasks\x1b[39m";
    assert_eq!(staged_frame.matches(pill).count(), 1);
    unread(
        &staged_frame.replacen(pill, "\x1b[7m\x1b[38;5;44m2 background tasks\x1b[0m", 1),
        "staged, pill inverse",
    );
    let lead_pill = "\x1b[38;5;44m3 shells\x1b[38;5;246m";
    unread(
        &twin(
            lead_pill,
            "\x1b[7m\x1b[38;5;44m3 shells\x1b[0m\x1b[38;5;246m",
        ),
        "shell count inverse",
    );
}

#[test]
fn focused_helper_is_a_clear_veto_not_an_editor() {
    const FOCUSED_DRAFT: &str = include_str!(
        "fixtures/claude_background_agent_status_row_draft_pill_focused_120x40_2.1.331.styled.txt"
    );
    let focused = body(PILL_FOCUSED);
    let draft = body(FOCUSED_DRAFT);
    unread(focused, "focused over empty");
    unread(draft, "focused over a draft");
    assert_eq!(staged(draft, "draft text"), None);
    assert_eq!(
        [focused, draft].map(|frame| clear_veto(ScreenInput::Styled(frame))),
        [Some("a background agent is still running"); 2]
    );
}

#[test]
fn the_focused_hint_needs_an_inverse_count_and_a_witnessed_list() {
    let focused = body(PILL_FOCUSED);
    let mutate = |from, to| {
        assert_eq!(focused.matches(from).count(), 1, "not one anchor: {from:?}");
        focused.replacen(from, to, 1)
    };
    // Synthetic: the suffix alone, focus outside the count, or a list with
    // damaged attributes/telemetry do not witness an active helper.
    for (frame, why) in [
        (
            mutate("\x1b[7m\x1b[38;5;44m2", "\x1b[38;5;44m2"),
            "no inverse count",
        ),
        (
            mutate("\x1b[7m\x1b[38;5;44m2 ", "\x1b[38;5;44m2 \x1b[7m"),
            "number of tasks not inverse",
        ),
        (
            mutate(CHILD, "  ◯ general-purpose"),
            "helper label not in passive list style",
        ),
        (
            mutate("2m 48s · ↑ 4.8k tokens", "2m 48s · ↑ 4.8k words"),
            "unread helper telemetry",
        ),
    ] {
        unread(&frame, why);
        assert_eq!(clear_veto(ScreenInput::Styled(&frame)), None, "{why}");
    }
}

#[test]
fn a_clear_is_vetoed_wherever_the_list_is_read() {
    // In the sealed rig `/clear` left the running helper alive, and its result
    // then started a turn in the cleared session. Whatever the main turn and
    // the composer show, a list that is read means a helper still runs.
    for (fixture, why) in [
        (LEAD, "idle under a shell count"),
        (TASKS, "idle under the generic pill"),
        (STAGED, "a staged draft"),
        (MAIN_RUNNING, "a main turn running"),
        (RUNNING_DRAFT, "a draft beside a running turn"),
    ] {
        assert_eq!(
            clear_veto(ScreenInput::Styled(body(fixture))),
            Some("a background agent is still running"),
            "{why}"
        );
    }
    // No helper list is witnessed, so nothing is vetoed. A count without a
    // list does not distinguish shells from agents, even when focused. A
    // clear on these frames still goes by the editor's own rule.
    for (text, why, ready) in [
        (without_list(lead()), "the pill with no list", true),
        (body(FINISHED).to_owned(), "the helper has ended", false),
        (
            without_list(body(PILL_FOCUSED)),
            "focused pill without a helper list (Synthetic)",
            false,
        ),
        (body(MAIN_SELECTED).to_owned(), "a row is selected", false),
        (body(CHILD_VIEW).to_owned(), "the helper's view", false),
    ] {
        assert_eq!(clear_veto(ScreenInput::Styled(&text)), None, "{why}");
        assert_eq!(read(&text) == READY, ready, "{why}");
    }
    // Synthetic: blank rows under the list, as tmux pads a taller pane. The
    // veto reads the same suffix as the other readers.
    let padded = format!("{}{}\n\n", lead(), " ".repeat(12));
    assert_eq!(read(&padded), READY);
    assert_eq!(
        clear_veto(ScreenInput::Styled(&padded)),
        Some("a background agent is still running")
    );
    let plain = StyledScreen::parse(lead()).unwrap();
    assert_eq!(clear_veto(ScreenInput::Plain(plain.text())), None);
    assert_eq!(clear_veto(ScreenInput::Styled("\x1b[9999m")), None);
}

#[test]
fn real_clear_pasted_beside_a_helper_could_not_be_submitted() {
    // The command sits in the composer, its completion menu is drawn above
    // the editor, and the pill footer has lost its hint. That menu is not
    // read under the generic pill, so the Enter never came and the agent was
    // left stuck. The veto now answers on such a seat before any paste.
    let frame = body(CLEAR_STAGED);
    assert!(frame.contains("2 background tasks\x1b[39m") && !frame.contains(FOOTER_TAIL));
    let screen = StyledScreen::parse(frame).unwrap();
    assert!(screen.text().contains("\n  ❯ /clear  "));
    assert!(screen.text().contains("\n❯\u{a0}/clear"));
    assert_eq!(staged(frame, "/clear"), None);
    assert_eq!(control_dialog(frame), ControlDialog::Unknown);
    assert_eq!(read(frame).0, InputState::Draft);
    assert_eq!(
        clear_veto(ScreenInput::Styled(frame)),
        Some("a background agent is still running")
    );
}
