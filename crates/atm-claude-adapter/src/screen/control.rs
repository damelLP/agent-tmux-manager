//! Lifecycle observations extend, but do not change, the legacy observer.
//!
//! Captured: Claude Code 2.1.325, 2026-11-14, sealed P1 private tmux.
//! See the fixture README. Trust paths are facts, never authorization. Prefixes
//! above the first complete header are uninterpreted shell output, except that
//! Claude editor/transcript chrome there vetoes freshness. A second header is
//! history, not a reason to discard an existing conversation.
//! Column-0 `❯ ` and `● ` lines above the header veto freshness, including
//! shell prompts and service-status output.
//!
//! Captured: Claude Code 2.1.326, 2026-11-17, sealed fake-API TUI.
//! The busy auto-mode footer places `esc to interrupt` before the optional
//! agents hint. Only that exact segment is recognized; the transcript still
//! determines Running. Synthetic completed/fresh-history twins with the busy
//! footer fail closed rather than supplying idle/fresh readiness. Manual busy
//! mode has no capture and remains unsupported.
//!
//! Captured: claude 2.1.327, 2026-11-18, live capture-pane -p -e -N (lead), sanitized.
//! The auto-mode shell pill ends in `↓ to manage`; busy frames include
//! `esc to interrupt` immediately before that hint. Both forms use the same
//! two-space margin and still require transcript evidence for turn state.
//!
//! Captured: Claude Code 2.1.328, 2026-11-19, sealed local canned Messages API, tmux 3.8.
//! The shell pill adds `← for agents` immediately before `↓ to manage` and
//! after `esc to interrupt` when busy. The rest of the row is unchanged.
//!
//! Captured: Claude Code 2.1.327, 2026-11-22, tmux capture-pane -p -e -N.
//! A monitor pill has the same managed layout; that idle frame has no
//! interrupt or agents hint. The completed turn still comes from the
//! transcript, not the pill.
//!
//! Captured: Claude Code 2.1.331, 2026-11-24, sealed rig (canned Messages API),
//! tmux 3.8 capture-pane -p -e -N. With a monitor pill (`1 monitor`) or a mixed
//! pill (`1 shell, 1 monitor`), the footer drops `↓ to manage` once the composer
//! holds text: a typed draft, atm's own pasted reference, or a pasted `/clear`
//! under its completion menu. That row is read only over a composer that holds
//! text; over an empty one no capture shows it and it stays unknown. Beside a
//! running turn, or a user's shell command in the foreground, both pills keep
//! `esc to interrupt` before `↓ to manage`, and the transcript still decides the
//! turn; a draft typed during that turn removes both hints. The agents hint
//! beside these pills has no capture and stays unknown.
//!
//! Captured: Claude Code 2.1.327, 2026-11-24, tmux capture-pane -p -e (lead
//! seat, sanitized). A shell pill before an artifact pill (`1 shell · ⧉ label`)
//! loses `↓ to manage` the same way once the composer holds text and keeps both
//! pills. That row too is read only over a composer that holds text.
//!
//! Captured: Claude Code 2.1.331, 2026-11-24, sealed rig (canned Messages API),
//! tmux 3.8 capture-pane -p -e -N. One Down gives the footer's task pill the
//! focus, whether it counts a shell, a monitor or both: the pill is drawn
//! inverse and the composer loses its cursor cell. Over an empty composer
//! `↓ to manage` becomes `enter to view tasks`. Over a composer that holds
//! text no hint is drawn, so the row is the pill alone, the very text of a
//! draft's footer; Enter there opens the task view (the list of tasks when
//! there are two) and leaves the draft unsubmitted. Escape returns the
//! passive frame, and a paste takes the focus back from a pill focused over
//! an empty composer. So a styled footer row with an inverse cell is not read,
//! in any footer layout and whatever its text says. The shell pill has the
//! same passive forms as the others, `1 shell · ↓ to manage` and, over a draft,
//! `1 shell` alone. That bare row is also what 2.1.325 draws over an empty
//! composer, and a frame rarely shows its version, so it is still read there.
//! A 2.1.331 composer that holds only spaces is drawn under that bare row and
//! reads Empty, as a spaces-only draft does under every footer; the staged
//! check then refuses the Enter.
//!
//! Captured: Claude Code 2.1.330, 2026-11-23, tmux capture-pane -p -e -N of an
//! idle lead pane and of a sealed rig seat (canned Messages API), sanitized.
//! Under its footer the background-agent list shows a bold `● main` in the
//! default colour over a grey (38;5;246) `◯ general-purpose` row, and the keys
//! go to the main composer. Down puts a `❯` pointer on a row, draws that row
//! in the suggestion colour (38;5;153) and replaces the mode footer with a
//! selection hint; Enter on the helper shows its transcript under a grey
//! `◯ main` and a bold `● general-purpose`. Only the first render is read. A
//! terminal that makes Claude Code draw direct (RGB) colours, or a theme whose
//! passive grey is not index 246, reads unknown.
//! In the rig a background shell beside the running helper made the pill
//! `2 background tasks` (the generic label for mixed task types), and the
//! helper's tokens kept an up arrow until its first tool use; both are read,
//! in the list and in the ordinary footer. With no shell there is no pill:
//! the footer is `(shift+tab to cycle) · ↓ to manage`, and the first Down
//! selects the main row. For some seconds after a helper ends the footer adds
//! `/tasks to see subagents`; that row stays unknown. Once the composer holds
//! text the footer drops its hints: `↓ to manage` goes, and `esc to interrupt`
//! too while a main turn runs, so the spinner is then the only running
//! evidence. With a pill, the first Down focuses the pill (inverse, `enter to
//! view tasks`) while both list rows keep their passive render; an inverse
//! cell on the footer row is refused.
//!
//! Captured: Claude Code 2.1.330, 2026-11-23, sealed rig (canned Messages API),
//! tmux 3.8 capture-pane -p -e -N. Two helpers of two types draw one row each
//! under the main row, their type labels (`general-purpose`, `Explore`) padded
//! to a common column, and the turn ends on `✻ Waiting for 2 background agents
//! to finish`. Every cell of a passive helper row is grey 246; beside a
//! selected label the telemetry is drawn in the default colour. So any number
//! of helper rows is read, a label by its shape (one word), and each row cell
//! by cell. With two helpers the selection hint adds `ctrl+x ctrl+k to stop
//! all agents`. For about 30 s after one of them ends, the footer above the
//! remaining rows names `/tasks to see subagents`; that row stays unknown.
//!
//! Captured: Claude Code not recorded, not recorded, styled tmux viewport.
//! The same list with no pill, from the seat whose hold began this work. It
//! was read at first as an editor only, because that one frame proved neither
//! input focus nor a finished turn (2026-11-22). The 2.1.330 captures above
//! supplied both: the keys leave the main composer only while a row is
//! selected or the helper is viewed, both are drawn, and the sealed rig
//! delivered beside a running helper, under a pill and with none. So one rule
//! now reads every form. That routing was seen on 2.1.330 (bundle read and
//! sealed rig) and on 2.1.331 (sealed rig); the reader, like every rule here,
//! takes any version that draws the same cells.
//!
//! Captured: Claude Code 2.1.330, 2026-11-23, tmux capture-pane -e (sanitized).
//! A non-inverted artifact pill is mode chrome, not independent turn evidence.
//!
//! Captured: Claude Code not recorded, 2026-11-23, styled tmux viewport of a lead
//! seat (exact flags not recorded), sanitized. A shell count before the artifact
//! pill, with the manage hint, idle: `4 shells · ⧉ label · ↓ to manage`. Its
//! busy form, `esc to interrupt` before that hint, has no capture and is read
//! from a Synthetic twin only.
//!
//! Captured: Claude Code not recorded, 2026-11-23, styled tmux viewport (exact
//! flags not recorded), sanitized. A numeric artifact pill beside a running
//! turn in the cycle layout: `(shift+tab to cycle) · ⧉ 2 · esc to interrupt`.
//! Captured: Claude Code 2.1.332, 2026-11-26, live pane capture by org/chief.
//! A plain viewport shows a text title in the same slot, before the interrupt
//! hint. The regression applies synthetic passive style to that plain text.
//!
//! Captured: Claude Code 2.1.327, 2026-11-23, styled tmux viewport (exact flags
//! not recorded), sanitized. Shells and monitors in one pill, idle:
//! `2 shells, 1 monitor · ↓ to manage`.
use super::*;
use atm_core::harness_control::{
    ClearProof, ControlDialog, ControlKey, ControlPolicy, ControlScreen, SessionArrival,
};

