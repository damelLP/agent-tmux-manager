//! Claude Code's background-agent list with no task pill: a helper runs and
//! no background shell does. It is read by the rule of the list under a pill
//! (`background_agent_wait.rs`). Every frame is a real capture; each
//! `Synthetic:` twin changes one anchor, field or attribute and says so.
use atm_claude_adapter::screen::{
    clear_veto, inbox_survey_ready, observe_control_screen, observe_screen, staged_draft_matches,
};
use atm_core::harness_control::ControlDialog;
use atm_core::styled_screen::StyledScreen;
use atm_core::{DialogState, FreshEditorEvidence, InputState, ScreenFacts, ScreenInput, TurnState};

// Captured: Claude Code not recorded, not recorded, styled tmux viewport (sanitized).
// The frame of the 2026-11-22 hold: 189 columns, a custom status row, an update notice.
const OLDER: &str =
    include_str!("fixtures/claude_background_agent_list_version-not-recorded.styled.txt");
// Captured: Claude Code 2.1.330, 2026-11-23, sealed rig (private user and network namespace,
// canned Messages API), tmux 3.8 capture-pane -p -e -N at 120x40, sanitized. One helper and
// no background shell. `IDLE`: the main turn has ended. `DRAFT`: text typed into the
// composer; the footer drops `↓ to manage`. `MAIN_RUNNING`: a main turn in flight.
// `RUNNING_DRAFT`: a draft typed meanwhile; the interrupt hint goes too.
const IDLE: &str =
    include_str!("fixtures/claude_background_agent_no_pill_120x40_2.1.330.styled.txt");
const DRAFT: &str =
    include_str!("fixtures/claude_background_agent_no_pill_draft_120x40_2.1.330.styled.txt");
const MAIN_RUNNING: &str =
    include_str!("fixtures/claude_background_agent_no_pill_main_running_120x40_2.1.330.styled.txt");
const RUNNING_DRAFT: &str = include_str!(
    "fixtures/claude_background_agent_no_pill_running_draft_120x40_2.1.330.styled.txt"
);
// A later run of that rig, on the daemon that reads this list: its own reference pasted
// under it, captured between the paste and the Enter.
const STAGED: &str =
    include_str!("fixtures/claude_background_agent_no_pill_staged_120x40_2.1.330.styled.txt");
// Same rig, the keys elsewhere. Down selects the main row (there is no pill to focus
// first), then the helper's row. Enter on the helper shows its transcript, and Escape
// there puts the keys in its composer.
const MAIN_SELECTED: &str =
    include_str!("fixtures/claude_background_agent_main_selected_120x40_2.1.330.styled.txt");
const CHILD_SELECTED: &str =
    include_str!("fixtures/claude_background_agent_child_selected_120x40_2.1.330.styled.txt");
const CHILD_VIEW_SELECTED: &str =
    include_str!("fixtures/claude_background_agent_child_view_selected_120x40_2.1.330.styled.txt");
const CHILD_VIEW: &str =
    include_str!("fixtures/claude_background_agent_child_view_120x40_2.1.330.styled.txt");

const REFERENCE: &str = "[m1] Read: atm inbox --id m1";
const HINT: &str = " · ↓ to manage";
const MAIN: &str = "  \x1b[1m● main\x1b[0m";
const CHILD: &str = "  \x1b[38;5;246m◯ general-purpose\x1b[39m";
const DESCRIPTION: &str = "\x1b[38;5;246mFixture helper task\x1b[39m";
const TELEMETRY: &str = "11s · ↑ 4.8k tokens";
const WAITING: &str = "\x1b[38;5;246m✻\x1b[39m \x1b[38;5;246mWaiting for \x1b[1m1\x1b[0m\x1b[38;5;246m background agent to finish\x1b[39m";
const DONE: &str = "✻ Brewed for 19s · done 1000 tokens";
const RUNNING: Option<&str> = Some("a background agent is still running");

