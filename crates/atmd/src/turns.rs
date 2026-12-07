//! One run's trace: the turns the tracker opens and ends, and the steps the dialect reads in them. Steps are not
//! saved: they are numbered in the order the dialect yields them over the run's output, so reading the output again
//! from its start gives them back. What the output does not hold (when a turn began and ended, who started it, who
//! interrupted it) is saved as a `Mark`, one JSON line each in `agents/<id>/turns`.

use atm_core::address::Address;
use atm_core::harness::TurnUsage;
use atm_core::step::{Step, StepKind};
use atm_protocol::{Ended, TraceLine, TurnEnd, TurnStart};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ops::Range;

/// The longest step label status gives, in characters.
const LABEL: usize = 60;

/// The most bytes of a thinking or text step's text the trace keeps; the rest is cut, marked with "…".
pub const STEP_TEXT: usize = 64 * 1024;

/// A turn's beginning or end. The end holds the counters the adapter attributed to this turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mark {
    Began {
        turn: u64,
        /// Milliseconds since the Unix epoch.
        at: u64,
        /// The message that started it, and its sender.
        message: Option<String>,
        from: Option<Address>,
        /// The schedule whose firing started it, which has no sender.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schedule: Option<String>,
        /// How many steps of the run came before it.
        after: u64,
    },
    /// The harness began producing steps before acknowledging its starting message.
    Attributed {
        turn: u64,
        message: String,
        from: Option<Address>,
        schedule: Option<String>,
        after: u64,
    },
    Ended {
        turn: u64,
        at: u64,
        how: Ended,
        after: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TurnUsage>,
    },
}

/// The open turn, as status shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Open {
    pub turn: u64,
    pub since: u64,
    pub message: Option<String>,
    pub from: Option<Address>,
    pub schedule: Option<String>,
    /// The latest step's label.
    pub step: Option<String>,
}

#[derive(Debug, Default)]
pub struct Trace {
    lines: Vec<TraceLine>,
    /// Where each turn's lines begin, and its number, in order: what a read picks is found without a scan.
    starts: Vec<(usize, u64)>,
    /// Steps read so far in this run.
    steps: u64,
    turns: u64,
    open: Option<Open>,
    /// Where each tool result's body is: the offset of the output line that yielded it, and its place among that
    /// line's results.
    results: HashMap<u64, (u64, usize)>,
}

impl Trace {
    /// The trace as it stood: `marks` as saved, and the run's steps in order with where each was read.
    pub fn rebuild(marks: Vec<Mark>, steps: Vec<(StepKind, u64, usize)>) -> Trace {
        let mut trace = Trace::default();
        let mut steps = steps.into_iter();
        for mark in marks {
            let after = match &mark {
                Mark::Began { after, .. }
                | Mark::Attributed { after, .. }
                | Mark::Ended { after, .. } => *after,
            };
            while trace.steps < after {
                let Some((kind, offset, nth)) = steps.next() else {
                    break;
                };
                trace.step(kind, offset, nth);
            }
            trace.apply(mark);
        }
        for (kind, offset, nth) in steps {
            trace.step(kind, offset, nth);
        }
        trace
    }

    /// One step, read from the output line at `offset`; `nth` counts that line's tool results before it. A step
    /// outside any turn is counted, so the numbers stay the dialect's, but not shown.
    pub fn step(&mut self, mut kind: StepKind, offset: u64, nth: usize) {
        if let StepKind::Thinking { text } | StepKind::Text { text } = &mut kind {
            cut(text, STEP_TEXT);
        }
        self.steps += 1;
        let n = self.steps;
        if let StepKind::ToolResult { .. } = kind {
            self.results.insert(n, (offset, nth));
        }
        let Some(open) = &mut self.open else { return };
        if let Some(label) = label(&kind) {
            open.step = Some(label);
        }
        self.lines.push(TraceLine::Step(Step {
            n,
            turn: open.turn,
            kind,
        }));
    }

    /// A turn begins at `at`; the mark to save. `message` started it, sent by `from`, or for a firing by
    /// `schedule`.
    pub fn begin(
        &mut self,
        at: u64,
        message: Option<String>,
        from: Option<Address>,
        schedule: Option<String>,
    ) -> Mark {
        let mark = Mark::Began {
            turn: self.turns + 1,
            at,
            message,
            from,
            schedule,
            after: self.steps,
        };
        self.apply(mark.clone());
        mark
    }