const AUTO_MODE_FOOTER: &str = "⏵⏵ auto mode on (shift+tab to cycle)";

pub(super) const MODE_FOOTERS: [&str; 6] = [
    AUTO_MODE_FOOTER,
    "⏵⏵ auto mode on (shift+tab to cycle) · ← for agents",
    "⏵⏵ auto mode on (shift+tab to cycle) · esc to interrupt",
    "⏵⏵ auto mode on (shift+tab to cycle) · esc to interrupt · ← for agents",
    "⏸ manual mode on",
    "⏸ manual mode on · ← for agents",
];

/// Existing modes plus the shell-only task pill emitted by Claude 2.1.325.
/// Verified: installed 2.1.325 bundle, 2026-11-15, read-only footer assembly and
/// local_bash pluralization. The agents hint can precede or follow that pill;
/// other task pills stay unknown. MODE_FOOTERS remains the one mode-label list.
pub(super) fn mode_footer(footer: &str) -> bool {
    MODE_FOOTERS.contains(&footer) || background_shell_footer(footer)
}

pub(super) fn background_shell_footer(footer: &str) -> bool {
    let mut parts = footer.split(" · ");
    let Some(mode) = parts.next() else {
        return false;
    };
    if !MODE_FOOTERS.iter().copied().any(|known| {
        let known = known.strip_suffix(" · ← for agents").unwrap_or(known);
        known.strip_suffix(" (shift+tab to cycle)").unwrap_or(known) == mode
    }) {
        return false;
    }
    match (parts.next(), parts.next(), parts.next()) {
        (Some(count), None, None)
        | (Some(count), Some("← for agents"), None)
        | (Some("← for agents"), Some(count), None) => shell_count(count),
        _ => false,
    }
}

