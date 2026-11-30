//! pi's exact-reference command and the fallback selector seen on a miss.

use super::{rule, usage_footer};
use atm_core::{styled_screen::StyledScreen, ScreenInput};

const LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Bracket-paste these commands separately, submitting and confirming each.
/// The model reference is not a role's `provider/id:thinking` argument.
/// Captured: pi 1.6.1, 2026-11-29, sealed private tmux with a refused model port.
pub fn model_commands(model: &str, effort: Option<&str>) -> Result<Vec<String>, &'static str> {
    let valid = model.split_once('/').is_some_and(|(provider, id)| {
        !provider.is_empty()
            && !id.is_empty()
            && model.len() <= 512
            && model.bytes().all(|b| b.is_ascii_graphic())
            && !model
                .rsplit_once(':')
                .is_some_and(|(_, suffix)| LEVELS.contains(&suffix))
    });
    if !valid {
        return Err("pi needs an exact provider/id; use --effort separately");
    }
    let mut lines = vec![format!("/model {model}")];
    if let Some(level) = effort {
        if !LEVELS.contains(&level) {
            return Err(
                "invalid pi thinking level; use off, minimal, low, medium, high, xhigh or max",
            );
        }
        lines.push(format!("/thinking {level}"));
    }
    Ok(lines)
}

/// The active filtered model selector, not a completed notice or picker in
/// history. Only stock cancellation chrome proves Escape is the right key.
/// Captured: pi 1.6.1, 2026-11-29, sealed private tmux 120x40 and scoped 80x32.
#[must_use]
pub fn model_picker_miss(input: ScreenInput<'_>, expected: &str) -> bool {
    let ScreenInput::Styled(text) = input else {
        return false;
    };
    let Ok(screen) = StyledScreen::parse(text) else {
        return false;
    };
    let mut offset = 0;
    let rows: Vec<_> = screen
        .text()
        .split_inclusive('\n')
        .filter_map(|raw| {
            let row = (raw.trim_end(), offset);
            offset += raw.len();
            (!row.0.is_empty()).then_some(row)
        })
        .collect();
    let [earlier @ .., (hint, _), (lower, _), (cwd, _), (footer, _)] = rows.as_slice() else {
        return false;
    };
    if hint.trim_start() != "Enter to select · Ctrl+S to set as default · Escape/Ctrl+C to cancel"
        || !rule(lower)
        || !(cwd.starts_with('/') || cwd.starts_with('~'))
        || usage_footer(footer).is_none()
    {
        return false;
    }
    let Some(upper) = earlier.iter().rposition(|(row, _)| rule(row)) else {
        return false;
    };
    let Some(((rail, _), body)) = earlier.get(upper..).and_then(|rows| rows.split_first()) else {
        return false;
    };
    if rail != lower {
        return false;
    }
    let search = match body {
        [("Only showing models from configured providers. Use /login to add providers.", _), search, ..]
        | [("Scope: all | scoped", _), ("tab scope (all/scoped)", _), search, ..] => search,
        _ => return false,
    };
    search.0.strip_prefix("> ") == Some(expected)
        && search
            .0
            .char_indices()
            .any(|(i, _)| screen.inverse_at(search.1 + i) == Some(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pi_model_commands_paste_model_then_thinking() {
        assert_eq!(
            model_commands("fakep/gamma-3", Some("high")).unwrap(),
            ["/model fakep/gamma-3", "/thinking high"]
        );
        assert_eq!(
            model_commands("fakep/gamma-3", None).unwrap(),
            ["/model fakep/gamma-3"]
        );
        for invalid in [
            "x:high",
            "opus",
            "",
            "/id",
            "fakep/",
            "fakep/gamma-3:high",
            "fakep/id\r/model other",
        ] {
            assert!(model_commands(invalid, None).is_err(), "{invalid:?}");
        }
        assert!(model_commands("fakep/gamma-3", Some("high\n/new")).is_err());
    }

    #[test]
    fn pi_model_picker_matches_only_the_active_filtered_selector() {
        let (_, picker) =
            include_str!("../../tests/fixtures/screen_live_model_picker_1.6.1.styled.txt")
                .split_once('\n')
                .unwrap();
        let model = "fakep/no-such-id";
        assert!(model_picker_miss(ScreenInput::Styled(picker), model));
        let (_, scoped) =
            include_str!("../../tests/fixtures/screen_live_model_picker_scoped_1.6.1.styled.txt")
                .split_once('\n')
                .unwrap();
        assert!(model_picker_miss(ScreenInput::Styled(scoped), model));
        assert!(!model_picker_miss(ScreenInput::Styled(picker), "other/id"));
        for forged in [
            picker.replace("Escape/Ctrl+C to cancel", "Ctrl+C to cancel"),
            picker.replace("Only showing models", "Other dialog showing models"),
            picker.replace("\x1b[7m", "\x1b[0m"),
            format!("{picker}another active editor\n"),
        ] {
            assert!(!model_picker_miss(ScreenInput::Styled(&forged), model));
        }
    }
}