    /// Attach a late acknowledgement to the existing turn, keeping its number, start time and steps.
    pub fn attribute(
        &mut self,
        message: String,
        from: Option<Address>,
        schedule: Option<String>,
    ) -> Option<Mark> {
        let open = self.open.as_ref().filter(|open| open.message.is_none())?;
        let mark = Mark::Attributed {
            turn: open.turn,
            message,
            from,
            schedule,
            after: self.steps,
        };
        self.apply(mark.clone());
        Some(mark)
    }

    /// The open turn ends at `at`; the mark to save, if one was open.
    pub fn end(&mut self, at: u64, how: Ended, usage: Option<TurnUsage>) -> Option<Mark> {
        let mark = Mark::Ended {
            turn: self.open.as_ref()?.turn,
            at,
            how,
            after: self.steps,
            usage,
        };
        self.apply(mark.clone());
        Some(mark)
    }

    fn apply(&mut self, mark: Mark) {
        match mark {
            Mark::Began {
                turn,
                at,
                message,
                from,
                schedule,
                after: _,
            } => {
                self.turns = self.turns.max(turn);
                self.open = Some(Open {
                    turn,
                    since: at,
                    message: message.clone(),
                    from: from.clone(),
                    schedule: schedule.clone(),
                    step: None,
                });
                self.starts.push((self.lines.len(), turn));
                self.lines.push(TraceLine::Turn(TurnStart {
                    turn,
                    at,
                    message,
                    from,
                    schedule,
                }));
            }
            Mark::Attributed {
                turn,
                message,
                from,
                schedule,
                ..
            } => {
                if let Some(open) = self.open.as_mut().filter(|open| open.turn == turn) {
                    open.message = Some(message.clone());
                    open.from = from.clone();
                    open.schedule = schedule.clone();
                    if let Some(TraceLine::Turn(head)) = self
                        .starts
                        .last()
                        .and_then(|&(at, _)| self.lines.get_mut(at))
                    {
                        head.message = Some(message);
                        head.from = from;
                        head.schedule = schedule;
                    }
                }
            }
            Mark::Ended {
                turn,
                at,
                how,
                usage,
                ..
            } => {
                if self.open.as_ref().is_some_and(|open| open.turn == turn) {
                    self.open = None;
                }
                self.lines.push(TraceLine::Ended(TurnEnd {
                    turn,
                    at,
                    how,
                    usage,
                }));
            }
        }
    }

    pub fn open(&self) -> Option<&Open> {
        self.open.as_ref()
    }

    /// The number of the latest turn begun.
    pub fn latest(&self) -> u64 {
        self.turns
    }

    /// How turn `turn` ended, once it has.
    pub fn ended(&self, turn: u64) -> Option<&Ended> {
        self.lines.iter().rev().find_map(|line| match line {
            TraceLine::Ended(end) if end.turn == turn => Some(&end.how),
            _ => None,
        })
    }

    /// Where tool result `n`'s body is: its line's offset and its place among that line's results.
    pub fn result(&self, n: u64) -> Option<(u64, usize)> {
        self.results.get(&n).copied()
    }

    /// Where the lines of the latest `turns` turns are (of those numbered below `before`, when given), and where
    /// the trace ends, for following from there. Copies nothing: [`Trace::lines`] reads them in batches.
    pub fn span(&self, turns: usize, before: Option<u64>) -> (Range<usize>, usize) {
        // Turns below `before`: they come first, numbered in order.
        let kept = before.map_or(self.starts.len(), |before| {
            self.starts.partition_point(|(_, turn)| *turn < before)
        });
        let end = self
            .starts
            .get(kept)
            .map_or(self.lines.len(), |(at, _)| *at);
        let start = kept
            .checked_sub(turns.max(1))
            .and_then(|first| self.starts.get(first))
            .or(self.starts.first().filter(|_| kept > 0))
            .map_or(end, |(at, _)| *at);
        (start..end, self.lines.len())
    }