fn shell_count(value: &str) -> bool {
    task_count(value, "1 shell", " shells")
}

// Captured: Claude Code 2.1.330, 2026-11-23, sealed rig. A shell and a running
// helper together give the generic pill; its builder also has the singular.
fn task_pill(value: &str) -> bool {
    shell_count(value) || task_count(value, "1 background task", " background tasks")
}

fn monitor_count(value: &str) -> bool {
    task_count(value, "1 monitor", " monitors")
}

/// Monitors alone, or shells and then monitors.
fn monitor_pill(value: &str) -> bool {
    monitor_count(value)
        || value
            .split_once(", ")
            .is_some_and(|(shells, monitors)| shell_count(shells) && monitor_count(monitors))
}

// Captured: Claude Code 2.1.331, 2026-11-24, sealed rig; Claude Code 2.1.327,
// 2026-11-24, tmux capture-pane -p -e (lead seat). Once the composer holds
// text the footer drops `↓ to manage` and keeps its pills: a monitor or mixed
// pill, or a shell pill before an artifact pill. No capture shows such a row
// over an empty composer, so the editor read asks for the draft.
pub(super) fn draft_task_footer(footer: &str) -> bool {
    footer
        .strip_prefix("⏵⏵ auto mode on · ")
        .is_some_and(|pill| {
            monitor_pill(pill)
                || pill
                    .split_once(" · ⧉ ")
                    .is_some_and(|(shells, label)| shell_count(shells) && !label.contains(" · "))
        })
}

fn positive_decimal(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('0') && value.bytes().all(|c| c.is_ascii_digit())
}

pub(super) fn task_count(value: &str, singular: &str, plural_suffix: &str) -> bool {
    value == singular
        || value
            .strip_suffix(plural_suffix)
            .is_some_and(|count| count != "1" && positive_decimal(count))
}

const MANAGE_HINT: &str = " · ↓ to manage";

