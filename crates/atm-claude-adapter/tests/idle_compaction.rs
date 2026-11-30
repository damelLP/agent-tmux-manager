//! Captured: Claude Code 2.1.332, 2026-11-27, private fake-API tmux 3.8
//! `capture-pane -p -e -N`. The 130- and 100-column frames are the same pane
//! after idle compaction, after a resize, and after another turn. The 80-,
//! 103-, and 119-column frames come from the independent width sweep after
//! the compaction hint cleared. Fixture headers document the path substitutions.

use atm_claude_adapter::screen::{observe_control_screen, observe_screen};
use atm_core::harness_control::ControlDialog;
use atm_core::styled_screen::StyledScreen;
use atm_core::{DialogState, InputState, ScreenFacts, ScreenInput, TurnState};

const WIDE: &str = include_str!("fixtures/claude_idle_compacted_2.1.332_130.styled.txt");
const WRAPPED: &str = include_str!("fixtures/claude_idle_compacted_2.1.332_100.styled.txt");
const WRAP_AFTER_WITH: &str = include_str!("fixtures/claude_idle_compacted_2.1.332_80.styled.txt");
const WRAP_AFTER_FALSE: &str =
    include_str!("fixtures/claude_idle_compacted_2.1.332_103.styled.txt");
const WRAP_AFTER_IN: &str = include_str!("fixtures/claude_idle_compacted_2.1.332_119.styled.txt");
const COMPACTED: [&str; 5] = [
    WIDE,
    WRAP_AFTER_WITH,
    WRAPPED,
    WRAP_AFTER_FALSE,
    WRAP_AFTER_IN,
];
const AFTER: &str =
    include_str!("fixtures/claude_idle_compacted_2.1.332_100_after_turn.styled.txt");

fn body(capture: &str) -> &str {
    let Some((provenance, text)) = capture.split_once('\n') else {
        panic!("fixture needs a provenance line");
    };
    assert!(provenance.starts_with("Captured: Claude Code 2.1.332,"));
    text
}

#[track_caller]
fn changed(frame: &str, from: &str, to: &str) -> String {
    assert_eq!(frame.matches(from).count(), 1, "ambiguous edit: {from:?}");
    assert_ne!(from, to, "edit must change the frame");
    frame.replacen(from, to, 1)
}

#[track_caller]
fn facts(frame: ScreenInput<'_>) -> ScreenFacts {
    let ordinary = observe_screen(frame, None);
    let control = observe_control_screen(frame, None);
    assert_eq!(ordinary, control.facts);
    ordinary
}

#[track_caller]
fn settled(capture: &str) {
    let frame = ScreenInput::Styled(body(capture));
    let mut expected = ScreenFacts::default();
    expected.input = InputState::Empty;
    expected.turn = TurnState::NotRunning;
    expected.dialog = DialogState::None;
    assert_eq!(facts(frame), expected);
    assert_eq!(
        observe_control_screen(frame, None).dialog,
        ControlDialog::None
    );
}

#[test]
fn idle_compacted_single_row_is_settled() {
    settled(WIDE);
}

#[test]
fn idle_compacted_wrapped_row_is_settled() {
    settled(WRAPPED);
}

#[test]
fn idle_compacted_wrap_after_with_is_settled() {
    settled(WRAP_AFTER_WITH);
}

#[test]
fn idle_compacted_wrap_after_false_is_settled() {
    settled(WRAP_AFTER_FALSE);
}

#[test]
fn idle_compacted_wrap_after_in_is_settled() {
    settled(WRAP_AFTER_IN);
}

#[test]
fn completed_turn_after_idle_compaction_is_still_settled() {
    settled(AFTER);
}

#[test]
fn newest_transcript_row_decides_turn() {
    // Synthetic: add a newer row after the last physical row of the notice.
    for capture in COMPACTED {
        for (later, expected) in [
            ("✻ Cooking… (3s)", TurnState::Running),
            ("  ⎿  Read fixture", TurnState::Unknown),
            ("❯ another request", TurnState::Unknown),
        ] {
            let text = body(capture);
            let tail = text.lines().find(|r| r.contains("settings.json")).unwrap();
            let frame = changed(text, tail, &format!("{tail}\n{later}"));
            assert_eq!(facts(ScreenInput::Styled(&frame)).turn, expected, "{later}");
        }
    }
}