fn body(fixture: &str) -> &str {
    match fixture.split_once('\n') {
        Some((label, frame)) if label.starts_with("Captured: ") => frame,
        _ => panic!("fixture without its provenance line"),
    }
}

fn idle() -> &'static str {
    body(IDLE)
}

/// One change to the idle capture: `from` must occur exactly once.
fn twin(from: &str, to: &str) -> String {
    assert_eq!(idle().matches(from).count(), 1, "not one anchor: {from:?}");
    idle().replacen(from, to, 1)
}

/// The idle capture with its last rows changed: blank, main and helper are the
/// last three, the footer the one before.
fn with_rows(change: impl FnOnce(&mut Vec<&str>)) -> String {
    let mut rows: Vec<&str> = idle().trim_end_matches('\n').split('\n').collect();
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

fn read(text: &str) -> (InputState, TurnState, DialogState, FreshEditorEvidence) {
    let facts = observe_screen(ScreenInput::Styled(text), None);
    assert_eq!(
        observe_control_screen(ScreenInput::Styled(text), None).facts,
        facts
    );
    (facts.input, facts.turn, facts.dialog, facts.fresh_editor)
}

fn staged(text: &str, expected: &str) -> Option<bool> {
    staged_draft_matches(ScreenInput::Styled(text), expected)
}

fn control_dialog(text: &str) -> ControlDialog {
    observe_control_screen(ScreenInput::Styled(text), None).dialog
}

const READY: (InputState, TurnState, DialogState, FreshEditorEvidence) = (
    InputState::Empty,
    TurnState::NotRunning,
    DialogState::None,
    FreshEditorEvidence::Unknown,
);

#[test]
fn real_idle_frames_with_no_pill_read_ready() {
    assert!(idle().contains("(shift+tab to cycle) · ↓ to manage"));
    assert!(idle().contains(TELEMETRY) && idle().contains(WAITING));
    for (frame, why) in [
        (idle(), "the 2.1.330 rig seat"),
        (body(OLDER), "the earlier capture"),
    ] {
        // The main turn has ended and the keys go to its empty composer.
        assert_eq!(read(frame), READY, "{why}");
        assert_eq!(control_dialog(frame), ControlDialog::None, "{why}");
        assert_eq!(staged(frame, REFERENCE), None, "{why}: nothing staged yet");
        assert!(!inbox_survey_ready(ScreenInput::Styled(frame)), "{why}");
        // A message may go there; a clear may not.
        assert_eq!(clear_veto(ScreenInput::Styled(frame)), RUNNING, "{why}");
    }
    // The measured render, as under a pill: bold main in the default colour,
    // the helper's marker and name in indexed grey.
    let screen = StyledScreen::parse(idle()).unwrap();
    let main = screen.text().find("● main").unwrap();
    let child = screen.text().find("◯ general-purpose").unwrap();
    assert_eq!(screen.bold_at(main), Some(true));
    assert_eq!(screen.foreground_index_at(main), Some(None));
    assert_eq!(screen.bold_at(child), Some(false));
    assert_eq!(screen.foreground_index_at(child), Some(Some(246)));
}

#[test]
fn real_draft_under_the_list_is_matched_exactly() {
    let draft = body(DRAFT);
    assert!(draft.contains("(shift+tab to cycle)\x1b[39m") && !draft.contains(HINT));
    assert_eq!(
        read(draft),
        (
            InputState::Draft,
            TurnState::NotRunning,
            DialogState::None,
            FreshEditorEvidence::Unknown
        )
    );
    assert_eq!(control_dialog(draft), ControlDialog::None);
    // An owner's draft is never typed over, and never submitted as atm's line.
    assert_eq!(staged(draft, "a typed draft"), Some(true));
    assert_eq!(staged(draft, REFERENCE), Some(false));
    assert_eq!(clear_veto(ScreenInput::Styled(draft)), RUNNING);
    // Synthetic: atm's own reference in that composer, and a near miss.
    assert_eq!(draft.matches("a typed draft").count(), 1);
    let pasted = draft.replacen("a typed draft", REFERENCE, 1);
    assert_eq!(staged(&pasted, REFERENCE), Some(true));
    assert_eq!(control_dialog(&pasted), ControlDialog::None);
    let near = draft.replacen("a typed draft", &format!(" {REFERENCE}"), 1);
    assert_eq!(staged(&near, REFERENCE), Some(false), "leading space");
}

#[test]
fn real_staged_reference_under_the_list_matches_exactly() {
    // atm's own paste, as the sealed rig drew it: the bare mode label again.
    let frame = body(STAGED);
    assert!(frame.contains("(shift+tab to cycle)\x1b[39m") && !frame.contains(HINT));
    assert_eq!(
        read(frame),
        (
            InputState::Draft,
            TurnState::NotRunning,
            DialogState::None,
            FreshEditorEvidence::Unknown
        )
    );
    assert_eq!(control_dialog(frame), ControlDialog::None);
    assert_eq!(staged(frame, "[m12] Read: atm inbox --id m12"), Some(true));
    assert_eq!(staged(frame, "[m13] Read: atm inbox --id m13"), Some(false));
    assert_eq!(staged(frame, REFERENCE), Some(false));
    assert_eq!(clear_veto(ScreenInput::Styled(frame)), RUNNING);
}

#[test]
fn real_running_frames_read_running_and_never_ready() {
    // A main turn in flight beside the helper: spinner, tip and interrupt hint.
    let running = body(MAIN_RUNNING);
    assert!(running.contains("(shift+tab to cycle) · esc to interrupt · ↓ to manage"));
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
    // With a draft the footer shows neither hint; the spinner is the evidence.
    let typed = body(RUNNING_DRAFT);
    assert!(typed.contains("(shift+tab to cycle)\x1b[39m"));
    assert!(!typed.contains("esc to interrupt") && !typed.contains(HINT));
    assert_eq!(
        read(typed),
        (
            InputState::Draft,
            TurnState::Running,
            DialogState::None,
            FreshEditorEvidence::Unknown
        )
    );
    assert_eq!(staged(typed, REFERENCE), Some(false));
    // Synthetic: the interrupt hint contradicts the idle frame's finished
    // transcript, as it does on an ordinary footer. The read fails closed.
    let contradicted = twin(HINT, &format!(" · esc to interrupt{HINT}"));
    unread(&contradicted, "interrupt hint over a waiting line");
    // Synthetic: the running frame's spinner under the idle footer.
    let spinner = running
        .lines()
        .find(|row| row.contains("Spelunking…"))
        .unwrap()
        .trim_end_matches(' ');
    assert_eq!(read(&twin(WAITING, spinner)).1, TurnState::Running);
}

#[test]
fn real_selection_and_helper_view_frames_stay_unread() {
    // The keys are not in the main composer. Each frame is refused by its
    // footer text, by its row text and by its colours.
    for (fixture, footer, why) in [
        (MAIN_SELECTED, "  ↑/↓ to select", "the main row is selected"),
        (
            CHILD_SELECTED,
            "  enter to view · x to stop",
            "the helper's row is selected",
        ),
        (
            CHILD_VIEW_SELECTED,
            "  ↑/↓ to select",
            "the helper's view, selection in the list",
        ),
        (
            CHILD_VIEW,
            "  ⏵⏵ auto mode on (shift+tab to cycle) · esc to stop · ↓ to manage",
            "the helper's view, keys in its composer",
        ),
    ] {
        let frame = body(fixture);
        let text = StyledScreen::parse(frame).unwrap();
        let rows: Vec<&str> = text.text().lines().map(|row| row.trim_end()).collect();
        assert_eq!(rows[rows.len() - 4], footer, "{why}: no pill on this seat");
        unread(frame, why);
    }
}

#[test]
fn the_list_accepts_the_shapes_claude_code_draws() {
    // Synthetic: values vary by shape. Elapsed is the bundle's `Ns`, `Nm Ns`,
    // `Nh Nm Ns` or `Nd Nh Nm`; the arrow points down once a helper has used
    // a tool; the description is free text.
    for (from, to) in [
        (TELEMETRY, "0s · ↑ 4.8k tokens"),
        (TELEMETRY, "59s · ↓ 7 tokens"),
        (TELEMETRY, "1m 0s · ↓ 1.0k tokens"),
        (TELEMETRY, "29m 29s · ↓ 238.2k tokens"),
        (TELEMETRY, "1h 2m 3s · ↑ 999 tokens"),
        (TELEMETRY, "2d 3h 4m · ↓ 47.9k tokens"),
        (
            DESCRIPTION,
            "\x1b[38;5;246mReading fixture input for local work only.\x1b[39m",
        ),
        (
            DESCRIPTION,
            "\x1b[38;5;246mChecking 3 things · really\x1b[39m",
        ),
        (DESCRIPTION, "\x1b[38;5;246mx\x1b[39m"),
        // The hint is chrome: Claude Code drops it when the composer holds
        // text (the draft capture). It is not tied to the editor here.
        (HINT, ""),
        // Another helper type; `background_agent_rows.rs` has the real frames.
        (CHILD, "  \x1b[38;5;246m◯ Explore\x1b[39m"),
    ] {
        assert_eq!(read(&twin(from, to)), READY, "{from:?} → {to:?}");
    }
    let two = with_rows(|rows| rows.push(rows[rows.len() - 1]));
    assert_eq!(read(&two), READY, "a second helper row");
}

#[test]
fn the_list_is_only_the_exact_styled_suffix() {
    let plain = StyledScreen::parse(idle()).unwrap();
    assert_eq!(
        observe_screen(ScreenInput::Plain(plain.text()), None),
        ScreenFacts::default()
    );
    // Synthetic: one text anchor or field of the capture changed.
    for (from, to) in [
        (HINT, " · ↓ to manage more"),
        (HINT, " · esc to stop · ↓ to manage"),
        (HINT, " · ← for agents · ↓ to manage"),
        (HINT, " · /tasks to see subagents · ↓ to manage"),
        (HINT, " · enter to view tasks"),
        (HINT, " · ↓ to resume subagent"),
        (
            "\x1b[38;5;220m⏵⏵ auto mode on\x1b[38;5;246m (shift+tab to cycle) · ↓ to manage",
            "\x1b[38;5;246m↑/↓ to select",
        ),
        (
            "\x1b[38;5;220m⏵⏵ auto mode on\x1b[38;5;246m (shift+tab to cycle) · ↓ to manage",
            "\x1b[38;5;246menter to view · x to stop",
        ),
        ("⏵⏵ auto mode on", "⏸ manual mode on"),
        ("(shift+tab to cycle)", "(shift+tab to cycle) · 1 monitor"),
        ("(shift+tab to cycle)", "(shift+tab to cycle) · 0 shells"),
        ("  \x1b[38;5;220m⏵⏵", "   \x1b[38;5;220m⏵⏵"),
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
        (TELEMETRY, "11 · ↑ 4.8k tokens"),
        (TELEMETRY, "11s ·"),
        (TELEMETRY, "11s"),
        (TELEMETRY, "11s · ↑"),
        (TELEMETRY, "11s · ↑ 4.8k"),
        (TELEMETRY, "11s · ↑ 4.85k tokens"),
        (TELEMETRY, "11s · ↑ k tokens"),
        (TELEMETRY, "11s · ↑ 4.8k tokens extra"),
        (TELEMETRY, "011s · ↑ 4.8k tokens"),
        (TELEMETRY, "01m 05s · ↑ 4.8k tokens"),
        (TELEMETRY, "1h 2m · ↑ 4.8k tokens"),
        (TELEMETRY, "2m · ↑ 4.8k tokens"),
        (TELEMETRY, "1m 2s 3s · ↑ 4.8k tokens"),
        (TELEMETRY, "1d 2h 3m 4s · ↑ 4.8k tokens"),
        (TELEMETRY, "11x · ↑ 4.8k tokens"),
        (TELEMETRY, "idle · ↑ 4.8k tokens"),
        (TELEMETRY, "11s · → 4.8k tokens"),
        ("❯\u{a0}", "? "),
    ] {
        unread(&twin(from, to), &format!("{from:?} → {to:?}"));
    }
    // Synthetic: rows missing, repeated or out of order.
    for (text, why) in [
        (
            with_rows(|rows| {
                rows.remove(rows.len() - 3);
            }),
            "no blank row",
        ),
        (
            with_rows(|rows| rows.insert(rows.len() - 3, "")),
            "two blank rows",
        ),
        (
            with_rows(|rows| {
                let blank = rows.len() - 3;
                rows[blank] = "  ↑ 1 more"
            }),
            "a row in place of the blank one",
        ),
        (
            with_rows(|rows| {
                rows.remove(rows.len() - 2);
            }),
            "no main row",
        ),
        (
            with_rows(|rows| {
                rows.pop();
            }),
            "no helper row",
        ),
        (
            with_rows(|rows| {
                let last = rows.len() - 1;
                rows.swap(last - 1, last)
            }),
            "rows swapped",
        ),
        (
            with_rows(|rows| rows.push("  unexpected tail")),
            "a row below",
        ),
        (
            idle().lines().skip(34).collect::<Vec<_>>().join("\n"),
            "no composer",
        ),
    ] {
        unread(&text, why);
    }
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
        (MAIN, "  \x1b[1;2m● main\x1b[0m", "faint main"),
        (MAIN, "  \x1b[1;7m● main\x1b[0m", "inverse main"),
        (MAIN, "  \x1b[1m● \x1b[22mmain\x1b[0m", "half-bold main"),
        (
            "\x1b[38;5;220m⏵⏵ auto mode on",
            "\x1b[7m\x1b[38;5;220m⏵⏵ auto mode on\x1b[27m",
            "an inverse cell on the footer row",
        ),
        // Every cell of the helper's row counts, not only its label.
        (
            DESCRIPTION,
            "\x1b[38;5;153mFixture helper task\x1b[39m",
            "description in the suggestion colour",
        ),
        (
            DESCRIPTION,
            "\x1b[7;38;5;246mFixture helper task\x1b[0m",
            "inverse description",
        ),
        (
            "\x1b[38;5;246m11s · ↑ 4.8k tokens\x1b[39m",
            "11s · ↑ 4.8k tokens",
            "telemetry in the default colour, as beside a selected label",
        ),
    ] {
        unread(&twin(from, to), why);
    }
}