/// One helper's row: its type label, a free description, elapsed time, tokens.
fn helper_row(row: &str) -> Option<()> {
    // Captured: the labels of one list are padded to a common column.
    let (label, rest) = row.strip_prefix("  ◯ ")?.split_once("  ")?;
    // The description is free text. With none there is no gap to split at.
    let (_, telemetry) = rest.trim_start_matches(' ').rsplit_once("  ")?;
    // Captured: the arrow points up until the helper first uses a tool.
    let (elapsed, tokens) = telemetry
        .split_once(" · ↓ ")
        .or_else(|| telemetry.split_once(" · ↑ "))?;
    let tokens = tokens.strip_suffix(" tokens")?;
    let tokens = tokens.strip_suffix('k').unwrap_or(tokens);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let count = tokens.split_once('.').map_or_else(
        || digits(tokens),
        |(whole, frac)| digits(whole) && matches!(frac.as_bytes(), [b'0'..=b'9']),
    );
    // Read offline: the 2.1.330 bundle formats `Ns`, `Nm Ns`, `Nh Nm Ns` or
    // `Nd Nh Nm`.
    let units: Option<String> = elapsed
        .split(' ')
        .map(|part| {
            let unit = part.chars().next_back()?;
            let n = part.strip_suffix(unit)?;
            (digits(n) && !(n.len() > 1 && n.starts_with('0'))).then_some(unit)
        })
        .collect();
    (!label.is_empty()
        && !label.contains(' ')
        && matches!(units.as_deref(), Some("s" | "ms" | "hms" | "dhm"))
        && count)
        .then_some(())
}

/// Only the passive footer can be read as an editor or staged command.
pub(super) fn background_agent_footer<'a>(
    lines: &'a [&'a str],
    screen: &StyledScreen,
) -> Option<(&'a [&'a str], &'a str)> {
    let list = background_agent_list(lines, screen)?;
    list.passive.then_some((list.before, list.footer))
}

/// The list can still witness an active helper when it cannot expose an editor.
pub(super) fn background_agent_witnessed(lines: &[&str], screen: &StyledScreen) -> bool {
    background_agent_list(lines, screen).is_some()
}

struct BackgroundAgentList<'a> {
    before: &'a [&'a str],
    footer: &'a str,
    passive: bool,
}

/// The exact styled list occupies the terminal suffix, never scrollback. Its
/// measured colours add that no row is selected or viewed.
fn background_agent_list<'a>(
    lines: &'a [&'a str],
    screen: &StyledScreen,
) -> Option<BackgroundAgentList<'a>> {
    const MODE_COUNT: &str = "⏵⏵ auto mode on · ";
    // Captured: one row per helper under the main row.
    let helpers = lines
        .iter()
        .rev()
        .take_while(|row| helper_row(row).is_some())
        .count();
    if helpers == 0 {
        return None;
    }
    let [before @ .., footer, "", "  ● main"] = lines.get(..lines.len() - helpers)? else {
        return None;
    };
    let footer = footer.strip_prefix("  ")?;
    // Captured: with text in the composer the footer drops its hints.
    let mode = footer.strip_suffix(MANAGE_HINT).unwrap_or(footer);
    let mode = mode.strip_suffix(" · esc to interrupt").unwrap_or(mode);
    // Captured: a helper with no background shell draws no pill.
    let passive_mode =
        mode == AUTO_MODE_FOOTER || mode.strip_prefix(MODE_COUNT).is_some_and(task_pill);
    let mut rows = screen.text().split_inclusive('\n');
    let pill = rows
        .by_ref()
        .take(before.len())
        .map(str::len)
        .sum::<usize>();
    let pill_row = rows.next()?;
    // Captured: Claude Code 2.1.330, 2026-11-23, sealed rig, styled tmux
    // viewport. The focused pill over an empty composer has an inverse count
    // and an extra hint. Only the veto can use the list under this footer.
    if !passive_mode {
        let count = footer
            .strip_prefix(MODE_COUNT)?
            .strip_suffix(" · enter to view tasks")?;
        let start = pill + 2 + MODE_COUNT.len();
        if !task_count(count, "1 background task", " background tasks")
            || !count.char_indices().all(|(offset, c)| {
                c.is_whitespace() || screen.inverse_at(start + offset) == Some(true)
            })
        {
            return None;
        }
    }
    let focused = (pill..pill + pill_row.len()).any(|at| screen.inverse_at(at) == Some(true));
    let mut at = pill + pill_row.len() + rows.next()?.len();
    // Captured: 2.1.330 draws a passive main row bold in the default colour
    // and every cell of a passive helper row in grey 246. A selected row
    // takes the suggestion colour, a viewed one is bold.
    let mut passive = |bold, colour: Option<u8>| {
        let row = rows.next()?;
        let start = at;
        at += row.len();
        Some(row.char_indices().all(|(offset, c)| {
            let at = start + offset;
            c.is_whitespace()
                || (screen.bold_at(at) == Some(bold)
                    && screen.faint_at(at) == Some(false)
                    && screen.inverse_at(at) == Some(false)
                    && screen.foreground_index_at(at) == Some(colour))
        }))
    };
    let main = passive(true, None)?;
    let list = (0..helpers).try_fold(true, |all, _| Some(passive(false, Some(246))? && all))?;
    (main && list).then_some(BackgroundAgentList {
        before,
        footer,
        passive: passive_mode && !focused,
    })
}