#[test]
fn idle_compaction_notice_must_be_native_exact_and_aligned() {
    // Synthetic: corrupt the text, move it off column zero, or echo it with
    // the assistant's reply styling instead of the native notice's grey bullet.
    for capture in COMPACTED {
        let frame = body(capture);
        let marker = frame
            .lines()
            .find(|r| r.contains("Compacted while idle"))
            .unwrap();
        let edits = [
            changed(frame, marker, &format!(" {marker}")),
            changed(frame, marker, &marker.replace('●', "")),
            changed(
                frame,
                marker,
                &marker.replacen("38;5;246m●", "38;5;231m●", 1),
            ),
            changed(frame, "38;5;246mCompacted", "38;5;231mCompacted"),
            changed(frame, marker, &marker.replace("before the", "after the")),
            changed(frame, marker, &marker.replace("·\u{a0}turn", "· turn")),
            changed(
                frame,
                marker,
                &format!("{}\x1b[39m", marker.split_once(" ·").unwrap().0),
            ),
            changed(frame, "settings.json", "settings.json (maybe)"),
        ];
        for edit in edits {
            assert_eq!(facts(ScreenInput::Styled(&edit)).turn, TurnState::Unknown);
        }
    }
    // Synthetic: the continuation is adjacent and indented by exactly two cells.
    for capture in [WRAP_AFTER_WITH, WRAPPED, WRAP_AFTER_FALSE, WRAP_AFTER_IN] {
        let frame = body(capture);
        let row = frame.lines().find(|r| r.contains("settings.json")).unwrap();
        for invalid in [
            format!(" {row}"),
            format!("\n{row}"),
            row.strip_prefix(' ').unwrap().to_owned(),
            row.trim_start().to_owned(),
        ] {
            let edit = changed(frame, row, &invalid);
            assert_eq!(facts(ScreenInput::Styled(&edit)).turn, TurnState::Unknown);
        }
    }
}

#[test]
fn idle_compaction_rejects_breaks_at_nbsp_or_inside_words() {
    // Synthetic: introduce a two-cell continuation without replacing an ASCII space.
    let frame = body(WIDE);
    let turns = [
        ("·\u{a0}turn", "·\n  turn"),
        ("cache expired", "ca\n  che expired"),
    ]
    .map(|(from, to)| {
        let edit = changed(frame, from, to);
        facts(ScreenInput::Styled(&edit)).turn
    });
    assert_eq!(turns, [TurnState::Unknown; 2]);
}

#[test]
fn idle_compaction_rejects_a_third_row() {
    // Synthetic: rewrap the real two-row notice at a second ASCII space.
    let edit = changed(
        body(WRAPPED),
        "false in settings.json",
        "false in\n  settings.json",
    );
    assert_eq!(facts(ScreenInput::Styled(&edit)).turn, TurnState::Unknown);
}

#[test]
fn idle_compaction_checks_the_text_colour_after_a_bullet_only_row() {
    // Synthetic: wrap at the ASCII space after the bullet. Its padding is
    // grey in both cases; only the first text cell on the next row changes.
    let frame = changed(
        body(WIDE),
        "m●\x1b[39m \x1b[38;5;246mCompacted",
        "m●    \x1b[39m\n  \x1b[38;5;246mCompacted",
    );
    assert_eq!(
        facts(ScreenInput::Styled(&frame)).turn,
        TurnState::NotRunning
    );
    let ungrey = changed(&frame, "38;5;246mCompacted", "38;5;231mCompacted");
    assert_eq!(facts(ScreenInput::Styled(&ungrey)).turn, TurnState::Unknown);
}

#[test]
fn idle_compaction_does_not_override_editor_or_footer() {
    // Synthetic: retain the real notice while changing only editor or footer.
    let text = body(WIDE);
    let draft = changed(text, "❯\u{a0}\x1b[7m ", "❯\u{a0}draft\x1b[7m ");
    let drafted = facts(ScreenInput::Styled(&draft));
    assert_eq!(drafted.input, InputState::Draft);
    assert_eq!(drafted.turn, TurnState::NotRunning);
    let footer = text.lines().last().unwrap();
    for edit in [
        changed(
            text,
            " · ← for agents",
            " · esc to interrupt · ← for agents",
        ),
        changed(text, footer, ""),
        changed(text, "⏵⏵ auto mode on", "unrecognized mode"),
    ] {
        let input = ScreenInput::Styled(&edit);
        assert_eq!(facts(input), ScreenFacts::default());
        assert_eq!(
            observe_control_screen(input, None).dialog,
            ControlDialog::Unknown
        );
    }
}

#[test]
fn plain_compaction_notice_adds_no_turn_evidence() {
    // Synthetic: strip SGR and padding so colour is the only missing evidence.
    for capture in COMPACTED {
        let screen = StyledScreen::parse(body(capture)).unwrap();
        let text = screen
            .text()
            .lines()
            .map(|r| r.trim_end_matches(' '))
            .collect::<Vec<_>>()
            .join("\n");
        for frame in [ScreenInput::Plain(&text), ScreenInput::Styled(&text)] {
            assert_eq!(facts(frame).turn, TurnState::Unknown);
        }
    }
}