    /// The latest lines of `span` that take at most `cap` bytes as JSON lines: where they start, and, when that is
    /// inside a turn, the lines to send first: the one its turn began with, and a [`TraceLine::Cut`] saying how
    /// many after it are left out. It stops measuring once `cap` is reached, so the caller holds the agent's lock
    /// for no longer than that.
    pub fn fit(&self, span: Range<usize>, cap: usize) -> (usize, Vec<TraceLine>) {
        let mut start = span.end.min(self.lines.len());
        let mut room = cap;
        while start > span.start {
            let Some(line) = self.lines.get(start - 1) else {
                break;
            };
            let size = serde_json::to_vec(line).map_or(0, |bytes| bytes.len()) + 1;
            if size > room {
                break;
            }
            room -= size;
            start -= 1;
        }
        if start <= span.start || matches!(self.lines.get(start), Some(TraceLine::Turn(_))) {
            return (start, Vec::new());
        }
        let turn = self.starts.partition_point(|(at, _)| *at <= start);
        let Some((at, head)) = turn
            .checked_sub(1)
            .and_then(|turn| self.starts.get(turn))
            .and_then(|(at, _)| Some((*at, self.lines.get(*at)?)))
        else {
            return (start, Vec::new());
        };
        let mut first = vec![head.clone()];
        if let TraceLine::Turn(t) = head {
            first.push(TraceLine::Cut {
                turn: t.turn,
                left_out: (start - at - 1) as u64,
            });
        }
        (start, first)
    }

    /// At most `max` lines from `from`, up to `to`: a caller holding the agent's lock copies a little at a time.
    pub fn lines(&self, from: usize, to: usize, max: usize) -> Vec<TraceLine> {
        let to = to.min(self.lines.len()).min(from.saturating_add(max));
        self.lines.get(from..to).unwrap_or_default().to_vec()
    }

    /// All the lines of [`Trace::span`], and where the trace ends.
    #[cfg(test)]
    pub fn read(&self, turns: usize, before: Option<u64>) -> (Vec<TraceLine>, usize) {
        let (span, end) = self.span(turns, before);
        (self.lines(span.start, span.end, usize::MAX), end)
    }
}

/// What status shows for a step: a tool call as its tool and label, "thinking", "writing". A tool result leaves the
/// call's label.
fn label(kind: &StepKind) -> Option<String> {
    match kind {
        StepKind::ToolCall { tool, label } => Some(short(&format!("{tool} {label}"))),
        StepKind::Thinking { .. } => Some("thinking".into()),
        StepKind::Text { .. } => Some("writing".into()),
        StepKind::ToolResult { .. } => None,
    }
}