fn managed_task_footer(row: &str) -> Option<&str> {
    let footer = row.trim_end_matches(' ').strip_prefix("  ")?;
    let pill = footer.strip_prefix("⏵⏵ auto mode on · ").or_else(|| {
        footer
            .strip_prefix("⏸ manual mode on · ")
            .filter(|pill| pill.starts_with("1 shell · "))
    })?;
    // Captured: over a draft the pill stands alone (see `draft_task_footer`).
    if monitor_pill(pill) {
        return Some(footer);
    }
    let pill = pill.strip_suffix(MANAGE_HINT)?;
    // Captured: beside a running turn the pill keeps the interrupt hint.
    if monitor_pill(pill.strip_suffix(" · esc to interrupt").unwrap_or(pill)) {
        return Some(footer);
    }
    let pill = pill.strip_suffix(" · ← for agents").unwrap_or(pill);
    let count = pill.strip_suffix(" · esc to interrupt").unwrap_or(pill);
    task_pill(count).then_some(footer)
}

pub(super) fn artifact_footer_candidate(row: &str) -> bool {
    let mode = row.trim_start();
    row.contains('⧉')
        && (mode.starts_with("⏵⏵ auto mode on") || mode.starts_with("⏸ manual mode on"))
}

// The 2.1.330 tmux capture uses a grey foreground for the passive label;
// SGR 2 faint came from the offline bundle reading. Selection or hover
// inverts the glyph and label.
fn artifact_mode_footer<'a>(row: &'a str, styled: &StyledScreen, index: usize) -> Option<&'a str> {
    const PILL: &str = " · ⧉ ";
    let footer = row.strip_prefix("  ")?;
    let (mode, pill) = footer.split_once(PILL)?;
    let (label, suffix) = pill
        .split_once(" · ")
        .map_or((pill, None), |(label, suffix)| (label, Some(suffix)));
    match (mode, suffix) {
        (AUTO_MODE_FOOTER, None) => {}
        (AUTO_MODE_FOOTER, Some("esc to interrupt"))
            if positive_decimal(label) || label.chars().any(char::is_alphabetic) => {}
        (mode, None | Some("↓ to manage" | "esc to interrupt · ↓ to manage"))
            if mode
                .strip_prefix("⏵⏵ auto mode on · ")
                .is_some_and(shell_count) => {}
        _ => return None,
    }
    if label.is_empty() || label.trim() != label || label.contains("  ") || label.contains('⧉') {
        return None;
    }
    let mut rows = styled.text().split_inclusive('\n');
    let start: usize = rows.by_ref().take(index).map(str::len).sum();
    rows.next()?;
    let at = start + 2 + mode.len() + PILL.len();
    let glyph_at = at - "⧉ ".len();
    // Keep the exact interrupt hint for the editor's independent turn check.
    (!rows.any(|row| !row.trim_matches([' ', '\n']).is_empty())
        && styled.inverse_at(glyph_at) == Some(false)
        && label
            .char_indices()
            .all(|(i, c)| c.is_whitespace() || styled.inverse_at(at + i) == Some(false)))
    .then_some(footer)
}