#[test]
fn the_list_keeps_independent_editor_and_turn_evidence() {
    // Synthetic: one change to the idle capture each. The transcript still
    // decides the turn, and the list never makes up for it.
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
            ControlDialog::None,
        ),
        (DONE, TurnState::NotRunning, ControlDialog::None),
    ] {
        let text = twin(WAITING, tail);
        assert_eq!(read(&text).0, InputState::Empty, "{tail:?}");
        assert_eq!(read(&text).1, turn, "{tail:?}");
        // This capture shows its startup header, so the control reader
        // recognises the screen whatever the turn.
        assert_eq!(control_dialog(&text), dialog, "{tail:?}");
    }
    let owner = twin("❯\u{a0}", "❯\u{a0}an unsent owner draft");
    assert_eq!(read(&owner).0, InputState::Draft, "never typed over");
    assert_eq!(staged(&owner, REFERENCE), Some(false));
}

#[test]
fn the_list_proves_neither_a_fresh_editor_nor_the_survey_opt_in() {
    // Synthetic: the earlier capture under a startup header with no history.
    // Without the list (its footer as the last row) that editor is fresh.
    let older = body(OLDER);
    let fresh = format!(
        " ▐▛███▛█   Claude Code v9.8.7\n▝▜██████▀  Fixture model\n ▝▝   ▝▝   ~\n{}",
        older.replacen(WAITING, "", 1)
    );
    let (before_hint, _) = fresh.split_once(HINT).unwrap();
    let ordinary = format!("{before_hint}\x1b[0m\n");
    assert_eq!(
        observe_screen(ScreenInput::Styled(&ordinary), None).fresh_editor,
        FreshEditorEvidence::Present
    );
    assert_eq!(read(&fresh), READY, "both readers: not fresh");
    assert_eq!(control_dialog(&fresh), ControlDialog::None);

    // Synthetic: the feedback survey over a finished turn. The opt-in for an
    // inbox paste holds on the ordinary frame and not under the list.
    let survey = older.replacen(
        WAITING,
        &format!("{DONE}\n● How is Claude doing this session? (optional)\n  1: Bad    2: Fine   3: Good   0: Dismiss"),
        1,
    );
    let (before_hint, _) = survey.split_once(HINT).unwrap();
    let ordinary = format!("{before_hint}\x1b[0m\n");
    assert!(inbox_survey_ready(ScreenInput::Styled(&ordinary)));
    assert!(!inbox_survey_ready(ScreenInput::Styled(&survey)));
    assert_eq!(read(&survey).1, TurnState::Unknown);
}