/// Cuts `text` to at most `max` bytes, at a character's edge, ending it with "…".
fn cut(text: &mut String, max: usize) {
    if text.len() <= max {
        return;
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push('…');
}

/// `text` on one line, at most `LABEL` characters.
fn short(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > LABEL {
        let mut cut: String = flat.chars().take(LABEL - 1).collect();
        cut.push('…');
        cut
    } else {
        flat
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(tool: &str, label: &str) -> StepKind {
        StepKind::ToolCall {
            tool: tool.into(),
            label: label.into(),
        }
    }

    fn result(call: u64) -> StepKind {
        StepKind::ToolResult {
            call: Some(call),
            ok: true,
            size: 10,
        }
    }

    fn think() -> StepKind {
        StepKind::Thinking { text: "hm".into() }
    }

    fn ada() -> Address {
        Address::Person("ada".into())
    }

    /// Two turns, the second still open, with a step before the first and one between them.
    fn played() -> (Trace, Vec<Mark>, Vec<(StepKind, u64, usize)>) {
        let steps = vec![
            (think(), 0, 0),
            (call("Read", "a.rs"), 100, 0),
            (result(2), 200, 0),
            (
                StepKind::Text {
                    text: "done".into(),
                },
                300,
                0,
            ),
            (think(), 400, 0),
            (call("Bash", "cargo test"), 500, 0),
            (result(6), 600, 0),
            (result(6), 600, 1),
        ];
        let mut trace = Trace::default();
        let mut marks = Vec::new();
        let mut steps_in = steps.clone().into_iter();
        let mut feed = |trace: &mut Trace, count: usize| {
            for (kind, offset, nth) in steps_in.by_ref().take(count) {
                trace.step(kind, offset, nth);
            }
        };
        feed(&mut trace, 1);
        marks.push(trace.begin(1_000, Some("m1".into()), Some(ada()), None));
        feed(&mut trace, 3);
        marks.extend(trace.end(2_000, Ended::Answered, None));
        feed(&mut trace, 1);
        marks.push(trace.begin(3_000, Some("m4".into()), Some(ada()), None));
        feed(&mut trace, 3);
        (trace, marks, steps)
    }

    #[test]
    fn steps_belong_to_the_open_turn_and_keep_the_dialects_numbers() {
        let (trace, _, _) = played();
        let (lines, len) = trace.read(5, None);
        assert_eq!(len, lines.len());
        let shown: Vec<String> = lines
            .iter()
            .map(|line| match line {
                TraceLine::Turn(t) => format!("turn {} at {}", t.turn, t.at),
                TraceLine::Step(s) => format!("{}:{}", s.turn, s.n),
                TraceLine::Ended(e) => format!("ended {} at {}", e.turn, e.at),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            shown,
            [
                "turn 1 at 1000",
                "1:2",
                "1:3",
                "1:4",
                "ended 1 at 2000",
                "turn 2 at 3000",
                "2:6",
                "2:7",
                "2:8"
            ]
        );
        assert_eq!(
            trace.open(),
            Some(&Open {
                turn: 2,
                since: 3_000,
                message: Some("m4".into()),
                from: Some(ada()),
                schedule: None,
                step: Some("Bash cargo test".into()),
            })
        );
        assert_eq!(trace.result(7), Some((600, 0)));
        assert_eq!(trace.result(8), Some((600, 1)));
        assert_eq!(trace.result(6), None, "a call has no body");
    }

    #[test]
    fn legacy_end_marks_rebuild_without_usage() {
        let mut trace = Trace::default();
        let began = trace.begin(1_000, None, None, None);
        let old = r#"{"ended":{"turn":1,"at":2000,"how":{"kind":"answered"},"after":0}}"#;
        let ended = serde_json::from_str(old).unwrap();
        let rebuilt = Trace::rebuild(vec![began, ended], Vec::new());
        let (lines, _) = rebuilt.read(1, None);
        assert_eq!(
            lines.last(),
            Some(&TraceLine::Ended(TurnEnd {
                turn: 1,
                at: 2_000,
                how: Ended::Answered,
                usage: None,
            }))
        );
    }

    #[test]
    fn the_same_marks_and_steps_rebuild_the_same_trace() {
        let (trace, marks, steps) = played();
        // As saved: one JSON line each.
        let saved: Vec<String> = marks
            .iter()
            .map(|m| serde_json::to_string(m).unwrap())
            .collect();
        let marks: Vec<Mark> = saved
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let rebuilt = Trace::rebuild(marks, steps);
        assert_eq!(rebuilt.read(9, None), trace.read(9, None));
        assert_eq!(rebuilt.open(), trace.open());
        assert_eq!(rebuilt.result(8), Some((600, 1)));
        // And it carries on numbering where the first left off.
        let mut rebuilt = rebuilt;
        rebuilt.step(think(), 700, 0);
        assert_eq!(
            rebuilt.end(4_000, Ended::Stopped, None).map(|m| match m {
                Mark::Ended { turn, after, .. } => (turn, after),
                _ => (0, 0),
            }),
            Some((2, 9))
        );
        assert_eq!(
            rebuilt.begin(5_000, None, None, None),
            Mark::Began {
                turn: 3,
                at: 5_000,
                message: None,
                from: None,
                schedule: None,
                after: 9,
            }
        );
    }

    #[test]
    fn late_acknowledgement_updates_the_existing_head_and_replays_from_the_journal() {
        let mut trace = Trace::default();
        let began = trace.begin(17, None, None, None);
        trace.step(think(), 12, 0);
        let attributed = trace
            .attribute("m3".into(), None, Some("s2".into()))
            .unwrap();
        let rebuilt = Trace::rebuild(vec![began, attributed], vec![(think(), 12, 0)]);
        for trace in [trace, rebuilt] {
            let (lines, _) = trace.read(1, None);
            assert_eq!(lines.len(), 2);
            assert!(matches!(&lines[0], TraceLine::Turn(head)
                if head.turn == 1 && head.at == 17 && head.message.as_deref() == Some("m3")
                    && head.schedule.as_deref() == Some("s2")));
            let open = trace.open().unwrap();
            assert_eq!(open.message.as_deref(), Some("m3"));
            assert_eq!(open.step.as_deref(), Some("thinking"));
        }
    }

    #[test]
    fn read_back_goes_by_whole_turns() {
        let (trace, _, _) = played();
        let turn_of = |lines: &[TraceLine]| -> Vec<u64> {
            lines
                .iter()
                .filter_map(|l| match l {
                    TraceLine::Turn(t) => Some(t.turn),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(turn_of(&trace.read(1, None).0), [2]);
        assert_eq!(turn_of(&trace.read(0, None).0), [2], "at least one");
        assert_eq!(turn_of(&trace.read(2, None).0), [1, 2]);
        let (earlier, end) = trace.read(1, Some(2));
        assert_eq!(turn_of(&earlier), [1]);
        assert_eq!(earlier.len(), 5);
        assert_eq!(end, 9);
        assert_eq!(trace.read(3, Some(1)).0, []);
        assert_eq!(trace.lines(7, usize::MAX, 64).len(), 2);
        assert_eq!(trace.lines(99, usize::MAX, 64), []);
        assert_eq!(Trace::default().read(1, None), (vec![], 0));
    }

    #[test]
    fn a_read_takes_its_lines_a_batch_at_a_time() {
        let (trace, _, _) = played();
        let (span, end) = trace.span(2, None);
        assert_eq!((span.clone(), end), (0..9, 9));
        let mut read = Vec::new();
        let mut at = span.start;
        while at < span.end {
            let batch = trace.lines(at, span.end, 4);
            assert!(!batch.is_empty() && batch.len() <= 4);
            at += batch.len();
            read.extend(batch);
        }
        assert_eq!(read, trace.read(2, None).0);
        assert_eq!(trace.lines(3, 5, 64).len(), 2, "never past `to`");
    }

    #[test]
    fn labels_are_short_and_a_result_keeps_its_calls() {
        let mut trace = Trace::default();
        trace.begin(0, None, None, None);
        trace.step(call("Bash", &format!("echo {}", "x ".repeat(80))), 0, 0);
        let label = trace.open().and_then(|o| o.step.clone()).unwrap();
        assert_eq!(label.chars().count(), LABEL);
        assert!(label.starts_with("Bash echo x x") && label.ends_with('…'));
        trace.step(result(1), 0, 0);
        assert_eq!(trace.open().and_then(|o| o.step.clone()), Some(label));
        trace.step(
            StepKind::Text {
                text: "a\nb".into(),
            },
            0,
            0,
        );
        assert_eq!(
            trace.open().and_then(|o| o.step.as_deref()),
            Some("writing")
        );
        assert!(trace.end(1, Ended::Answered, None).is_some());
        assert_eq!(trace.end(2, Ended::Answered, None), None, "no turn open");
    }

    #[test]
    fn a_long_text_is_cut_and_a_read_keeps_its_latest_lines_within_its_bytes() {
        let mut t = Trace::default();
        t.begin(0, None, None, None);
        let long = "é".repeat(STEP_TEXT);
        t.step(StepKind::Text { text: long }, 0, 0);
        let Some(TraceLine::Step(Step {
            kind: StepKind::Text { text },
            ..
        })) = t.lines.last()
        else {
            panic!("{:?}", t.lines.last())
        };
        assert!(
            text.len() <= STEP_TEXT && text.ends_with("…"),
            "{}",
            text.len()
        );
        for n in 0..10 {
            t.step(call("Bash", &format!("step {n}")), 0, 0);
        }
        let (span, _) = t.span(1, None);
        // All of it fits: nothing is cut.
        assert_eq!(t.fit(span.clone(), usize::MAX), (span.start, Vec::new()));
        // Room for three lines of the ten: the latest three, after the line its turn began with.
        let size = |line: &TraceLine| serde_json::to_vec(line).unwrap().len() + 1;
        let room: usize = t.lines[span.end - 3..span.end].iter().map(size).sum();
        let (start, first) = t.fit(span.clone(), room);
        assert_eq!(start, span.end - 3);
        // The turn's first line, then how many of the lines after it are left out: all but the latest three.
        assert!(
            matches!(
                first.as_slice(),
                [
                    TraceLine::Turn(TurnStart { turn: 1, .. }),
                    TraceLine::Cut {
                        turn: 1,
                        left_out
                    }
                ] if *left_out == (span.len() - 1 - 3) as u64
            ),
            "{first:?}"
        );
    }
}
