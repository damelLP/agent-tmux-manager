//! Observe tmux itself, not the requested split targets, sizes or order.

use super::{default_layout, default_widths, open_pane, profile_rows, Launch, Tmux};
use crate::chat::tmux::test_server::{ask, with_server};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};

fn with_chat(columns: u16, rows: u16, test: impl FnOnce(&Tmux, &Launch)) {
    with_server(columns, rows, |dir, talk| {
        let exe = dir.join("part");
        fs::write(&exe, "#!/bin/sh\nexec /bin/cat\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["atm-chat-one", "atm-chat-two"] {
            symlink(&exe, dir.join(name)).unwrap();
        }
        let launch = Launch {
            exe,
            atm_core_home: None,
            home: Some(dir.into()),
            xdg_config_home: None,
            path: Some(dir.into()),
        };
        talk.mark("talk", None).unwrap();
        test(talk, &launch);
    });
}

// The placeholders don't mark themselves. Identify them by what tmux actually started, not their position.
fn started(suffix: &str) -> String {
    let launches = ask(&["list-panes", "-F", "#{pane_id} #{pane_start_command}"]);
    let ids: Vec<_> = launches
        .lines()
        .filter_map(|line| {
            let (id, cmd) = line.split_once(' ')?;
            cmd.trim_end_matches(['"', '\''])
                .ends_with(suffix)
                .then_some(id)
        })
        .collect();
    match ids.as_slice() {
        [id] => (*id).to_owned(),
        _ => panic!("expected one pane for {suffix}, found {ids:?} in:\n{launches}"),
    }
}

fn value(pane: &str, format: &str) -> String {
    ask(&["display-message", "-p", "-t", pane, format])
}

// [left, top, width, height], in cells; there is one separator between panes.
fn rect(pane: &str) -> [u16; 4] {
    value(
        pane,
        "#{pane_left} #{pane_top} #{pane_width} #{pane_height}",
    )
    .split_whitespace()
    .map(|n| n.parse().unwrap())
    .collect::<Vec<_>>()
    .try_into()
    .unwrap()
}

fn assert_below(upper: &str, lower: &str) {
    let [x, y, w, h] = rect(upper);
    let [left, top, width, _] = rect(lower);
    assert_eq!(
        [left, top, width],
        [x, y + h + 1, w],
        "{lower} directly below {upper}"
    );
}

fn split_beside(pane: &str) -> Tmux {
    Tmux {
        pane: ask(&[
            "split-window",
            "-hd",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            pane,
            "exec cat",
        ]),
    }
}

#[test]
fn default_parts_fit_the_original_talk_pane_without_taking_focus() {
    for (columns, rows, neighbor) in [(200, 50, false), (480, 120, false), (200, 50, true)] {
        with_chat(columns, rows, |talk, launch| {
            let w = if neighbor {
                split_beside(&talk.pane); // the width of the window is not the space available
                rect(&talk.pane)[2]
            } else {
                columns
            };
            let (a, b, c) = default_widths(w).unwrap();
            let list_rows = 32;
            let p = profile_rows(rows, list_rows).unwrap();
            default_layout(talk, launch, list_rows, Ok(Vec::new())).unwrap();
            assert_eq!(
                [
                    rect(&started(" chat agents")),
                    rect(&talk.pane),
                    rect(&started(" chat trace")),
                    rect(&started(" chat profile"))
                ],
                [
                    [0, 0, a, rows - p - 1],
                    [a + 1, 0, b, rows],
                    [a + b + 2, 0, c, rows],
                    [0, rows - p, a, p]
                ],
                "{columns}x{rows}, original talk width {w}"
            );
            assert_eq!(
                value(&talk.pane, "#{pane_active}"),
                "1",
                "talk keeps the keyboard"
            );
        });
    }
}

#[test]
fn default_layout_keeps_named_panes_and_restores_a_closed_one_in_order() {
    with_chat(200, 50, |talk, launch| {
        let arrange =
            || default_layout(talk, launch, 12, Ok(vec!["one".into(), "two".into()])).unwrap();
        let ids = || ask(&["list-panes", "-F", "#{pane_id}"]);
        arrange();
        // On the next `=`, find the built-in parts as if each had started up and marked its own pane.
        for role in ["agents", "trace", "profile"] {
            Tmux {
                pane: started(&format!(" chat {role}")),
            }
            .mark(role, None)
            .unwrap();
        }
        let (trace, one, two) = (
            started(" chat trace"),
            started("/atm-chat-one"),
            started("/atm-chat-two"),
        );
        assert_eq!(
            [value(&one, "#{@atm-pane}"), value(&two, "#{@atm-pane}")],
            ["one", "two"]
        );
        assert_below(&trace, &one);
        assert_below(&one, &two);
        assert_eq!(
            value(&talk.pane, "#{pane_active}"),
            "1",
            "= opens named panes without selecting them"
        );

        let before = ids();
        arrange();
        assert_eq!(ids(), before, "a second = should keep the same pane IDs");

        ask(&["kill-pane", "-t", &one]);
        arrange();
        let back = started("/atm-chat-one");
        assert_below(&trace, &back);
        assert_below(&back, &two); // the original second pane, not a replacement
    });
}

#[test]
fn open_pane_reuses_a_live_pane_and_opens_one_after_it_closes() {
    with_chat(200, 50, |talk, launch| {
        let ids = || ask(&["list-panes", "-F", "#{pane_id}"]);
        assert_eq!(open_pane(talk, launch, "one").unwrap(), "opened one");
        let one = started("/atm-chat-one");
        assert_eq!(value(&one, "#{@atm-pane} #{pane_active}"), "one 1");

        talk.select(&talk.pane).unwrap();
        let before = ids();
        let notice = open_pane(talk, launch, "one").unwrap();
        assert_eq!(ids(), before, "the window still has the same panes");
        assert_eq!(value(&one, "#{pane_active}"), "1");
        assert_eq!(notice, "one is open");

        ask(&["kill-pane", "-t", &one]);
        assert_eq!(open_pane(talk, launch, "one").unwrap(), "opened one");
        let reopened = started("/atm-chat-one");
        assert_ne!(reopened, one);
        assert_eq!(value(&reopened, "#{@atm-pane} #{pane_active}"), "one 1");
    });
}

#[test]
fn open_pane_selects_the_new_pane_below_trace_or_else_talk() {
    for has_trace in [true, false] {
        with_chat(200, 50, |talk, launch| {
            let side = split_beside(&talk.pane);
            side.mark(if has_trace { "trace" } else { "agents" }, None)
                .unwrap();
            // Without trace, ask from agents: falling back to the caller would be wrong.
            let (caller, anchor) = if has_trace {
                (talk, &side)
            } else {
                (&side, talk)
            };
            caller.select(&caller.pane).unwrap();
            open_pane(caller, launch, "one").unwrap();
            let one = started("/atm-chat-one");
            assert_below(&anchor.pane, &one);
            assert_eq!(
                value(&one, "#{pane_active}"),
                "1",
                "the new pane takes the keyboard"
            );
        });
    }
}