#[test]
fn a_completion_menu_under_the_list_is_judged_as_an_ordinary_frame() {
    // Synthetic: an above-editor completion on the earlier capture's editor.
    // Drop the history and the aligned notice so that the whole block above
    // the border is the menu. With `/clear` in the composer the footer has
    // lost its hint, as in the draft capture.
    let (_, border_and_body) = body(OLDER).split_once("\n\x1b[38;5;244m").unwrap();
    let menu = |row: &str| {
        format!("{row}\n\x1b[38;5;244m{border_and_body}").replacen("❯\u{a0}", "❯\u{a0}/clear", 1)
    };
    let with_hint = menu("  ❯ /clear  Clear conversation");
    let (before_hint, list) = with_hint.split_once(HINT).unwrap();
    let ordinary = format!("{before_hint}\x1b[0m\n");
    let under_list = format!("{before_hint}{list}");
    for text in [&ordinary, &under_list] {
        assert_eq!(staged(text, "/clear"), Some(true));
        assert_eq!(staged(text, "/compact"), Some(false));
        assert_eq!(control_dialog(text), ControlDialog::None);
    }
    // A clear is still not typed there: the veto answers before any paste.
    assert_eq!(clear_veto(ScreenInput::Styled(&under_list)), RUNNING);
    assert_eq!(clear_veto(ScreenInput::Styled(&ordinary)), None);
    // Synthetic: a damaged menu refuses staging and control, as on an
    // ordinary frame.
    let damaged = menu("  ❯ /clear");
    let (before_hint, list) = damaged.split_once(HINT).unwrap();
    for text in [
        format!("{before_hint}\x1b[0m\n"),
        format!("{before_hint}{list}"),
    ] {
        assert_eq!(staged(&text, "/clear"), None);
        assert_eq!(control_dialog(&text), ControlDialog::Unknown);
    }
    // Synthetic: a draft beside a kept `↓ to manage` is not a frame Claude
    // Code draws. The menu is not judged there.
    assert_eq!(staged(&with_hint, "/clear"), None);
    assert_eq!(control_dialog(&with_hint), ControlDialog::Unknown);
}

#[test]
fn the_list_in_scrollback_does_not_own_the_editor() {
    // Synthetic: the earlier capture's list, now above a completed turn and
    // an ordinary footer. Its presence in history must not hold delivery.
    let older = body(OLDER);
    let (history, _) = older.split_once(WAITING).unwrap();
    let (_, editor) = older.split_once(WAITING).unwrap();
    let (editor, tail) = editor.split_once(HINT).unwrap();
    let text = format!("{history}{tail}\u{1b}[0m\n{DONE}{editor}\x1b[0m\n");
    let control = observe_control_screen(ScreenInput::Styled(&text), None);
    assert_eq!(control.facts.input, InputState::Empty);
    assert_eq!(control.facts.turn, TurnState::NotRunning);
    assert_eq!(control.dialog, ControlDialog::None);
    assert_eq!(clear_veto(ScreenInput::Styled(&text)), None);
}
