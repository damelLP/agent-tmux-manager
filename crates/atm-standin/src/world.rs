//! The stand-in's whole state: one person, a cast of scripted agents, the message log and each agent's trace.
//! Every call is given the time, so tests drive the clock. Seat profiles are read from the demo home.

use crate::seats::{claude_model_pick, Seats};
use atm_core::address::Address;
use atm_core::id::{BadId, MessageId, SeatName};
use atm_core::limits::{MAX_IMAGE, MAX_IMAGE_COUNT, MAX_IMAGE_TOTAL};
use atm_core::message::{image_type, Image, Message};
use atm_core::paths::Paths;
use atm_core::seat::{ListEntry, SeatConfig, SeatView};
use atm_core::step::{Step, StepKind};
use atm_protocol::{
    code, AgentStatus, ChoiceKind, Ended, HistoryFileParams, Hold, Interrupted, ListResult,
    SeatChoicesResult, SeatNewParams, SeatUpdateParams, SendImage, SendParams, StartParams,
    StartResult, StatusLine, StepBody, StopResult, TraceLine, TurnEnd, TurnStart, WireError, Work,
};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::Arc;

pub(crate) struct Picture {
    pub info: Image,
    pub bytes: Arc<[u8]>,
}

const DEMO_FILES: [(&str, &[u8]); 4] = [
    (
        "/demo/build/report.html",
        include_bytes!("demo-report.html"),
    ),
    ("/demo/build/notes.md", include_bytes!("demo-notes.md")),
    // A valid empty ZIP archive: just the end-of-central-directory record.
    (
        "/demo/build/samples.zip",
        b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
    ),
    (
        "/demo/build/badge.png",
        include_bytes!("../../atm/src/web/assets/icon-192.png"),
    ),
];

/// Read each picture before acknowledging a send, so the client can remove its temporary file.
fn pictures(from: &Address, sent: &[SendImage]) -> Result<Vec<Picture>, WireError> {
    let invalid = |text: String| WireError::new(code::INVALID_PARAMS, text);
    if !sent.is_empty() && !matches!(from, Address::Person(_)) {
        return Err(WireError::new(
            code::REFUSED,
            "only a person sends pictures",
        ));
    }
    if sent.len() > MAX_IMAGE_COUNT {
        return Err(invalid(format!(
            "A message can have at most {MAX_IMAGE_COUNT} images"
        )));
    }
    let mut images: Vec<Picture> = Vec::new();
    let mut total = 0;
    for SendImage { number, path } in sent {
        let name = format!("Image #{number}");
        if *number == 0 {
            return Err(invalid("Image numbers must be positive".into()));
        }
        if images.iter().any(|image| image.info.number == *number) {
            return Err(invalid(format!("{name} is given twice")));
        }
        let unread = |e: std::io::Error| invalid(format!("{name}: cannot read {path}: {e}"));
        let file = std::fs::File::open(path).map_err(unread)?;
        let too_large =
            |bytes| invalid(format!("{name} is {bytes} bytes; the most is {MAX_IMAGE}"));
        let length = file.metadata().map_err(unread)?.len();
        if length > MAX_IMAGE {
            return Err(too_large(length));
        }
        let mut data = Vec::new();
        file.take(MAX_IMAGE + 1)
            .read_to_end(&mut data)
            .map_err(unread)?;
        let bytes = data.len() as u64;
        if bytes > MAX_IMAGE {
            return Err(too_large(bytes));
        }
        total += bytes;
        if total > MAX_IMAGE_TOTAL {
            return Err(invalid(format!(
                "The images in a message can be at most {} MB in total",
                MAX_IMAGE_TOTAL / (1024 * 1024)
            )));
        }
        // The kind is the file's own: neither its name nor its sender's word is believed.
        let media_type = image_type(&data)
            .ok_or_else(|| invalid(format!("{name} is not a PNG, JPEG, GIF or WebP picture")))?;
        images.push(Picture {
            info: Image {
                number: *number,
                media_type: media_type.into(),
                bytes,
            },
            bytes: data.into(),
        });
    }
    Ok(images)
}

/// How fast the scripted agents move.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// Between two steps of a turn.
    pub beat_ms: u64,
    /// How long a person's interrupt holds the waiting messages.
    pub hold_ms: u64,
}

impl Default for Timing {
    fn default() -> Timing {
        Timing {
            beat_ms: 1_800,
            hold_ms: 120_000,
        }
    }
}

pub struct World {
    me: Address,
    /// Each agent's folder is `<work>/<id>`.
    work: PathBuf,
    timing: Timing,
    messages: Vec<Message>,
    pictures: HashMap<MessageId, Vec<Picture>>,
    seen: HashMap<String, u64>,
    agents: Vec<Agent>,
    /// Seats outlast their running agents, so their section names do too.
    seats: Seats,
    /// Bumped on every change; followers compare it.
    pub version: u64,
}

struct Agent {
    id: String,
    harness: String,
    model: Option<String>,
    dir: Option<PathBuf>,
    summary: String,
    context: Option<u8>,
    interrupt: bool,
    /// The agent it reports to, if any.
    lead: Option<String>,
    /// Append-only: what `trace` replays.
    trace: Vec<TraceLine>,
    bodies: HashMap<u64, String>,
    steps: u64,
    turns: u64,
    running: Option<Running>,
    /// Messages waiting for the turn to end, oldest first.
    waiting: VecDeque<MessageId>,
    /// Urgent messages to take at the next step.
    slipped: VecDeque<MessageId>,
    hold: Option<Hold>,
}

struct Running {
    turn: u64,
    since: u64,
    message: Option<MessageId>,
    from: Option<Address>,
    beats: VecDeque<Beat>,
    next_at: u64,
    /// A blocker this agent asked; the turn is paused until it is answered.
    asking: Option<MessageId>,
    label: Option<String>,
    /// The `n` of the latest tool call, for its result.
    call: Option<u64>,
}

enum Beat {
    Think(String),
    Call(&'static str, String),
    Result(bool, String),
    Ask(String),
    Final(String),
}

fn think(text: &str) -> Beat {
    Beat::Think(text.to_owned())
}

fn call(tool: &'static str, label: &str) -> Beat {
    Beat::Call(tool, label.to_owned())
}

fn ok(body: &str) -> Beat {
    Beat::Result(true, body.to_owned())
}

/// The first 60 characters of `text` on one line.
fn short(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 60 {
        format!("{}…", flat.chars().take(59).collect::<String>())
    } else {
        flat
    }
}

/// A turn started by `body`: a little reading and checking, then an answer that says it came from the stand-in.
fn answer_beats(body: &str) -> Vec<Beat> {
    let s = short(body);
    vec![
        Beat::Think(format!("They wrote: “{s}”. Let me check what that touches.")),
        call("Read", "docs/superpowers/specs/2026-12-03-atm-core-interaction-design.md"),
        ok("# atm-core interaction: seeing, talking to and interrupting headless agents\n\n(stand-in body: 532 lines)"),
        think("The design covers it. Checking the code agrees."),
        call("Bash", "cargo test -p atm"),
        ok("running 41 tests\n...\ntest result: ok. 41 passed; 0 failed"),
        think("Tests pass. Writing up what I found."),
        Beat::Final(format!("(stand-in) Done as asked: “{s}”. Tests pass.")),
    ]
}

impl World {
    pub fn new(me: Address, paths: Paths, timing: Timing, now: u64) -> io::Result<World> {
        let mut world = World {
            me,
            work: paths.root.join("work"),
            timing,
            messages: Vec::new(),
            pictures: HashMap::new(),
            seen: HashMap::new(),
            agents: Vec::new(),
            seats: Seats::new(paths),
            version: 0,
        };
        world.cast(now);
        for agent in world.agents.iter().filter(|a| a.id != "pi-1") {
            let name = agent.id.parse().map_err(io::Error::other)?;
            let cfg = demo_seat(agent, world.work.join(&agent.id)).map_err(io::Error::other)?;
            world.seats.seed(name, cfg)?;
        }
        Ok(world)
    }

    /// Extra history for the web demo. The terminal chat demo keeps the original cast and history.
    pub fn web_demo(&mut self, now: u64) {
        let me = self.me.clone();
        for n in 1..=55 {
            self.store(
                &me,
                "pi-1",
                &format!("Earlier note {n}: check the small example."),
                None,
                false,
                now.saturating_sub((61 - n) * 60_000),
            );
        }
        let examples: [&[u8]; 2] = [
            include_bytes!("../../atm/src/web/assets/icon-192.png"),
            include_bytes!("../../atm/src/web/assets/icon-512.png"),
        ];
        let pictures: Vec<_> = examples
            .into_iter()
            .zip(1..)
            .map(|(bytes, number)| Picture {
                info: Image {
                    number,
                    media_type: "image/png".into(),
                    bytes: bytes.len() as u64,
                },
                bytes: Arc::from(bytes),
            })
            .collect();
        let id = self.store(
            &me,
            "designer3",
            "Two examples for the picture viewer: [Image #1] [Image #2]",
            None,
            false,
            now,
        );
        if let Some(message) = self.messages.last_mut() {
            message.images = pictures.iter().map(|p| p.info.clone()).collect();
            self.pictures.insert(id, pictures);
        }
        let mut report = "Here are the sample build results:\n".to_owned();
        for (path, _) in DEMO_FILES {
            report.push_str(&format!("\n[file] {path}"));
        }
        self.store(
            &Address::Agent("designer3".into()),
            &me.to_string(),
            &report,
            None,
            false,
            now,
        );
    }

