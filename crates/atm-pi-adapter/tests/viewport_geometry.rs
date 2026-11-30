use atm_core::harness_control::ControlScreen;
use atm_core::{InputState, ScreenCursor, ScreenInput};
use atm_pi_adapter::screen::{observe_control_viewport, staged_in_viewport};

#[test]
fn viewport_geometry_refuses_missing_cursor_and_incomplete_or_unstyled_frames() {
    let fixture = include_str!("fixtures/screen_focus_draft-editor_1.5.2.styled.txt");
    let (_, text) = fixture.split_once('\n').unwrap();
    let input = ScreenInput::Styled(text);
    // Synthetic: cursor per stock pi 1.5.2 renderer on the 80x24 staged editor.
    let cursor = Some(ScreenCursor {
        column: 13,
        row: 20,
    });
    let view = (cursor, 80, 24);
    assert_eq!(
        observe_control_viewport(input, view).facts.input,
        InputState::Draft
    );
    assert_eq!(staged_in_viewport(input, view, "fixture draft"), Some(true));

    let decoded = atm_core::styled_screen::StyledScreen::parse(text).unwrap();
    // Synthetic: remove the cursor, change only height, lose the last LF, or
    // relabel the decoded bytes as Plain. None can authorize any input.
    for (name, input, view) in [
        ("no cursor", input, (None, 80, 24)),
        ("wrong height", input, (cursor, 80, 25)),
        (
            "no final LF",
            ScreenInput::Styled(text.trim_end_matches('\n')),
            view,
        ),
        ("Plain", ScreenInput::Plain(decoded.text()), view),
    ] {
        assert_eq!(
            observe_control_viewport(input, view),
            ControlScreen::default(),
            "{name}"
        );
        assert_eq!(
            staged_in_viewport(input, view, "fixture draft"),
            None,
            "{name}"
        );
    }
}