fn footer_row<'a>(
    row: &'a str,
    sgr: Option<(&StyledScreen, usize)>,
    legacy_mode: impl FnOnce(&str) -> bool,
) -> Option<&'a str> {
    // Captured: a pill that holds the focus is drawn inverse and takes Enter.
    if sgr.is_some_and(|(styled, index)| {
        let mut rows = styled.text().split_inclusive('\n');
        let start: usize = rows.by_ref().take(index).map(str::len).sum();
        let end = start + rows.next().map_or(0, str::len);
        (start..end).any(|at| styled.inverse_at(at) == Some(true))
    }) {
        return None;
    }
    if artifact_footer_candidate(row) {
        // Never let a malformed artifact become a padded right-hand notice.
        let (styled, index) = sgr?;
        return artifact_mode_footer(row, styled, index);
    }
    managed_task_footer(row).or_else(|| {
        let footer = legacy_footer(row);
        legacy_mode(footer).then_some(footer)
    })
}

fn legacy_footer(row: &str) -> &str {
    let row = row.trim();
    if let Some((left, right)) = row.split_once("  ") {
        let right = right.trim_start();
        // A misaligned pill continuation is not a separate right-aligned notice.
        if !right.starts_with(['·', '↓'])
            && !right.starts_with("esc to interrupt")
            && !right.contains(MANAGE_HINT)
        {
            return left;
        }
    }
    row
}

pub(super) fn editor_footer<'a>(
    row: &'a str,
    sgr: Option<(&StyledScreen, usize)>,
) -> Option<&'a str> {
    footer_row(row, sgr, |footer| {
        (footer.starts_with("⏵⏵ ") && MODE_FOOTERS.contains(&footer))
            || background_shell_footer(footer)
    })
}

fn control_footer<'a>(row: &'a str, sgr: Option<(&StyledScreen, usize)>) -> Option<&'a str> {
    footer_row(row, sgr, mode_footer)
}

pub const CONTROL_POLICY: ControlPolicy = ControlPolicy::new(
    SCREEN_TEXT_FORMAT,
    SessionArrival::AtStart,
    CLEAR_COMMAND,
    ClearProof::ChangedSession {
        start_source: Some("clear"),
    },
    1,
);

#[must_use]
pub fn observe_control_screen(
    input: ScreenInput<'_>,
    cursor: Option<ScreenCursor>,
) -> ControlScreen {
    let mut result = ControlScreen::default();
    let decoded;
    let (text, styled) = match input {
        ScreenInput::Plain(text) if cursor.is_none() => (text, None),
        ScreenInput::Styled(text) => {
            #[cfg(test)]
            DECODE_COUNT.with(|count| count.set(count.get() + 1));
            let Ok(screen) = StyledScreen::parse(text) else {
                return result;
            };
            decoded = screen;
            (decoded.text(), Some(&decoded))
        }
        _ => return result,
    };
    if text.chars().any(|c| c.is_control() && c != '\n') {
        return result;
    }
    let mut lines: Vec<_> = text.lines().map(|s| s.trim_end_matches(' ')).collect();
    while lines.last().is_some_and(|s| s.is_empty()) {
        lines.pop();
    }
    result.facts = inspect_prepared(text, styled).0;
    if let Some(trust) = trust_dialog(&lines) {
        result.dialog = trust;
        return result;
    }
    if result.facts.dialog == DialogState::Permission {
        result.dialog = ControlDialog::Blocked;
        return result;
    }
    match styled.map(completion_draft) {
        Some(CompletionDraft::Recognised { .. }) => {
            result.dialog = ControlDialog::None;
            return result;
        }
        Some(CompletionDraft::Invalid) => return result,
        _ => {}
    }
    let header = lines.iter().enumerate().find_map(|(i, line)| {
        line.starts_with(" ▐▛███▛█   Claude Code v")
            .then(|| lines.get(i..).and_then(header_end).map(|end| (i, i + end)))
            .flatten()
    });
    // Under the witnessed agent list the mode footer is the row above it.
    let witnessed = styled
        .and_then(|screen| background_agent_footer(&lines, screen))
        .map(|read| read.0.len() + 1);
    lines.truncate(witnessed.unwrap_or(lines.len()));
    let Some((footer, before_footer)) = lines.split_last() else {
        return result;
    };
    let (footer, before_footer) = if footer.trim() == "Ctrl+Y to paste deleted text" {
        let Some(parts) = before_footer.split_last() else {
            return result;
        };
        parts
    } else {
        (footer, before_footer)
    };
    let sgr = styled.map(|screen| (screen, before_footer.len()));
    // The witnessed list has already matched its own footer row.
    let list_footer = witnessed.and_then(|_| footer.strip_prefix("  "));
    let Some(footer) = list_footer.or_else(|| control_footer(footer, sgr)) else {
        return result;
    };
    // Without a complete header, only already-recognized ordinary facts apply.
    if let Some((start, end)) = header {
        if let Some((facts, ..)) = editor_facts(&lines, styled, Some(end), before_footer, footer) {
            result.facts = facts;
        }
        if lines.get(..start).unwrap_or_default().iter().any(|line| {
            line.starts_with("❯ ")
                || line.starts_with("❯\u{a0}")
                || line.starts_with("● ")
                || artifact_footer_candidate(line)
                || control_footer(line, None).is_some()
        }) {
            result.facts.fresh_editor = FreshEditorEvidence::Unknown;
        }
    }
    if witnessed.is_some() {
        result.facts.fresh_editor = FreshEditorEvidence::Unknown;
    }
    if result.facts.dialog == DialogState::None
        && (header.is_some() || result.facts.turn != TurnState::Unknown)
    {
        result.dialog = ControlDialog::None;
        if let Some(lower) = before_footer.iter().rposition(|s| rule(s, '─')) {
            if let Some(top) = lines
                .get(..lower)
                .and_then(|s| s.iter().rposition(|s| rule(s, '─')))
            {
                let history = lines
                    .get(header.map_or(0, |(_, end)| end)..top)
                    .unwrap_or_default();
                result.conversation = history.iter().any(|s| {
                    s.trim()
                        .strip_prefix("❯ ")
                        .is_some_and(|s| !s.is_empty() && s != "/clear")
                }) && history.iter().any(|s| s.trim().starts_with("● "));
            }
        }
    }
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompletionDraft<'a> {
    Absent,
    Recognised { draft: &'a str, selected: &'a str },
    Invalid,
}