    pub(crate) fn file(
        &self,
        from: &Address,
        params: &HistoryFileParams,
    ) -> Result<(&'static str, &'static [u8]), WireError> {
        let refused = |text| WireError::new(code::REFUSED, text);
        if !matches!(from, Address::Person(_)) {
            return Err(refused("only a person can read message files"));
        }
        let message = self
            .find(&params.id)
            .ok_or_else(|| WireError::new(code::NOT_FOUND, format!("no message {}", params.id)))?;
        if !matches!(message.from, Address::Agent(_)) {
            return Err(refused("only an agent message can name a file"));
        }
        if !message
            .body
            .lines()
            .any(|line| line.strip_prefix("[file] ") == Some(&params.path))
        {
            return Err(refused("the message does not name that file"));
        }
        DEMO_FILES
            .into_iter()
            .find_map(|(path, bytes)| {
                let (_, name) = path.rsplit_once('/')?;
                (path == params.path).then_some((name, bytes))
            })
            .ok_or_else(|| refused("not a demo file"))
    }

    pub(crate) fn picture(
        &self,
        from: &Address,
        id: MessageId,
        number: u32,
    ) -> Result<Picture, WireError> {
        if !matches!(from, Address::Person(_)) {
            return Err(WireError::new(
                code::REFUSED,
                "only a person can read message pictures",
            ));
        }
        if number == 0 {
            return Err(WireError::new(
                code::INVALID_PARAMS,
                "picture numbers must be positive",
            ));
        }
        let picture = self
            .pictures
            .get(&id)
            .and_then(|items| items.iter().find(|p| p.info.number == number))
            .ok_or_else(|| {
                WireError::new(code::NOT_FOUND, format!("{id} has no picture #{number}"))
            })?;
        Ok(Picture {
            info: picture.info.clone(),
            bytes: Arc::clone(&picture.bytes),
        })
    }