/// Captured completion layouts: above the editor with optional other matches,
/// or the older single item below it. Only Absent permits ordinary fallback.
/// Description wording is not command identity; the selected name must be whole.
/// No capture shows a menu between the editor and a recognized mode footer:
/// one row there is the opaque status slot and is never read as a menu.
pub(super) fn completion_draft(screen: &StyledScreen) -> CompletionDraft<'_> {
    parse_completion_draft(screen).unwrap_or(CompletionDraft::Invalid)
}

fn parse_completion_draft(screen: &StyledScreen) -> Option<CompletionDraft<'_>> {
    let mut lines: Vec<_> = screen
        .text()
        .lines()
        .map(|s| s.trim_end_matches(' '))
        .collect();
    while lines.last().is_some_and(|s| s.is_empty()) {
        lines.pop();
    }
    // Under the witnessed list the rows above it are judged as an ordinary frame.
    if let Some(read) = background_agent_footer(&lines, screen) {
        lines.truncate(read.0.len() + 1);
    }
    let Some(lower) = lines.iter().rposition(|s| rule(s, '─')) else {
        return Some(CompletionDraft::Absent);
    };
    let before = lines.get(..lower)?;
    let Some(top) = before.iter().rposition(|s| rule(s, '─')) else {
        return Some(CompletionDraft::Absent);
    };
    let history = lines.get(..top)?;
    let below: Vec<_> = lines
        .get(lower + 1..)?
        .iter()
        .copied()
        .filter(|s| !s.is_empty())
        .collect();
    // Look only at the adjacent block. A damaged selector/margin must still veto
    // fallback when a command/description row identifies a completion candidate.
    let has_menu = |rows: &[&str]| {
        rows.iter().any(|s| {
            let row = s.trim_start_matches(' ');
            (s.starts_with(' ') && row.starts_with("❯ "))
                || row.split_once("  ").is_some_and(|(label, _)| {
                    label.starts_with('/') || label.starts_with('…') || label.contains(" /")
                })
        })
    };
    let mut above = &[][..];
    let mut end = history.len();
    while end > 0 {
        let prefix = history.get(..end)?;
        let Some(last) = prefix.iter().rposition(|s| !s.is_empty()) else {
            break;
        };
        let prefix = prefix.get(..last + 1)?;
        let start = prefix
            .iter()
            .rposition(|s| s.is_empty())
            .map_or(0, |i| i + 1);
        let block = prefix.get(start..)?;
        if has_menu(block) {
            // Retain gaps: an interrupted menu is invalid, not an absent popup.
            above = history.get(start..)?;
            break;
        }
        if !block.iter().all(|s| s.starts_with("     ")) {
            break;
        }
        end = start;
    }
    if above.is_empty() && end < history.len() && history.get(..end)?.iter().all(|s| s.is_empty()) {
        // Continuations reached the pane top without a command/selector row.
        return None;
    }
    let ordinary = editor(&lines, Some(screen));
    let (menu, above_editor) = if !above.is_empty() {
        (above, true)
    } else if ordinary.is_some()
        || below
            .last()
            .is_some_and(|footer| control_footer(footer, None).is_some())
    {
        // A recognized mode footer owns its opaque status slot, including in
        // manual mode. The ordinary/control readers still validate the frame.
        return Some(CompletionDraft::Absent);
    } else if has_menu(&below) {
        (below.as_slice(), false)
    } else {
        return Some(CompletionDraft::Absent);
    };
    if lines.get(top) != lines.get(lower)
        || (above_editor
            && !ordinary
                .as_ref()
                .is_some_and(|(facts, ..)| facts.input == InputState::Draft))
    {
        return None;
    }
    let [row] = lines.get(top + 1..lower)? else {
        return None;
    };
    let draft = row.strip_prefix("❯\u{a0}").filter(|s| !s.is_empty())?;
    let offset = screen
        .text()
        .split_inclusive('\n')
        .take(top + 1)
        .map(str::len)
        .sum::<usize>()
        + "❯\u{a0}".len();
    if draft
        .char_indices()
        .any(|(i, c)| !c.is_whitespace() && screen.faint_at(offset + i) != Some(false))
    {
        return None;
    }
    let mut selected = None;
    let mut commands = Vec::new();
    let mut description_start = None;
    for row in menu {
        let entry = row.strip_prefix("  ❯ ").map(|s| (s, true)).or_else(|| {
            above_editor
                .then(|| row.strip_prefix("    "))
                .flatten()
                .filter(|s| s.starts_with('/') || s.starts_with('…'))
                .map(|s| (s, false))
        });
        if let Some((label, is_selected)) = entry {
            let (command, description) = label.split_once("  ")?;
            if command.chars().any(char::is_whitespace) || description.trim().is_empty() {
                return None;
            }
            let column = row.chars().count() - description.trim_start().chars().count();
            if description_start.is_some_and(|start| start != column) {
                return None;
            }
            description_start = Some(column);
            if selected == Some(command) || (is_selected && commands.contains(&command)) {
                return None;
            }
            commands.push(command);
            if is_selected
                && (!command.strip_prefix('/').is_some_and(|name| {
                    !name.is_empty()
                        && name
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                }) || selected.replace(command).is_some())
            {
                return None;
            }
        } else if description_start != Some(row.len() - row.trim_start_matches(' ').len())
            || row.trim().is_empty()
            || row.contains('❯')
        {
            return None;
        }
    }
    Some(CompletionDraft::Recognised {
        draft,
        selected: selected?,
    })
}

fn trust_dialog(lines: &[&str]) -> Option<ControlDialog> {
    let body: Vec<_> = lines
        .iter()
        .enumerate()
        .map(|(i, s)| (i, s.trim()))
        .filter(|(_, s)| !s.is_empty())
        .collect();
    let [.., (no_index, no), (yes_index, yes), (_, _footer)] = body.as_slice() else {
        return None;
    };
    let selected = match (*no, *yes) {
        ("❯ No, exit", "Yes, I trust this folder") => false,
        ("No, exit", "❯ Yes, I trust this folder") => true,
        _ => return None,
    };
    // Validate the full chrome/path through the existing trust grammar. Only
    // normalize the already-verified pair of selection markers, not any prose.
    let mut canonical = lines.to_vec();
    *canonical.get_mut(*no_index)? = "❯ No, exit";
    *canonical.get_mut(*yes_index)? = "Yes, I trust this folder";
    let DialogState::FolderTrust { folder } = dialog(&canonical)? else {
        return None;
    };
    Some(ControlDialog::FolderTrust {
        folder,
        selected_accept: selected,
        select_accept: (!selected).then_some(ControlKey::Down),
        accept: ControlKey::Enter,
    })
}

#[cfg(test)]
mod decode_tests;