    /// The agents and what they were doing when the stand-in started.
    fn cast(&mut self, now: u64) {
        let ago = |ms: u64| now.saturating_sub(ms);
        let min = 60_000;
        let me = self.me.clone();

        // chief: idle, one answer the person has not seen.
        self.add(
            "chief",
            "claude",
            Some("claude-opus-5-5"),
            "Runs the org",
            Some(62),
            true,
        );
        // An earlier answer with web links in it (a markdown link, and an address too long for one row) and a table.
        let plan = self.store(
            &me,
            "chief",
            "where is the plan for i12?",
            None,
            false,
            ago(31 * min),
        );
        self.begin(
            "chief",
            Some(&plan),
            ago(31 * min),
            vec![Beat::Final(
                "The plan is in [the pull request](https://example.com/org/repo/pull/12). See also \
                 https://example.com/reports/2026/12/a-very-long-path-that-the-chat-has-to-wrap-over-two-rows-of-\
                 the-conversation/numbers-by-week.html?from=1&to=52 for the numbers.\n\n\
                 | Step | Who | State |\n\
                 |---|---|---|\n\
                 | i11 | builder-i11 | **done** |\n\
                 | i12 | builder-i12 | running the tests |\n\
                 | i13 | nobody yet | waits for [the review](https://example.com/org/repo/pull/12#review) |"
                    .into(),
            )],
        );
        self.play_all("chief", ago(30 * min));
        let asked = self.store(&me, "chief", "where is i12?", None, false, ago(23 * min));
        self.mark_seen("chief", &asked);
        self.begin(
            "chief",
            Some(&asked),
            ago(23 * min),
            vec![
                think("They want i12's state. builder-i12 reported a green suite on i11."),
                call("Bash", "atm list"),
                ok("builder-i12  working  14m"),
                Beat::Final(
                    "i11 is done. i12 is with builder-i12; it is running the test suite now."
                        .into(),
                ),
            ],
        );
        self.play_all("chief", ago(22 * min));

        // designer3: working, and blocked on the person for four minutes.
        self.add(
            "designer3",
            "claude",
            Some("claude-fable-5-2"),
            "Interaction design",
            Some(21),
            true,
        );
        let m = self.store(&me, "designer3", "Let's try the terminal one first. Can you show me what interacting with it looks like?", None, false, ago(9 * min));
        self.mark_seen("designer3", &m);
        self.begin("designer3", Some(&m), ago(9 * min), vec![
            think("A terminal prototype first. I need to settle what panes do on their own."),
            call("Read", "terminal-prototype-v2.html"),
            ok("<!doctype html>\n(stand-in body)"),
            think("Whether the trace opens by itself is the owner's call, not mine."),
            Beat::Ask("Should the trace pane open by itself when an agent starts working, or stay as you left it?".into()),
        ]);
        self.play_all("designer3", ago(4 * min));

        // reviewer: a long review, interruptible.
        self.add(
            "reviewer",
            "claude",
            Some("claude-opus-5-5"),
            "Reviews PRs for correctness and tests",
            Some(38),
            true,
        );
        let m = self.store(&me, "reviewer", "look at PR 12", None, false, ago(13 * min));
        self.begin(
            "reviewer",
            Some(&m),
            ago(13 * min),
            vec![
                call("Bash", "gh pr diff 12"),
                ok("diff --git a/migrations/0042_migration.sql\n(stand-in body)"),
                Beat::Final(
                    "Approve. The 0042 migration is intentional (ADR 7). Tests pass.".into(),
                ),
            ],
        );
        self.play_all("reviewer", ago(10 * min));
        let m = self.store(
            &me,
            "reviewer",
            "and the follow-up, PR 13?",
            None,
            false,
            ago(2 * min),
        );
        let mut long = vec![
            think("PR 13 builds on the 0042 migration. They asked about the follow-up, so I should check it applies cleanly."),
            call("Read", "migrations/0042_migration.sql"),
            ok("ALTER TABLE seats ADD COLUMN summary TEXT;\n(stand-in body)"),
            think("The column order differs from the ADR. I'll rewrite it."),
            call("Edit", "migrations/0042_migration.sql"),
            ok("1 edit applied"),
            think("The down migration has to change as well."),
            call("Edit", "migrations/0042_down.sql"),
            ok("1 edit applied"),
            think("Now PR 13 no longer applies. I will rebase it onto my rewrite."),
            call("Bash", "git rebase origin/pr-12"),
            ok("Successfully rebased and updated refs/heads/pr-13."),
        ];
        for round in 1..=6 {
            long.push(call("Bash", "cargo test --workspace"));
            long.push(Beat::Result(
                round == 6,
                format!(
                    "running 214 tests\n(stand-in run {round})\ntest result: {}",
                    if round == 6 { "ok" } else { "FAILED. 1 failed" }
                ),
            ));
            long.push(Beat::Think(if round == 6 {
                "All green.".into()
            } else {
                format!("One failure in route.rs, attempt {round}. Fixing it.")
            }));
            if round < 6 {
                long.push(call("Edit", "crates/atmd/src/daemon/route.rs"));
                long.push(ok("1 edit applied"));
            }
        }
        long.push(call("Bash", "git push --force-with-lease"));
        long.push(ok("To github.com:example/repo.git"));
        long.push(Beat::Final("I rewrote the 0042 migration to match the ADR, rebased PR 13 onto it and pushed. Tests pass.".into()));
        self.begin("reviewer", Some(&m), ago(2 * min), long);
        self.play("reviewer", 2, ago(1_000));

        // builder-i12: codex, which cannot end a turn and stay up.
        self.add(
            "builder-i12",
            "codex",
            Some("gpt-5.6-luna"),
            "Builds i12",
            Some(88),
            false,
        );
        let chief = Address::Agent("chief".into());
        let m = self.store(
            &chief,
            "builder-i12",
            "Build i12 from the plan. Report when the suite is green.",
            None,
            false,
            ago(14 * min),
        );
        let mut build = Vec::new();
        for round in 1..=40 {
            build.push(call("Bash", "cargo test -p atmd"));
            build.push(Beat::Result(
                round % 5 == 0,
                format!("(stand-in run {round})"),
            ));
            build.push(Beat::Think(format!(
                "Run {round}: still working through route.rs."
            )));
        }
        build.push(Beat::Final(
            "i12 is built. Suite green, clippy and fmt clean.".into(),
        ));
        self.begin("builder-i12", Some(&m), ago(14 * min), build);
        self.play("builder-i12", 4, ago(1_000));
        // A message of the person's that it has not taken: it waits for the turn to end, and can be edited.
        let waits = self.store(
            &me,
            "builder-i12",
            "When the suite is green, open the pull request.",
            None,
            false,
            ago(min),
        );
        if let Some(agent) = self.agent("builder-i12") {
            agent.waiting.push_back(waits);
        }

        // pi-1: idle, never spoken to.
        self.add(
            "pi-1",
            "pi",
            Some("openai-codex/gpt-5.6-luna"),
            "",
            None,
            true,
        );

        // Two leads, idle, each with agents reporting to it: the agents pane gives each a section. chief and pi-1
        // report to nobody and lead nobody.
        self.add(
            "core",
            "claude",
            Some("claude-opus-5-5"),
            "Leads the core build",
            Some(27),
            true,
        );
        self.add(
            "ux",
            "claude",
            Some("claude-fable-5-2"),
            "Leads the look of the chat",
            Some(9),
            true,
        );
        for (id, lead) in [
            ("reviewer", "core"),
            ("builder-i12", "core"),
            ("designer3", "ux"),
        ] {
            if let Some(agent) = self.agent(id) {
                agent.lead = Some(lead.into());
            }
        }

        // reporter: a conversation longer than a history page, with 40 unread batch reports at the end.
        self.add(
            "reporter",
            "pi",
            Some("openai-codex/gpt-5.6-luna"),
            "Reports batch check results",
            None,
            true,
        );
        let reporter = Address::Agent("reporter".into());
        let to = me.to_string();
        for batch in 1..=210 {
            let id = self.store(
                &reporter,
                &to,
                &format!("Batch {batch}: all checks passed."),
                None,
                false,
                ago((211 - batch) * min),
            );
            if batch == 170 {
                self.mark_seen("reporter", &id);
            }
        }
        self.add(
            "maths-tutor",
            "pi",
            Some("openai-codex/gpt-5.6-luna"),
            "Tutors maths",
            None,
            true,
        );
        let tutor = Address::Agent("maths-tutor".into());
        let lesson = self.store(
            &tutor,
            &to,
            r"Let \(f(x) = x^2\), so its derivative is $f'(x) = 2x$.

$$
\begin{bmatrix} 1 & 2 \\ 3 & 4 \end{bmatrix}
$$

\begin{align*}
\sum_{k=1}^{n} \frac{1}{k(k+1)} &= \sum_{k=1}^{n} \left( \frac{1}{k} - \frac{1}{k+1} \right) \\
&= 1 - \frac{1}{n+1}
\end{align*}

\[\sum_{k=1}^{n} \frac{\sqrt{k^2+1}}{k+1} = \frac{\sqrt{2}}{2} + \frac{\sqrt{5}}{3} + \frac{\sqrt{10}}{4} + \cdots + \frac{\sqrt{n^2+1}}{n+1}\]

it costs $5 and $10

An unfinished fraction: $$\frac{1}{$$",
            None,
            false,
            ago(min),
        );
        self.mark_seen("maths-tutor", &lesson);
        self.store(
            &tutor,
            &to,
            r"A positive definite quadratic form has $x^\top S x > 0$ for all $x \neq 0$.

\[
\begin{pmatrix} 1 & 1 \\ 1 & 0 \end{pmatrix}^{n}
= \begin{pmatrix} F_{n+1} & F_n \\ F_n & F_{n-1} \end{pmatrix}
\]

\[\begin{aligned}
x^\top S x &= (c_1 q_1 + c_2 q_2)^\top S (c_1 q_1 + c_2 q_2) \\
           &= \lambda_1 c_1^2 + \lambda_2 c_2^2
\end{aligned}\]

\[
D_n = \begin{cases}
1 & \text{if } n = 0, \\
0 & \text{if } n = 1, \\
(n-1)\,(D_{n-1} + D_{n-2}) & \text{if } n \ge 2.
\end{cases}
\]

For a prime $p$, $a^{p-1} \equiv 1 \pmod{p}$ when $p$ does not divide $a$.

\[\lim_{n\to\infty}\left(1+\frac{x}{n}\right)^{n} = e^{x}\]

An unknown command: \(\underbrace{a+b}_{n} + x^2\).",
            None,
            false,
            ago(30_000),
        );
        self.version = 1;
    }

    fn add(
        &mut self,
        id: &str,
        harness: &str,
        model: Option<&str>,
        summary: &str,
        context: Option<u8>,
        interrupt: bool,
    ) {
        self.agents.push(Agent {
            id: id.into(),
            harness: harness.into(),
            model: model.map(str::to_owned),
            dir: None,
            summary: summary.into(),
            context,
            interrupt,
            lead: None,
            trace: Vec::new(),
            bodies: HashMap::new(),
            steps: 0,
            turns: 0,
            running: None,
            waiting: VecDeque::new(),
            slipped: VecDeque::new(),
            hold: None,
        });
    }

    fn agent(&mut self, id: &str) -> Option<&mut Agent> {
        self.agents.iter_mut().find(|a| a.id == id)
    }

    fn find(&self, id: &MessageId) -> Option<&Message> {
        self.messages.iter().find(|m| &m.id == id)
    }

    /// Stores a message from `from` to agent or person `to` and returns its id.
    fn store(
        &mut self,
        from: &Address,
        to: &str,
        body: &str,
        reply_to: Option<MessageId>,
        blocker: bool,
        at: u64,
    ) -> MessageId {
        let to = match to.parse::<Address>() {
            Ok(to) => to,
            Err(_) => Address::Agent(to.to_owned()),
        };
        self.push(Message {
            via_channel: None,
            origin: None,
            firing: None,
            id: self.next_id(),
            from: from.clone(),
            to,
            body: body.into(),
            reply_to,
            also_answers: Vec::new(),
            blocker,
            fyi: false,
            notice: false,
            final_text: false,
            edits: None,
            withdrawn: false,
            images: Vec::new(),
            files: Vec::new(),
            at,
            sent_at: None,
        })
    }

    fn next_id(&self) -> MessageId {
        std::num::NonZeroU64::MIN
            .saturating_add(self.messages.len() as u64)
            .into()
    }

    fn push(&mut self, message: Message) -> MessageId {
        let id = message.id;
        self.messages.push(message);
        id
    }

    fn mark_seen(&mut self, with: &str, up_to: &MessageId) {
        let n = self.find(up_to).map_or(0, Message::number);
        let at = self.seen.entry(with.to_owned()).or_insert(0);
        *at = (*at).max(n);
    }

    /// Starts a turn for `id`, begun by `message` (if any) at `now`.
    fn begin(&mut self, id: &str, message: Option<&MessageId>, now: u64, beats: Vec<Beat>) {
        let started = message
            .and_then(|m| self.find(m))
            .map(|m| (m.id, m.from.clone()));
        let beat = self.timing.beat_ms;
        let Some(agent) = self.agent(id) else { return };
        agent.turns += 1;
        let (message, from) = match started {
            Some((m, f)) => (Some(m), Some(f)),
            None => (None, None),
        };
        agent.trace.push(TraceLine::Turn(TurnStart {
            turn: agent.turns,
            at: now,
            message: message.map(String::from),
            from: from.clone(),
            schedule: None,
        }));
        agent.running = Some(Running {
            turn: agent.turns,
            since: now,
            message,
            from,
            beats: beats.into(),
            next_at: now + beat,
            asking: None,
            label: Some("thinking".into()),
            call: None,
        });
        self.version += 1;
    }

    /// Plays `count` beats of `id`'s turn at once, at `now`.
    fn play(&mut self, id: &str, count: usize, now: u64) {
        for _ in 0..count {
            self.beat(id, now);
        }
    }

    /// Plays `id`'s turn until it ends or pauses on a question.
    fn play_all(&mut self, id: &str, now: u64) {
        while self
            .agents
            .iter()
            .find(|a| a.id == id)
            .and_then(|a| a.running.as_ref())
            .is_some_and(|r| r.asking.is_none() && !r.beats.is_empty())
        {
            self.beat(id, now);
        }
    }

    /// Adds a step to `id`'s trace and returns its number.
    fn step(&mut self, id: &str, kind: StepKind, body: Option<String>) -> Option<u64> {
        let agent = self.agent(id)?;
        let running = agent.running.as_mut()?;
        agent.steps += 1;
        let n = agent.steps;
        running.label = Some(match &kind {
            StepKind::ToolCall { tool, label } => format!("{tool} {label}"),
            StepKind::ToolResult { .. } => running.label.clone().unwrap_or_default(),
            StepKind::Thinking { .. } => "thinking".into(),
            StepKind::Text { .. } => "writing".into(),
        });
        if let StepKind::ToolCall { .. } = kind {
            running.call = Some(n);
        }
        agent.trace.push(TraceLine::Step(Step {
            n,
            turn: running.turn,
            kind,
        }));
        if let Some(body) = body {
            agent.bodies.insert(n, body);
        }
        self.version += 1;
        Some(n)
    }

    /// One step of `id`'s running turn: a slipped-in message first, else the next scripted beat.
    fn beat(&mut self, id: &str, now: u64) {
        let beat_ms = self.timing.beat_ms;
        let Some(agent) = self.agent(id) else { return };
        let slipped = agent.slipped.pop_front();
        let Some(running) = agent.running.as_mut() else {
            return;
        };
        running.next_at = now + beat_ms;
        if let Some(slipped) = slipped {
            let Some(m) = self.find(&slipped).cloned() else {
                return;
            };
            let s = short(&m.body);
            self.step(
                id,
                StepKind::Thinking {
                    text: format!(
                        "{} wrote mid-turn: “{s}”. Taking that into account.",
                        m.from
                    ),
                },
                None,
            );
            let answer = Message {
                via_channel: None,
                origin: None,
                firing: None,
                id: self.next_id(),
                from: Address::Agent(id.to_owned()),
                to: m.from.clone(),
                body: format!(
                    "(stand-in) Noted mid-turn: “{s}”. I'll fold that in before I finish."
                ),
                reply_to: Some(m.id),
                also_answers: Vec::new(),
                blocker: false,
                fyi: false,
                notice: false,
                final_text: false,
                edits: None,
                withdrawn: false,
                images: Vec::new(),
                files: Vec::new(),
                at: now,
                sent_at: None,
            };
            self.push(answer);
            return;
        }
        let Some(beat) = running.beats.pop_front() else {
            return;
        };
        let call = running.call;
        match beat {
            Beat::Think(text) => {
                self.step(id, StepKind::Thinking { text }, None);
            }
            Beat::Call(tool, label) => {
                self.step(
                    id,
                    StepKind::ToolCall {
                        tool: tool.into(),
                        label,
                    },
                    None,
                );
            }
            Beat::Result(ok, body) => {
                let size = body.len() as u64;
                self.step(id, StepKind::ToolResult { call, ok, size }, Some(body));
            }
            Beat::Ask(text) => {
                let me = self.me.clone();
                self.step(
                    id,
                    StepKind::ToolCall {
                        tool: "Bash".into(),
                        label: format!("atm send {me} --blocker"),
                    },
                    None,
                );
                let asked = self.store(
                    &Address::Agent(id.to_owned()),
                    &me.to_string(),
                    &text,
                    None,
                    true,
                    now,
                );
                if let Some(running) = self.agent(id).and_then(|a| a.running.as_mut()) {
                    running.asking = Some(asked);
                    running.label = Some(format!("waiting on {me}"));
                }
            }
            Beat::Final(text) => {
                self.step(id, StepKind::Text { text: text.clone() }, None);
                self.finish(id, Ended::Answered, Some(text), now);
            }
        }
    }

    /// Ends `id`'s running turn. `text`: its final text, sent to the sender of the message that started it.
    fn finish(&mut self, id: &str, how: Ended, text: Option<String>, now: u64) {
        let Some(agent) = self.agent(id) else { return };
        let Some(running) = agent.running.take() else {
            return;
        };
        agent.trace.push(TraceLine::Ended(TurnEnd {
            turn: running.turn,
            at: now,
            how: how.clone(),
            usage: None,
        }));
        let wants = running
            .message
            .as_ref()
            .and_then(|m| self.find(m))
            .is_some_and(Message::wants_answer);
        if let (Some(from), Some(message)) = (running.from, running.message) {
            let me = Address::Agent(id.to_owned());
            let reply = match (&how, text) {
                (Ended::Interrupted { by }, _) => {
                    Some((format!("{id}'s turn was interrupted by {by}"), true))
                }
                (_, Some(text)) if wants => Some((text, false)),
                _ => None,
            };
            if let Some((body, notice)) = reply {
                self.push(Message {
                    via_channel: None,
                    origin: None,
                    firing: None,
                    id: self.next_id(),
                    from: me,
                    to: from,
                    body,
                    reply_to: Some(message),
                    also_answers: Vec::new(),
                    blocker: false,
                    fyi: false,
                    notice,
                    final_text: !notice,
                    edits: None,
                    withdrawn: false,
                    images: Vec::new(),
                    files: Vec::new(),
                    at: now,
                    sent_at: None,
                });
            }
        }
        self.version += 1;
        self.next(id, now);
    }

    /// Starts the next waiting message's turn, blockers first, unless a hold is on.
    fn next(&mut self, id: &str, now: u64) {
        let urgent: Vec<MessageId> = self
            .agents
            .iter()
            .find(|a| a.id == id)
            .map(|a| {
                a.waiting
                    .iter()
                    .filter(|m| self.is_urgent(m))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let Some(agent) = self.agent(id) else { return };
        if agent.running.is_some() || agent.hold.is_some() {
            return;
        }
        let pick = match urgent.first() {
            Some(first) => agent.waiting.iter().position(|m| m == first),
            None => (!agent.waiting.is_empty()).then_some(0),
        };
        let Some(m) = pick.and_then(|at| agent.waiting.remove(at)) else {
            return;
        };
        let body = self.find(&m).map(|m| m.body.clone()).unwrap_or_default();
        self.begin(id, Some(&m), now, answer_beats(&body));
    }

    fn is_urgent(&self, id: &MessageId) -> bool {
        self.find(id)
            .is_some_and(|m| m.urgent(m.reply_to.as_ref().and_then(|r| self.find(r))))
    }

    /// Moves every agent on to `now`: holds that ran out, and the next beat of each running turn.
    pub fn tick(&mut self, now: u64) {
        let ids: Vec<String> = self.agents.iter().map(|a| a.id.clone()).collect();
        for id in ids {
            let Some(agent) = self.agent(&id) else {
                continue;
            };
            if agent.hold.as_ref().is_some_and(|h| h.until <= now) {
                agent.hold = None;
                self.version += 1;
                self.next(&id, now);
            }
            let due = self
                .agents
                .iter()
                .find(|a| a.id == id)
                .and_then(|a| a.running.as_ref().map(|r| (r, !a.slipped.is_empty())))
                .is_some_and(|(r, slipped)| now >= r.next_at && (r.asking.is_none() || slipped));
            if due {
                self.beat(&id, now);
            }
        }
    }

    /// A message from `from`. Returns the stored message.
    pub fn send(&mut self, from: &Address, p: &SendParams, now: u64) -> Result<Message, WireError> {
        if p.fyi {
            return Err(WireError::new(
                code::REFUSED,
                "the stand-in does not support FYI sends",
            ));
        }
        let refused = |text: String| WireError::new(code::REFUSED, text);
        if p.sent_at.is_some() && !matches!(from, Address::Person(_)) {
            return Err(refused("only the owner can use --sent-at".into()));
        }
        if p.as_.is_some() {
            return Err(refused("the stand-in does not relay messages".into()));
        }
        if let Some(old) = &p.edits {
            return self.edit(from, old, p, now);
        }
        let (to, about) = match (&p.to, &p.reply_to) {
            (Some(_), Some(_)) => {
                return Err(WireError::new(
                    code::INVALID_PARAMS,
                    "give an address or --reply-to, not both",
                ))
            }
            (None, None) => {
                return Err(WireError::new(
                    code::INVALID_PARAMS,
                    "give an address or --reply-to",
                ))
            }
            (Some(to), None) => (
                to.parse::<Address>()
                    .map_err(|e| WireError::new(code::INVALID_PARAMS, e.to_string()))?,
                None,
            ),
            (None, Some(r)) => {
                let about = r
                    .parse()
                    .ok()
                    .and_then(|id| self.find(&id))
                    .ok_or_else(|| WireError::new(code::NOT_FOUND, format!("no message {r}")))?;
                if !about.involves(from) {
                    return Err(refused(format!("{r} was not sent to or by you")));
                }
                let other = if &about.from == from {
                    about.to.clone()
                } else {
                    about.from.clone()
                };
                (other, Some(about.clone()))
            }
        };
        let Address::Agent(id) = &to else {
            return Err(refused("the stand-in plays agents only".into()));
        };
        if !self.agents.iter().any(|a| &a.id == id) {
            return Err(WireError::new(
                code::NOT_FOUND,
                format!("no agent {id} is running"),
            ));
        }
        if p.body.trim().is_empty() {
            return Err(WireError::new(code::INVALID_PARAMS, "the message is empty"));
        }
        let images = pictures(from, &p.images)?;
        let message = Message {
            via_channel: None,
            origin: None,
            firing: None,
            id: self.next_id(),
            from: from.clone(),
            to: to.clone(),
            body: p.body.clone(),
            reply_to: about.as_ref().map(|m| m.id),
            also_answers: Vec::new(),
            blocker: p.blocker,
            fyi: false,
            notice: false,
            final_text: false,
            edits: None,
            withdrawn: false,
            images: images.iter().map(|p| p.info.clone()).collect(),
            files: Vec::new(),
            at: now,
            sent_at: p.sent_at.map(|sent_at| sent_at.min(now)),
        };
        let urgent = message.urgent(about.as_ref());
        let mid = self.push(message);
        if !images.is_empty() {
            self.pictures.insert(mid, images);
        }
        let id = id.clone();
        self.version += 1;

        let Some(agent) = self.agent(&id) else {
            return Err(WireError::new(code::INTERNAL, "agent vanished"));
        };
        if let ("claude", Some(model)) = (agent.harness.as_str(), claude_model_pick(&p.body)) {
            agent.model = Some(model.to_owned());
        }
        let answers = agent
            .running
            .as_ref()
            .is_some_and(|r| r.asking.is_some() && r.asking == about.as_ref().map(|m| m.id));
        let hold_is_mine = agent.hold.as_ref().is_some_and(|h| &h.by == from);
        if answers {
            if let Some(running) = agent.running.as_mut() {
                running.asking = None;
                running.next_at = now;
                running.beats = after_answer(&p.body).into();
            }
            let s = short(&p.body);
            self.step(
                &id,
                StepKind::Thinking {
                    text: format!("{from} answered: “{s}”."),
                },
                None,
            );
        } else if hold_is_mine {
            agent.hold = None;
            if agent.running.is_some() {
                agent.waiting.push_front(mid);
            } else {
                self.begin(&id, Some(&mid), now, answer_beats(&p.body));
            }
        } else if agent.running.is_none() && agent.hold.is_none() {
            self.begin(&id, Some(&mid), now, answer_beats(&p.body));
        } else if agent.running.is_some() && urgent {
            agent.slipped.push_back(mid);
        } else {
            agent.waiting.push_back(mid);
        }
        self.find(&mid)
            .cloned()
            .ok_or_else(|| WireError::new(code::INTERNAL, "message vanished"))
    }

    /// A message of `from`'s own that its agent has not taken is replaced: the new one takes its place in what the
    /// agent has still to take, and the old one stays in the history only.
    fn edit(
        &mut self,
        from: &Address,
        old: &str,
        p: &SendParams,
        now: u64,
    ) -> Result<Message, WireError> {
        let refused = |text: String| WireError::new(code::REFUSED, text);
        if p.to.is_some() || p.reply_to.is_some() {
            return Err(WireError::new(
                code::INVALID_PARAMS,
                "use --edits instead of a NAME or --reply-to",
            ));
        }
        let was = old
            .parse()
            .ok()
            .and_then(|id| self.find(&id))
            .cloned()
            .ok_or_else(|| WireError::new(code::NOT_FOUND, format!("no message {old}")))?;
        if &was.from != from {
            return Err(refused(format!("{old} is not yours")));
        }
        if !was.images.is_empty() || !p.images.is_empty() {
            return Err(refused(format!("{old} has pictures and can't be edited")));
        }
        if p.body.trim().is_empty() {
            return Err(WireError::new(code::INVALID_PARAMS, "the message is empty"));
        }
        let id = self.next_id();
        // Only one still waiting for the turn to end. An urgent one is with the agent's program already, as
        // in the daemon: it says `not yet seen` until the next step, and cannot be taken back.
        let waiting = self
            .agents
            .iter_mut()
            .find_map(|a| a.waiting.iter_mut().find(|m| **m == was.id));
        // Its own reason, so the chat can keep the text as a draft.
        let Some(place) = waiting else {
            return Err(WireError::new(
                code::ALREADY_TAKEN,
                format!("{old} has already been taken"),
            ));
        };
        *place = id;
        // As the daemon does: history keeps the old message, marked.
        if let Some(kept) = self.messages.iter_mut().find(|m| m.id == was.id) {
            kept.withdrawn = true;
        }
        let message = Message {
            edits: Some(was.id),
            id,
            body: p.body.clone(),
            at: now,
            sent_at: p.sent_at.map(|sent_at| sent_at.min(now)),
            ..was
        };
        self.push(message.clone());
        self.version += 1;
        Ok(message)
    }

    /// Ends `id`'s turn for `by`, if it has one and its harness can.
    pub fn interrupt(
        &mut self,
        by: &Address,
        id: &str,
        now: u64,
    ) -> Result<Interrupted, WireError> {
        let hold_ms = self.timing.hold_ms;
        let agent = self
            .agent(id)
            .ok_or_else(|| WireError::new(code::NOT_FOUND, format!("no agent {id} is running")))?;
        let Some(running) = agent.running.as_ref() else {
            return Err(WireError::new(
                code::REFUSED,
                format!("{id} is idle: no turn to interrupt"),
            ));
        };
        if !agent.interrupt {
            return Err(WireError::new(
                code::REFUSED,
                format!(
                    "{} cannot end a turn without ending the agent; {id} was not interrupted",
                    agent.harness
                ),
            ));
        }
        let turn = running.turn;
        // Messages slipped into the turn and not yet taken wait again, ahead of the rest.
        while let Some(m) = agent.slipped.pop_back() {
            agent.waiting.push_front(m);
        }
        let held_until = matches!(by, Address::Person(_)).then_some(now + hold_ms);
        agent.hold = held_until.map(|until| Hold {
            by: by.clone(),
            until,
            kept: 0,
        });
        self.finish(id, Ended::Interrupted { by: by.clone() }, None, now);
        Ok(Interrupted {
            id: id.to_owned(),
            turn,
            held_until,
            kept: 0,
        })
    }

    /// Removes just this agent from the cast, keeping the conversation and notifying any unanswered senders.
    pub fn stop(&mut self, id: &str, now: u64) -> Result<StopResult, WireError> {
        let at = self
            .agents
            .iter()
            .position(|a| a.id == id)
            .ok_or_else(|| WireError::new(code::NOT_FOUND, format!("no agent '{id}'")))?;
        let agent = self.agents.remove(at);
        let from = Address::Agent(agent.id.clone());
        let owed = agent
            .running
            .and_then(|turn| turn.message)
            .into_iter()
            .chain(agent.slipped)
            .chain(agent.waiting);
        for reply_to in owed {
            if self.answer_to(&reply_to).is_some() {
                continue;
            }
            let Some(asked) = self.find(&reply_to).filter(|m| m.wants_answer()) else {
                continue;
            };
            self.push(Message {
                via_channel: None,
                origin: None,
                id: self.next_id(),
                from: from.clone(),
                to: asked.from.clone(),
                body: atm_core::render::stopped(id),
                reply_to: Some(reply_to),
                also_answers: Vec::new(),
                notice: true,
                blocker: false,
                fyi: false,
                final_text: false,
                withdrawn: false,
                edits: None,
                images: Vec::new(),
                files: Vec::new(),
                firing: None,
                at: now,
                sent_at: None,
            });
        }
        self.version += 1;
        Ok(StopResult {
            id: agent.id,
            was_running: true,
            schedules: None,
        })
    }

    pub fn status(&self) -> StatusLine {
        let seats = self.seats.configs();
        let agents = self
            .agents
            .iter()
            .map(|a| {
                let blocked = self
                    .messages
                    .iter()
                    .filter(|m| {
                        m.blocker && m.from == Address::Agent(a.id.clone()) && m.to == self.me
                    })
                    .filter(|m| {
                        !self
                            .messages
                            .iter()
                            .any(|r| r.from == self.me && r.reply_to == Some(m.id))
                    })
                    .map(|m| m.id.to_string())
                    .collect();
                // My messages it has not taken: slipped in and not yet reached, or waiting.
                let mut untaken: Vec<&Message> = a
                    .slipped
                    .iter()
                    .chain(&a.waiting)
                    .filter_map(|id| self.find(id))
                    .filter(|m| m.from == self.me)
                    .collect();
                untaken.sort_by_key(|m| m.number());
                let untaken = untaken.into_iter().map(|m| m.id.to_string()).collect();
                let seen = self.seen.get(&a.id).copied().unwrap_or(0);
                let unseen = self
                    .messages
                    .iter()
                    .filter(|m| {
                        m.from == Address::Agent(a.id.clone())
                            && m.to == self.me
                            && m.number() > seen
                    })
                    .count() as u64;
                let seat = seats.get(a.id.as_str());
                AgentStatus {
                    id: a.id.clone(),
                    harness: a.harness.clone(),
                    model: a.model.clone(),
                    // Every caller is the person here.
                    dir: Some(a.dir.clone().unwrap_or_else(|| self.work.join(&a.id))),
                    summary: seat.map_or_else(|| a.summary.clone(), |cfg| cfg.summary.clone()),
                    work: match &a.running {
                        None => Work::Idle,
                        Some(r) => Work::Working {
                            since: r.since,
                            step: r.label.clone(),
                            message: r.message.map(String::from),
                            from: r.from.clone(),
                            schedule: None,
                        },
                    },
                    context: a.context,
                    context_tokens: None,
                    context_window: None,
                    interrupt: a.interrupt,
                    hold: a.hold.clone(),
                    blocked,
                    unseen,
                    untaken,
                    lead: seat.map_or_else(
                        || a.lead.clone(),
                        |cfg| cfg.lead.as_ref().map(ToString::to_string),
                    ),
                    manage: seat.is_some_and(|cfg| cfg.manage),
                }
            })
            .collect();
        let section_names = seats
            .into_iter()
            .filter_map(|(id, cfg)| Some((id.to_owned(), cfg.section?)))
            .collect();
        StatusLine {
            agents,
            section_names,
            ..StatusLine::default()
        }
    }

    pub fn seat(&self, name: &SeatName) -> Result<SeatView, WireError> {
        self.seats
            .show(name, self.agents.iter().any(|a| a.id == name.as_str()))
    }

    pub fn seat_choices(&self, name: &SeatName) -> Result<SeatChoicesResult, WireError> {
        let running_claude = self
            .agents
            .iter()
            .any(|a| a.id == name.as_str() && a.harness == "claude");
        let live = if running_claude {
            vec![ChoiceKind::Model, ChoiceKind::Effort]
        } else {
            Vec::new()
        };
        self.seats.choices(name, live)
    }

    pub fn create_seat(&mut self, params: SeatNewParams) -> Result<SeatView, WireError> {
        self.room_for(&params.name)?;
        let view = self.seats.create(params)?;
        self.version += 1;
        Ok(view)
    }

    /// The demo starts a new, idle actor on the spot. It never starts a harness or enters the seat's folder.
    pub fn start_seat(&mut self, params: StartParams) -> Result<StartResult, WireError> {
        let name = params
            .seat
            .ok_or_else(|| WireError::new(code::INVALID_PARAMS, "the stand-in starts seats only"))?
            .parse()
            .map_err(|e: BadId| WireError::new(code::INVALID_PARAMS, e.to_string()))?;
        self.room_for(&name)?;
        let view = self.seats.show(&name, false)?;
        self.add(
            name.as_str(),
            view.harness.as_deref().unwrap_or("claude"),
            view.model.as_deref(),
            &view.summary,
            None,
            true,
        );
        if let Some(agent) = self.agents.last_mut() {
            agent.dir = Some(if params.dir_explicit {
                params.dir
            } else {
                view.dir.unwrap_or(params.dir)
            });
        }
        self.version += 1;
        Ok(StartResult {
            id: name.to_string(),
            pid: std::process::id(),
            unboxed: false,
        })
    }

    fn room_for(&self, name: &SeatName) -> Result<(), WireError> {
        if self.agents.iter().any(|agent| agent.id == name.as_str()) {
            Err(WireError::new(
                code::CONFLICT,
                format!("{name} is already running"),
            ))
        } else {
            Ok(())
        }
    }

    pub fn update_seat(&mut self, params: SeatUpdateParams) -> Result<SeatView, WireError> {
        let running = self.agents.iter().any(|a| a.id == params.name.as_str());
        let view = self.seats.update(params, running)?;
        self.version += 1;
        Ok(view)
    }

    /// `history`'s selection: the caller's conversation with one address, two addresses' conversation, or all.
    pub fn history(&self, with: &[Address]) -> Vec<Message> {
        self.messages
            .iter()
            .filter(|m| match with {
                [] => true,
                [other] => m.between(&self.me, other),
                [a, b, ..] => m.between(a, b),
            })
            .cloned()
            .collect()
    }

    /// Messages after number `after`, as `history` selects them.
    pub fn history_after(&self, with: &[Address], after: u64) -> Vec<Message> {
        self.history(with)
            .into_iter()
            .filter(|m| m.number() > after)
            .collect()
    }

    pub fn seen(&mut self, with: &str, up_to: &str) -> Result<u64, WireError> {
        let id = up_to.parse().ok().filter(|id| self.find(id).is_some());
        let Some(up_to) = id else {
            return Err(WireError::new(
                code::NOT_FOUND,
                format!("no message {up_to}"),
            ));
        };
        self.mark_seen(with, &up_to);
        self.version += 1;
        Ok(self
            .status()
            .agents
            .into_iter()
            .find(|a| a.id == with)
            .map_or(0, |a| a.unseen))
    }

    /// The trace lines of `id`'s latest `turns` turns (those numbered below `before`), and where they end.
    pub fn trace(
        &self,
        id: &str,
        turns: usize,
        before: Option<u64>,
    ) -> Result<(Vec<TraceLine>, usize), WireError> {
        let agent =
            self.agents.iter().find(|a| a.id == id).ok_or_else(|| {
                WireError::new(code::NOT_FOUND, format!("no agent {id} is running"))
            })?;
        let starts: Vec<(usize, u64)> = agent
            .trace
            .iter()
            .enumerate()
            .filter_map(|(at, line)| match line {
                TraceLine::Turn(t) => Some((at, t.turn)),
                _ => None,
            })
            .collect();
        let end = match before {
            Some(before) => starts
                .iter()
                .find(|(_, t)| *t >= before)
                .map_or(agent.trace.len(), |(at, _)| *at),
            None => agent.trace.len(),
        };
        let kept: Vec<usize> = starts
            .iter()
            .filter(|(at, _)| *at < end)
            .map(|(at, _)| *at)
            .collect();
        let start = kept
            .len()
            .checked_sub(turns.max(1))
            .and_then(|i| kept.get(i))
            .or(kept.first())
            .copied()
            .unwrap_or(end);
        let lines = agent.trace.get(start..end).unwrap_or_default().to_vec();
        Ok((lines, agent.trace.len()))
    }

    /// `id`'s trace lines from `cursor` on, and the new cursor. `None`: the agent is gone.
    pub fn trace_since(&self, id: &str, cursor: usize) -> Option<(Vec<TraceLine>, usize)> {
        let agent = self.agents.iter().find(|a| a.id == id)?;
        Some((
            agent.trace.get(cursor..).unwrap_or_default().to_vec(),
            agent.trace.len(),
        ))
    }

    pub fn step_body(&self, id: &str, step: u64) -> Result<StepBody, WireError> {
        self.agents
            .iter()
            .find(|a| a.id == id)
            .and_then(|a| a.bodies.get(&step))
            .map(|body| StepBody {
                step,
                body: body.clone(),
                truncated: false,
            })
            .ok_or_else(|| {
                WireError::new(code::NOT_FOUND, format!("{id} has no tool result {step}"))
            })
    }

    pub fn list(&self) -> ListResult {
        let seats = self.seats.configs();
        ListResult {
            ids: self.agents.iter().map(|a| a.id.clone()).collect(),
            entries: self
                .agents
                .iter()
                .map(|a| {
                    let cfg = seats.get(a.id.as_str());
                    ListEntry {
                        id: a.id.clone(),
                        running: true,
                        seat: cfg.is_some(),
                        summary: cfg.map_or_else(|| a.summary.clone(), |cfg| cfg.summary.clone()),
                    }
                })
                .collect(),
        }
    }

    /// The answer to a message, if any: a message from its recipient pointing at it.
    pub fn answer_to(&self, id: &MessageId) -> Option<Message> {
        let asked = self.find(id)?;
        self.messages
            .iter()
            .find(|m| m.reply_to.as_ref() == Some(id) && m.from == asked.to)
            .cloned()
    }
}

/// The demo's seat profiles are fictional. No commands, tools or paths here are used to run agents.
fn demo_seat(agent: &Agent, dir: PathBuf) -> Result<SeatConfig, BadId> {
    let id = agent.id.as_str();
    let mut cfg = SeatConfig {
        summary: agent.summary.clone(),
        lead: agent.lead.as_ref().and_then(|lead| lead.parse().ok()),
        section: (id == "ux").then(|| "design".into()),
        harness: Some(agent.harness.clone()),
        model: agent.model.clone(),
        dir: Some(dir),
        manage: matches!(id, "chief" | "core" | "ux"),
        ..SeatConfig::default()
    };
    match id {
        "reviewer" => {
            cfg.effort = Some("high".into());
            cfg.skills = vec!["code-review".parse()?, "release-notes".parse()?];
            cfg.mcps = vec!["pull-requests".parse()?];
            cfg.sandbox.ro = vec![
                "~/projects/handbook".into(),
                "~/projects/test-fixtures".into(),
            ];
            cfg.sandbox.rw = vec!["~/projects/demo-shop/.worktrees/review-12".into()];
        }
        "builder-i12" => {
            cfg.sandbox.offline = true;
            cfg.sandbox.ro = vec!["~/projects/test-fixtures".into()];
        }
        _ => {}
    }
    Ok(cfg)
}

/// What the designer does once the person has answered.
fn after_answer(body: &str) -> Vec<Beat> {
    let s = short(body);
    vec![
        think("That settles it. Writing it into the design."),
        call(
            "Edit",
            "docs/superpowers/specs/2026-12-03-atm-core-interaction-design.md",
        ),
        ok("1 edit applied"),
        Beat::Final(format!("(stand-in) Thanks. The design now says: “{s}”.")),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Timing = Timing {
        beat_ms: 10,
        hold_ms: 1_000,
    };
    const NOW: u64 = 10_000_000;

    fn me() -> Address {
        "@owner".parse().unwrap()
    }

    struct TestWorld {
        world: World,
        _home: tempfile::TempDir,
    }

    impl std::ops::Deref for TestWorld {
        type Target = World;

        fn deref(&self) -> &World {
            &self.world
        }
    }

    impl std::ops::DerefMut for TestWorld {
        fn deref_mut(&mut self) -> &mut World {
            &mut self.world
        }
    }

    fn world() -> TestWorld {
        let home = tempfile::tempdir().unwrap();
        let world = World::new(me(), Paths::at(home.path()), T, NOW).unwrap();
        TestWorld { world, _home: home }
    }

    fn agent<'a>(s: &'a StatusLine, id: &str) -> &'a AgentStatus {
        s.agents.iter().find(|a| a.id == id).unwrap()
    }

    fn send(to: &str, body: &str, blocker: bool) -> SendParams {
        SendParams {
            as_: None,
            sent_at: None,
            edits: None,
            to: Some(to.into()),
            reply_to: None,
            body: body.into(),
            blocker,
            wait: false,
            fyi: false,
            images: Vec::new(),
            files: Vec::new(),
        }
    }

    /// Ticks until `id` is idle; panics after many beats.
    fn run_out(w: &mut World, id: &str, mut now: u64) -> u64 {
        for _ in 0..500 {
            now += T.beat_ms;
            w.tick(now);
            if agent(&w.status(), id).work == Work::Idle {
                return now;
            }
        }
        panic!("{id} never went idle");
    }

    #[test]
    fn a_new_seat_is_saved_before_the_stand_in_starts_it() {
        let mut w = world();
        let new: SeatNewParams = serde_json::from_value(serde_json::json!({
            "name": "new-reviewer", "lead": "core", "harness": "codex", "model": "gpt-demo",
            "dir": "/work/review", "sandbox": {"logins": ["~/login-one", "~/login-two"]},
        }))
        .unwrap();
        assert!(!w.create_seat(new.clone()).unwrap().running);
        assert_eq!(w.create_seat(new.clone()).unwrap_err().code, code::CONFLICT);
        let params: StartParams = serde_json::from_value(serde_json::json!({
            "seat": "new-reviewer", "dir": "/work/fallback", "dir_explicit": false,
        }))
        .unwrap();
        assert_eq!(w.start_seat(params).unwrap().id, "new-reviewer");
        let view = w.seat(&new.name).unwrap();
        assert!(view.running);
        assert_eq!(view.sandbox.logins, new.sandbox.logins);
        let status = w.status();
        let a = agent(&status, "new-reviewer");
        assert_eq!(a.lead.as_deref(), Some("core"));
        assert_eq!(a.dir, new.dir);
        assert_eq!(a.harness, "codex");
        assert_eq!(a.work, Work::Idle);
    }

    #[test]
    fn a_model_pick_changes_the_live_model_only_when_sent_to_claude() {
        let mut w = world();
        let pick: SeatUpdateParams = serde_json::from_value(serde_json::json!({
            "name": "reviewer", "model": "claude-fable-5-2",
        }))
        .unwrap();
        let saved = w.update_seat(pick).unwrap();
        assert_eq!(saved.model.as_deref(), Some("claude-fable-5-2"));
        assert_eq!(
            agent(&w.status(), "reviewer").model.as_deref(),
            Some("claude-opus-5-5")
        );

        let command = "/model claude-fable-5-2";
        let sent = w
            .send(&me(), &send("reviewer", command, true), NOW)
            .unwrap();
        assert_eq!(sent.body, command);
        assert_eq!(
            agent(&w.status(), "reviewer").model.as_deref(),
            Some("claude-fable-5-2")
        );

        for body in ["/model bogus", "/model claude-opus-5-5 please"] {
            w.send(&me(), &send("reviewer", body, true), NOW).unwrap();
        }
        assert_eq!(
            agent(&w.status(), "reviewer").model.as_deref(),
            Some("claude-fable-5-2")
        );
        w.send(&me(), &send("pi-1", command, true), NOW).unwrap();
        assert_eq!(
            agent(&w.status(), "pi-1").model.as_deref(),
            Some("openai-codex/gpt-5.6-luna")
        );
    }

    #[test]
    fn the_cast_starts_as_the_sketch() {
        let w = world();
        let s = w.status();
        assert_eq!(
            w.list().ids,
            [
                "chief",
                "designer3",
                "reviewer",
                "builder-i12",
                "pi-1",
                "core",
                "ux",
                "reporter",
                "maths-tutor"
            ]
        );
        // Two teams for the agents pane's sections; chief and pi-1 report to nobody.
        let lead = |id: &str| agent(&s, id).lead.clone();
        assert_eq!(lead("reviewer").as_deref(), Some("core"));
        assert_eq!(lead("builder-i12").as_deref(), Some("core"));
        assert_eq!(lead("designer3").as_deref(), Some("ux"));
        assert_eq!(
            (lead("chief"), lead("pi-1"), lead("core")),
            (None, None, None)
        );
        assert_eq!(agent(&s, "chief").work, Work::Idle);
        assert_eq!(agent(&s, "chief").unseen, 1);
        assert_eq!(agent(&s, "designer3").blocked.len(), 1);
        assert!(matches!(agent(&s, "reviewer").work, Work::Working { .. }));
        assert!(!agent(&s, "builder-i12").interrupt);
    }

    #[test]
    fn reporter_has_a_page_of_history_and_forty_unseen_reports() {
        let mut w = world();
        let history = w.history(&["reporter".parse().unwrap()]);
        assert_eq!(history.len(), 210);
        assert_eq!(agent(&w.status(), "reporter").unseen, 40);
        let newest = history.last().unwrap().id.to_string();
        assert_eq!(w.seen("reporter", &newest).unwrap(), 0);
    }

    #[test]
    fn the_maths_tutor_has_one_unread_lesson() {
        let w = world();
        let history = w.history(&["maths-tutor".parse().unwrap()]);
        assert_eq!(agent(&w.status(), "maths-tutor").unseen, 1);
        let [first, second] = history.as_slice() else {
            panic!("expected two maths lessons");
        };
        assert!(first.body.contains(r"\begin{bmatrix}"));
        assert!(first.body.contains("it costs $5 and $10"));
        assert!(first.body.contains(r"$$\frac{1}{$$"));
        assert_eq!(second.body.matches(r"\begin{pmatrix}").count(), 2);
        assert!(second.body.contains(r"\begin{aligned}"));
        assert!(second.body.contains(r"\begin{cases}"));
        assert!(second.body.contains(r"\pmod{p}"));
        assert!(second.body.contains(r"\lim_{n\to\infty}"));
        assert!(second.body.contains(r"\underbrace{a+b}_{n} + x^2"));
    }

    #[test]
    fn an_idle_agent_answers_and_the_final_text_comes_back() {
        let mut w = world();
        let m = w.send(&me(), &send("pi-1", "hello", false), NOW).unwrap();
        assert!(matches!(
            agent(&w.status(), "pi-1").work,
            Work::Working { .. }
        ));
        run_out(&mut w, "pi-1", NOW);
        let back = w.answer_to(&m.id).unwrap();
        assert!(back.final_text && back.body.contains("hello"));
        assert_eq!(agent(&w.status(), "pi-1").unseen, 1);
        w.seen("pi-1", &back.id.to_string()).unwrap();
        assert_eq!(agent(&w.status(), "pi-1").unseen, 0);
    }

    #[test]
    fn a_blocker_is_slipped_in_at_the_next_step_and_a_plain_one_waits() {
        let mut w = world();
        let urgent = w
            .send(&me(), &send("reviewer", "check the ADR", true), NOW)
            .unwrap();
        let plain = w
            .send(&me(), &send("reviewer", "later", false), NOW)
            .unwrap();
        w.tick(NOW + 5_000);
        assert!(w.answer_to(&urgent.id).is_some(), "taken at the next step");
        assert!(w.answer_to(&plain.id).is_none());
        // The plain one starts the next turn as soon as that one ends, so the agent is idle only after both.
        run_out(&mut w, "reviewer", NOW + 5_000);
        assert!(w.answer_to(&plain.id).is_some());
    }

    #[test]
    fn an_untaken_message_is_edited_in_its_place() {
        let mut w = world();
        let edit = |old: &MessageId, body: &str| SendParams {
            to: None,
            edits: Some(old.to_string()),
            ..send("", body, false)
        };
        let first = w
            .send(&me(), &send("reviewer", "run the tests", false), NOW)
            .unwrap();
        let second = w
            .send(&me(), &send("reviewer", "then the lints", false), NOW)
            .unwrap();
        let new = w
            .send(&me(), &edit(&first.id, "run the tests twice"), NOW + 1)
            .unwrap();
        assert_eq!(new.edits, Some(first.id));
        assert_eq!(
            (&new.to, new.blocker, new.reply_to),
            (&first.to, false, None)
        );
        assert_eq!(
            agent(&w.status(), "reviewer").untaken,
            [second.id.to_string(), new.id.to_string()],
            "the new one is untaken and the old one is not"
        );
        // The history keeps both, the old one marked; only the new one is ever answered.
        let history = w.history(&["reviewer".parse().unwrap()]);
        let withdrawn = |id: &MessageId| history.iter().find(|m| &m.id == id).map(|m| m.withdrawn);
        assert_eq!(
            (withdrawn(&first.id), withdrawn(&new.id)),
            (Some(true), Some(false))
        );
        run_out(&mut w, "reviewer", NOW + 5_000);
        let answer = w.answer_to(&new.id).unwrap();
        assert!(answer.body.contains("twice"), "{}", answer.body);
        assert!(w.answer_to(&first.id).is_none());
        // It waited where the old one waited: ahead of the second.
        let later = run_out(&mut w, "reviewer", NOW + 600_000);
        run_out(&mut w, "reviewer", later);
        assert!(answer.number() < w.answer_to(&second.id).unwrap().number());

        // What cannot be edited: a message taken, one of somebody else's, and with an address as well.
        let taken = w.send(&me(), &edit(&new.id, "again"), NOW).unwrap_err();
        assert_eq!(taken.code, code::ALREADY_TAKEN);
        assert_eq!(taken.message, format!("{} has already been taken", new.id));
        let theirs = w
            .send(&me(), &edit(&answer.id, "mine now"), NOW)
            .unwrap_err();
        assert_eq!(theirs.code, code::REFUSED);
        // Nor an urgent one to a working agent: its program has it at once, though it is not yet seen.
        let urgent = w
            .send(&me(), &send("builder-i12", "stop there", true), NOW)
            .unwrap();
        assert!(agent(&w.status(), "builder-i12")
            .untaken
            .contains(&urgent.id.to_string()));
        assert_eq!(
            w.send(&me(), &edit(&urgent.id, "wait"), NOW)
                .unwrap_err()
                .code,
            code::ALREADY_TAKEN
        );
        let both = SendParams {
            to: Some("reviewer".into()),
            ..edit(&second.id, "x")
        };
        assert_eq!(
            w.send(&me(), &both, NOW).unwrap_err().code,
            code::INVALID_PARAMS
        );
    }

    #[test]
    fn interrupt_holds_for_the_interrupter() {
        let mut w = world();
        let waiting = w
            .send(&me(), &send("reviewer", "queued", false), NOW)
            .unwrap();
        assert_eq!(
            agent(&w.status(), "reviewer").untaken,
            [waiting.id.to_string()]
        );
        let r = w.interrupt(&me(), "reviewer", NOW).unwrap();
        assert_eq!(r.held_until, Some(NOW + T.hold_ms));
        let s = w.status();
        assert_eq!(agent(&s, "reviewer").work, Work::Idle);
        assert!(agent(&s, "reviewer").hold.is_some());
        let (lines, _) = w.trace("reviewer", 1, None).unwrap();
        assert!(matches!(
            lines.last(),
            Some(TraceLine::Ended(TurnEnd {
                how: Ended::Interrupted { .. },
                ..
            }))
        ));
        // The sender of the interrupted turn's message is told.
        let notice = w
            .history(&["reviewer".parse().unwrap()])
            .into_iter()
            .rev()
            .find(|m| m.notice)
            .unwrap();
        assert!(notice.body.contains("interrupted by @owner"));
        // Nothing waiting starts while held; the interrupter's message goes first.
        w.tick(NOW + 500);
        assert_eq!(agent(&w.status(), "reviewer").work, Work::Idle);
        let mine = w
            .send(&me(), &send("reviewer", "what I meant", false), NOW + 600)
            .unwrap();
        match &agent(&w.status(), "reviewer").work {
            Work::Working { message, .. } => assert_eq!(message, &Some(mine.id.to_string())),
            other => panic!("{other:?}"),
        }
        assert!(w.answer_to(&waiting.id).is_none());
        // Held, so not yet seen; mine started its turn, so it is.
        assert_eq!(
            agent(&w.status(), "reviewer").untaken,
            [waiting.id.to_string()]
        );
    }

    #[test]
    fn the_hold_runs_out() {
        let mut w = world();
        let waiting = w
            .send(&me(), &send("reviewer", "queued", false), NOW)
            .unwrap();
        w.interrupt(&me(), "reviewer", NOW).unwrap();
        w.tick(NOW + T.hold_ms);
        match &agent(&w.status(), "reviewer").work {
            Work::Working { message, .. } => {
                assert_eq!(message, &Some(waiting.id.to_string()))
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn interrupt_refusals() {
        let mut w = world();
        let e = w.interrupt(&me(), "pi-1", NOW).unwrap_err();
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            ("refused", "pi-1 is idle: no turn to interrupt")
        );
        let e = w.interrupt(&me(), "builder-i12", NOW).unwrap_err();
        assert!(
            e.message.starts_with("codex cannot end a turn"),
            "{}",
            e.message
        );
        assert!(matches!(
            agent(&w.status(), "builder-i12").work,
            Work::Working { .. }
        ));
        assert_eq!(
            w.interrupt(&me(), "nobody", NOW).unwrap_err().code,
            "not_found"
        );
    }

    #[test]
    fn answering_the_blocker_clears_it_and_the_turn_goes_on() {
        let mut w = world();
        let asked = agent(&w.status(), "designer3").blocked[0].clone();
        let p = SendParams {
            as_: None,
            sent_at: None,
            edits: None,
            to: None,
            reply_to: Some(asked),
            body: "stay as I left it".into(),
            blocker: false,
            wait: false,
            fyi: false,
            images: Vec::new(),
            files: Vec::new(),
        };
        w.send(&me(), &p, NOW).unwrap();
        assert!(agent(&w.status(), "designer3").blocked.is_empty());
        run_out(&mut w, "designer3", NOW);
    }

    #[test]
    fn trace_reads_back_by_turn() {
        let w = world();
        let (last, cursor) = w.trace("reviewer", 1, None).unwrap();
        assert!(matches!(
            last.first(),
            Some(TraceLine::Turn(TurnStart { turn: 2, .. }))
        ));
        let (earlier, _) = w.trace("reviewer", 1, Some(2)).unwrap();
        assert!(matches!(
            earlier.first(),
            Some(TraceLine::Turn(TurnStart { turn: 1, .. }))
        ));
        assert!(matches!(earlier.last(), Some(TraceLine::Ended(_))));
        let (none, _) = w.trace("reviewer", 1, Some(1)).unwrap();
        assert!(none.is_empty());
        let (both, _) = w.trace("reviewer", 5, None).unwrap();
        assert_eq!(both.len(), earlier.len() + last.len());
        assert_eq!(w.trace_since("reviewer", cursor).unwrap().0, vec![]);
        let (empty, _) = w.trace("pi-1", 1, None).unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn tool_bodies_are_fetched_by_step() {
        let w = world();
        let (lines, _) = w.trace("chief", 1, None).unwrap();
        let n = lines
            .iter()
            .find_map(|l| match l {
                TraceLine::Step(Step {
                    n,
                    kind: StepKind::ToolResult { .. },
                    ..
                }) => Some(*n),
                _ => None,
            })
            .unwrap();
        assert!(w
            .step_body("chief", n)
            .unwrap()
            .body
            .contains("builder-i12"));
        assert_eq!(w.step_body("chief", 999).unwrap_err().code, "not_found");
    }
    /// A file of `bytes` in `dir`, and the picture a send names it as.
    fn file(dir: &tempfile::TempDir, name: &str, bytes: &[u8], number: u32) -> SendImage {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        SendImage {
            number,
            path: path.to_string_lossy().into_owned(),
        }
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR and the rest";

    #[test]
    fn a_persons_pictures_are_listed_on_the_stored_message() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = world();
        let mut p = send(
            "chief",
            "what is wrong in [Image #1] and [Image #2]?",
            false,
        );
        p.images = vec![
            file(&dir, "a.png", PNG, 1),
            file(&dir, "b.jpg", b"\xff\xd8\xff\xe0 jpeg", 2),
        ];
        let sent = w.send(&me(), &p, NOW).unwrap();
        let kinds: Vec<_> = sent
            .images
            .iter()
            .map(|i| (i.number, i.media_type.as_str(), i.bytes))
            .collect();
        assert_eq!(
            kinds,
            [(1, "image/png", PNG.len() as u64), (2, "image/jpeg", 9)]
        );
        // The body is as typed, and the history line carries the list.
        assert_eq!(sent.body, "what is wrong in [Image #1] and [Image #2]?");
        let line = serde_json::to_value(w.find(&sent.id).unwrap()).unwrap();
        assert_eq!(line["images"][0]["media_type"], "image/png");
        std::fs::remove_file(&p.images[0].path).unwrap();
        assert_eq!(&*w.picture(&me(), sent.id, 1).unwrap().bytes, PNG);
        assert!(matches!(w.picture(&me(), sent.id, 3), Err(e) if e.code == code::NOT_FOUND));
        // A message without pictures says nothing of them.
        let plain = w
            .send(&me(), &send("chief", "and this?", false), NOW)
            .unwrap();
        assert!(serde_json::to_value(&plain)
            .unwrap()
            .get("images")
            .is_none());
    }

    #[test]
    fn a_send_with_a_picture_that_cannot_go_is_refused_whole() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = world();
        let before = w.history(&[]).len();
        let mut refused = |images: Vec<SendImage>, from: &Address| {
            let mut p = send("chief", "see [Image #1]", false);
            p.images = images;
            w.send(from, &p, NOW).unwrap_err()
        };
        // Not a picture, whatever its name says.
        let e = refused(vec![file(&dir, "notes.png", b"just text", 1)], &me());
        assert_eq!(e.code, code::INVALID_PARAMS);
        assert_eq!(
            e.message,
            "Image #1 is not a PNG, JPEG, GIF or WebP picture"
        );
        // Not there.
        let gone = SendImage {
            number: 1,
            path: dir.path().join("gone.png").to_string_lossy().into_owned(),
        };
        let e = refused(vec![gone], &me());
        assert!(
            e.message.starts_with("Image #1: cannot read "),
            "{}",
            e.message
        );
        // One number for two pictures.
        let twice = vec![file(&dir, "a.png", PNG, 1), file(&dir, "b.png", PNG, 1)];
        assert_eq!(refused(twice, &me()).message, "Image #1 is given twice");
        // Too large: the size is the file's, read before any of it is.
        let large = file(&dir, "large.png", PNG, 1);
        let f = std::fs::OpenOptions::new().write(true).open(&large.path);
        f.unwrap().set_len(MAX_IMAGE + 1).unwrap();
        let e = refused(vec![large], &me());
        assert!(
            e.message.starts_with("Image #1 is 10485761 bytes"),
            "{}",
            e.message
        );
        // From an agent.
        let agent: Address = "reviewer".parse().unwrap();
        let e = refused(vec![file(&dir, "c.png", PNG, 1)], &agent);
        assert_eq!(e.code, code::REFUSED);
        assert_eq!(w.history(&[]).len(), before, "nothing was stored");
    }
}
