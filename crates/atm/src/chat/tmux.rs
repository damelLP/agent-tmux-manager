//! Asking the running tmux: the pane a part runs in, the window's focus, and the layout actions. atm never edits
//! the owner's tmux configuration; everything here is a command to the tmux server the part runs under.
//!
//! What a part keeps in tmux: the window option `@atm-focus` (the selected agent, shared by the parts that follow
//! it), and on its own pane `@atm-part` (agents, talk, trace or profile), `@atm-pin` (the agent it is pinned to) and
//! `@atm-insert` (ask Talk to open the box or start a quick chat) and `@atm-notice` (what a layout
//! action left for the part to say, as the keyboard went to it). A pane atm made itself carries
//! `@atm-made`, the process atm started in it: only such a pane, still running that process, is ever killed. A part
//! started by hand, or in a pane respawned since, is asked to end with `@atm-quit` instead, so its pane, and the
//! shell it ran from, stay.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// One part's view of tmux: the pane it runs in.
#[derive(Clone, Debug)]
pub struct Tmux {
    pub pane: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TalkRequest {
    Insert,
    Quick,
}

/// What a part reads from tmux on each poll.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Poll {
    pub focus: Option<String>,
    /// Its window is the active window of an attached session.
    pub shown: bool,
    pub talk: Option<TalkRequest>,
    /// A layout action asked this part to end.
    pub quit: bool,
    /// What a layout action left for this part to say.
    pub notice: Option<String>,
}

/// A pane of the part's window, as `list-panes` names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pane {
    pub id: String,
    /// A built-in part's name, or empty for a pane that is not a part.
    pub part: String,
    /// The agent a pinned part shows; empty when it follows.
    pub pin: String,
    /// The pane of his own (`atm-chat-NAME`) the client opened here and that still runs it, by NAME; else empty.
    pub own: String,
}

/// A pane's rectangle in the window, in cells.
pub struct Rect {
    left: u16,
    top: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    /// Is `right` directly beside this pane, with only a separator between them?
    pub fn is_left_of(&self, right: &Self) -> bool {
        self.top == right.top
            && self.height == right.height
            && u32::from(self.left) + u32::from(self.width) + 1 == u32::from(right.left)
    }

    /// The full column, if `below` is directly below this pane at the same width.
    pub fn with_below(&self, below: &Self) -> Option<Self> {
        (self.left == below.left
            && self.width == below.width
            && self.top + self.height + 1 == below.top)
            .then(|| Self {
                height: self.height + below.height + 1,
                ..*self
            })
    }
}

/// The panes of the default layout that exist, and the parts beyond it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Layout {
    pub agents: Option<String>,
    pub talk: Option<String>,
    pub trace: Option<String>,
    pub profile: Option<String>,
    /// Parts beyond the default layout (a second talk pane, a pinned trace). Panes that are not parts
    /// are never listed: atm leaves them alone.
    pub extra: Vec<String>,
}

/// What `poll` asked tmux, one line of tab-separated fields.
fn parse_poll(text: &str) -> Option<Poll> {
    // The notice is the last field: whatever it holds, it is one.
    let mut fields = text.splitn(8, '\t');
    let focus = fields.next().filter(|f| !f.is_empty()).map(str::to_owned);
    let active = fields.next() == Some("1");
    let attached = fields.next().is_some_and(|n| n != "0" && !n.is_empty());
    let talk = match fields.next() {
        Some("1") => Some(TalkRequest::Insert),
        Some("quick") => Some(TalkRequest::Quick),
        _ => None,
    };
    // With another pane of the window zoomed, this one is not on screen.
    let zoomed = fields.next() == Some("1");
    let this_active = fields.next() == Some("1");
    let quit = fields.next() == Some("1");
    let notice = fields.next().filter(|n| !n.is_empty()).map(str::to_owned);
    Some(Poll {
        focus,
        shown: active && attached && (!zoomed || this_active),
        talk,
        quit,
        notice,
    })
}

/// `list-panes` lines: id, part, pin, the pid that marked the part, the pane of his own opened there, and for
/// that one the process atm started in the pane, the process it runs now and whether it is dead. A part whose
/// process is not `alive` has ended, and its pane (a shell that ran it, say) is no part: a layout action must not
/// close it. A pane of his own whose program has ended (tmux kept the pane) or that was respawned since is not
/// open: `=` opens it again.
pub fn parse_panes(text: &str, alive: impl Fn(u32) -> bool) -> Vec<Pane> {
    text.lines()
        .map(|line| {
            let mut f = line.split('\t');
            let id = f.next().unwrap_or_default().to_owned();
            let part = f.next().unwrap_or_default();
            let pin = f.next().unwrap_or_default();
            let running = f
                .next()
                .and_then(|pid| pid.parse().ok())
                .is_some_and(&alive);
            let (part, pin) = if running { (part, pin) } else { ("", "") };
            let own = f.next().unwrap_or_default();
            let (made, pid) = (f.next().unwrap_or_default(), f.next().unwrap_or_default());
            let open = atm_made(made, pid) && f.next() != Some("1");
            Pane {
                id,
                part: part.to_owned(),
                pin: pin.to_owned(),
                own: if open { own } else { "" }.to_owned(),
            }
        })
        .collect()
}

/// Sorts a window's panes into the default layout and the rest. `keep` (the pane asking) is preferred for
/// its own role.
pub fn classify(panes: &[Pane], keep: &str) -> Layout {
    let mut layout = Layout::default();
    let mut ordered: Vec<&Pane> = panes.iter().filter(|p| p.id == keep).collect();
    ordered.extend(panes.iter().filter(|p| p.id != keep));
    for p in ordered {
        let slot = match (p.part.as_str(), p.pin.is_empty()) {
            ("agents", _) => &mut layout.agents,
            ("talk", true) => &mut layout.talk,
            ("trace", true) => &mut layout.trace,
            ("profile", _) => &mut layout.profile,
            ("", _) => continue,
            _ => {
                layout.extra.push(p.id.clone());
                continue;
            }
        };
        if slot.is_none() {
            *slot = Some(p.id.clone());
        } else {
            layout.extra.push(p.id.clone());
        }
    }
    layout
}

/// The pane of this window that is open for the pane of his own `name`, if the client opened one.
pub fn open_for<'a>(panes: &'a [Pane], name: &str) -> Option<&'a str> {
    panes.iter().find(|p| p.own == name).map(|p| p.id.as_str())
}

/// Other parts of the same chat window; leave ordinary and custom panes alone.
fn chat_peers<'a>(panes: &'a [Pane], current: &'a str) -> impl Iterator<Item = &'a str> {
    panes
        .iter()
        .filter(move |p| {
            p.id != current && matches!(p.part.as_str(), "agents" | "talk" | "trace" | "profile")
        })
        .map(|p| p.id.as_str())
}

/// `text` as one word for a POSIX shell.
pub fn quote(text: &str) -> String {
    if !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c))
    {
        return text.to_owned();
    }
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// How a new pane starts: a program by its full path, with this part's state, settings and PATH, and
/// `ATM_SOCKET` removed. Restate these after tmux's login shell runs its startup files.
#[derive(Clone, Debug)]
pub struct Launch {
    /// This same atm.
    pub exe: PathBuf,
    /// The explicit state and settings override, if any. The default state folder is not an override.
    pub atm_core_home: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub xdg_config_home: Option<OsString>,
    /// The part's own PATH, where it found it; a pane of his own calls `atm` and finds programs through it.
    pub path: Option<OsString>,
}

impl Launch {
    fn environment(&self) -> [(&'static str, Option<&OsStr>); 4] {
        [
            ("ATM_SOCKET", None),
            (
                "ATM_CORE_HOME",
                self.atm_core_home.as_deref().map(Path::as_os_str),
            ),
            ("HOME", self.home.as_deref().map(Path::as_os_str)),
            ("XDG_CONFIG_HOME", self.xdg_config_home.as_deref()),
        ]
    }

    /// Start this atm directly (for a `:` command), without a shell or a new pane.
    pub(super) fn process(&self) -> Command {
        let mut command = Command::new(&self.exe);
        for (key, value) in self.environment() {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        command
    }

    /// The shell command a new pane runs for this atm with `args`.
    pub fn command(&self, args: &[&str]) -> String {
        self.program(&self.exe, args)
    }

    /// The shell command a new pane runs for `program` with `args`.
    pub fn program(&self, program: &Path, args: &[&str]) -> String {
        let mut words = vec!["env".to_owned()];
        let settings = self.environment();
        for (key, value) in settings {
            if value.is_none() {
                words.extend(["-u".to_owned(), key.to_owned()]);
            }
        }
        for (key, value) in settings {
            if let Some(value) = value {
                words.push(quote(&format!("{key}={}", value.to_string_lossy())));
            }
        }
        if let Some(path) = &self.path {
            words.push(quote(&format!("PATH={}", path.to_string_lossy())));
        }
        words.push(quote(&program.to_string_lossy()));
        words.extend(args.iter().map(|a| quote(a)));
        words.join(" ")
    }
}

/// Marks `pane`, just made by atm, as atm's own while it runs the process atm started in it, and returns it. tmux
/// never gives a pane id twice in a server's life, so the mark cannot pass to another pane; a pane respawned with
/// another process (`respawn-pane`) keeps the mark, which no longer names its process. A pane that cannot be
/// marked is killed here: `Tmux::close` kills only a marked one.
fn made(pane: String) -> Result<String, String> {
    marked_split(
        pane,
        |pane| {
            let pid = run(&["display-message", "-p", "-t", pane, "#{pane_pid}"])?;
            run(&["set-option", "-p", "-t", pane, "@atm-made", &pid]).map(drop)
        },
        |pane| run(&["kill-pane", "-t", pane]).map(drop),
    )
}

/// Accepts only a pane id from `split-window` before issuing any command that targets it.
fn marked_split(
    pane: String,
    mark: impl FnOnce(&str) -> Result<(), String>,
    close: impl FnOnce(&str) -> Result<(), String>,
) -> Result<String, String> {
    if !pane
        .strip_prefix('%')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(format!(
            "tmux split-window returned an invalid pane id: {pane:?}"
        ));
    }
    marked(pane, mark, close)
}

/// `pane`, just opened, once `mark` has marked it. One that cannot be marked is closed again: without atm's own
/// mark nothing would ever kill it, and without its name it would not count as open, so the next `=` would open
/// a second. Returns why it could not be marked.
pub fn marked(
    pane: String,
    mark: impl FnOnce(&str) -> Result<(), String>,
    close: impl FnOnce(&str) -> Result<(), String>,
) -> Result<String, String> {
    match mark(&pane) {
        Ok(()) => Ok(pane),
        Err(why) => {
            let _ = close(&pane);
            Err(why)
        }
    }
}

/// Whether a pane whose `@atm-made` is `mark` and whose process is `pid` still runs what atm started in it: only
/// then is it atm's to kill.
fn atm_made(mark: &str, pid: &str) -> bool {
    !mark.is_empty() && mark == pid
}

#[cfg(test)]
pub(super) mod test_server;

fn output(args: &[impl AsRef<OsStr>]) -> Result<Output, String> {
    let mut tmux = Command::new("tmux");
    #[cfg(test)]
    test_server::bind(&mut tmux)?;
    tmux.args(args)
        .output()
        .map_err(|e| format!("cannot run tmux: {e}"))
}

/// Runs tmux with `args` and returns what it printed, trimmed of its last newline.
fn run(args: &[impl AsRef<OsStr>]) -> Result<String, String> {
    let out = output(args)?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let what = args
            .first()
            .map(|a| a.as_ref().to_string_lossy().into_owned())
            .unwrap_or_default();
        return Err(format!("tmux {what}: {}", err.trim()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text.strip_suffix('\n').unwrap_or(&text).to_owned())
}

/// Supply our title style as a tmux format, but never interpret the caller's text as one.
fn popup_title(title: &str) -> String {
    let title = title.replace('#', "##");
    // `default` inherits the border's foreground; the title needs the terminal's foreground.
    format!("#[fg=terminal,bold] {title} #[default]")
}

fn popup_result(out: Output) -> Result<bool, String> {
    if out.status.success() {
        return Ok(true);
    }
    let err = String::from_utf8_lossy(&out.stderr);
    match err.trim() {
        "" => Ok(false), // tmux returned the editor's failure status, without a diagnostic of its own.
        why => Err(format!("tmux display-popup: {why}")),
    }
}

impl Tmux {
    /// The pane this process runs in, when it runs inside tmux.
    pub fn here() -> Option<Tmux> {
        std::env::var_os("TMUX").filter(|t| !t.is_empty())?;
        let pane = std::env::var("TMUX_PANE").ok().filter(|p| !p.is_empty())?;
        Some(Tmux { pane })
    }

    pub fn poll(&self) -> Option<Poll> {
        let text = run(&[
            "display-message",
            "-p",
            "-t",
            &self.pane,
            "#{@atm-focus}\t#{window_active}\t#{session_attached}\t#{@atm-insert}\t#{window_zoomed_flag}\t#{pane_active}\t#{@atm-quit}\t#{@atm-notice}",
        ])
        .ok()?;
        parse_poll(&text)
    }

    pub fn set_focus(&self, id: &str) -> Result<(), String> {
        run(&["set-option", "-w", "-t", &self.pane, "@atm-focus", id]).map(drop)
    }

    /// Names this pane's part, so layout actions can find it, with the process that runs it: once that has
    /// ended, the pane counts as a part no more (see [`parse_panes`]).
    pub fn mark(&self, part: &str, pin: Option<&str>) -> Result<(), String> {
        let pid = std::process::id().to_string();
        // An ask to end, left for a part before this one, is not for this one.
        run(&["set-option", "-p", "-u", "-t", &self.pane, "@atm-quit"])?;
        run(&["set-option", "-p", "-t", &self.pane, "@atm-pid", &pid])?;
        run(&["set-option", "-p", "-t", &self.pane, "@atm-part", part])?;
        match pin {
            Some(pin) => run(&["set-option", "-p", "-t", &self.pane, "@atm-pin", pin]).map(drop),
            // A part that follows: no pin left from one before it.
            None => run(&["set-option", "-p", "-u", "-t", &self.pane, "@atm-pin"]).map(drop),
        }
    }

    /// The part in this pane has ended: the pane (a shell it ran from, say) is an ordinary one again.
    pub fn unmark(&self) {
        for option in [
            "@atm-part",
            "@atm-pin",
            "@atm-pid",
            "@atm-quit",
            "@atm-insert",
            "@atm-notice",
        ] {
            let _ = run(&["set-option", "-p", "-u", "-t", &self.pane, option]);
        }
    }

    pub fn clear_talk_request(&self) -> Result<(), String> {
        run(&["set-option", "-p", "-u", "-t", &self.pane, "@atm-insert"]).map(drop)
    }

    /// Leaves `why` for the part in `pane` to say: the keyboard is there now, so that is where he looks.
    pub fn notify(&self, pane: &str, why: &str) -> Result<(), String> {
        run(&["set-option", "-p", "-t", pane, "@atm-notice", why]).map(drop)
    }

    pub fn clear_notice(&self) -> Result<(), String> {
        run(&["set-option", "-p", "-u", "-t", &self.pane, "@atm-notice"]).map(drop)
    }

    /// Blocks until the popup closes. False when its program didn't exit successfully.
    /// An explicit size in cells is clamped to the client; otherwise use the editor's size.
    pub fn popup(
        &self,
        title: &str,
        command: &str,
        cells: Option<(u16, u16)>,
    ) -> Result<bool, String> {
        let commands = run(&["list-commands"])?;
        let usage = commands
            .lines()
            .find(|line| line.starts_with("display-popup "))
            .ok_or("tmux has no popups")?;
        let (width, height) = match cells {
            Some((width, height)) => {
                let size = run(&[
                    "display-message",
                    "-p",
                    "-t",
                    &self.pane,
                    "#{client_width} #{client_height}",
                ])?;
                let mut dimensions = size.split_whitespace().map(str::parse::<u16>);
                let (Some(Ok(cols)), Some(Ok(rows))) = (dimensions.next(), dimensions.next())
                else {
                    return Err("no tmux client for popup".into());
                };
                (width.min(cols).to_string(), height.min(rows).to_string())
            }
            None => ("80%".into(), "80%".into()),
        };
        let mut args = vec![
            "display-popup",
            "-E",
            "-w",
            &width,
            "-h",
            &height,
            "-x",
            "C",
            "-y",
            "C",
        ];
        if usage.contains("[-t target-pane]") {
            args.extend(["-t", &self.pane]);
        }
        if usage.contains("[-S border-style]") {
            args.extend(["-S", "fg=brightblack"]);
        }
        if usage.contains("[-s style]")
            && run(&["show-options", "-gqv", "popup-style"])
                .is_ok_and(|style| !matches!(style.as_str(), "" | "default"))
        {
            args.extend(["-s", "fg=terminal,bg=terminal"]);
        }
        let title = popup_title(title);
        if usage.contains("[-T title]") {
            args.extend(["-T", &title]);
        }
        args.push(command);
        popup_result(output(&args)?)
    }

    pub fn panes(&self) -> Result<Vec<Pane>, String> {
        let text = run(&[
            "list-panes",
            "-t",
            &self.pane,
            "-F",
            "#{pane_id}\t#{@atm-part}\t#{@atm-pin}\t#{@atm-pid}\t#{@atm-pane}\t#{@atm-made}\t#{pane_pid}\t#{pane_dead}",
        ])?;
        Ok(parse_panes(&text, |pid| {
            Path::new("/proc").join(pid.to_string()).exists()
        }))
    }

    /// Splits `target` side by side; the new pane, `percent` of the width, runs `command`, on the left when
    /// `before`. Returns its id.
    pub fn split(
        &self,
        target: &str,
        percent: u8,
        before: bool,
        command: &str,
    ) -> Result<String, String> {
        self.split_sized(target, &format!("{percent}%"), before, command)
    }

    /// Like `split`, with an exact width in columns.
    pub fn split_columns(
        &self,
        target: &str,
        columns: u16,
        before: bool,
        command: &str,
    ) -> Result<String, String> {
        self.split_sized(target, &columns.to_string(), before, command)
    }

    fn split_sized(
        &self,
        target: &str,
        size: &str,
        before: bool,
        command: &str,
    ) -> Result<String, String> {
        let side = if before { "-hb" } else { "-h" };
        run(&[
            "split-window",
            side,
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            target,
            "-l",
            size,
            command,
        ])
        .and_then(made)
    }

    /// Splits `target` top and bottom; the new pane, below and `percent` of the height, runs `command`. Returns
    /// its id.
    pub fn split_below(&self, target: &str, percent: u8, command: &str) -> Result<String, String> {
        self.split_below_sized(target, &format!("{percent}%"), command)
    }

    /// Like `split_below`, with an exact height in rows.
    pub fn split_rows(&self, target: &str, rows: u16, command: &str) -> Result<String, String> {
        self.split_below_sized(target, &rows.to_string(), command)
    }

    fn split_below_sized(&self, target: &str, size: &str, command: &str) -> Result<String, String> {
        run(&[
            "split-window",
            "-v",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            target,
            "-l",
            size,
            command,
        ])
        .and_then(made)
    }

    /// Names a pane of his own that the client opened, so `=` does not open it again and checks can find it.
    pub fn mark_own(&self, pane: &str, name: &str) -> Result<(), String> {
        run(&["set-option", "-p", "-t", pane, "@atm-pane", name]).map(drop)
    }

    /// Closes a part's pane: kills it when atm made it, else asks the part in it to end and leaves the pane
    /// (a shell the part was started from, say) to its owner.
    pub fn close(&self, pane: &str) -> Result<(), String> {
        let marks = run(&[
            "display-message",
            "-p",
            "-t",
            pane,
            "#{@atm-made}\t#{pane_pid}",
        ])?;
        let (mark, pid) = marks.split_once('\t').unwrap_or_default();
        if atm_made(mark, pid) {
            run(&["kill-pane", "-t", pane]).map(drop)
        } else {
            Self::request_quit(pane)
        }
    }

    fn request_quit(pane: &str) -> Result<(), String> {
        run(&["set-option", "-p", "-t", pane, "@atm-quit", "1"]).map(drop)
    }

    /// Ask the other parts to exit normally, so they can clean up like the initiating part does.
    pub fn quit_chat_peers(&self) -> Result<(), String> {
        chat_peers(&self.panes()?, &self.pane).try_for_each(Self::request_quit)
    }

    pub fn select(&self, pane: &str) -> Result<(), String> {
        run(&["select-pane", "-t", pane]).map(drop)
    }

    pub fn set_insert(&self, pane: &str) -> Result<(), String> {
        run(&["set-option", "-p", "-t", pane, "@atm-insert", "1"]).map(drop)
    }

    /// Queue with selection so a failed select leaves no quick-chat request, and a successful one puts the
    /// request in place before the receiving pane can poll for it.
    pub fn select_quick_talk(&self, pane: &str) -> Result<(), String> {
        run(&[
            "select-pane",
            "-t",
            pane,
            ";",
            "set-option",
            "-p",
            "-t",
            pane,
            "@atm-insert",
            "quick",
        ])
        .map(drop)
    }

    /// A layout action needs the real pane sizes, not the temporary size of a zoomed pane.
    pub fn unzoom(&self) -> Result<(), String> {
        let zoomed = run(&[
            "display-message",
            "-p",
            "-t",
            &self.pane,
            "#{window_zoomed_flag}",
        ])?;
        if zoomed == "1" {
            run(&["resize-pane", "-Z", "-t", &self.pane])?;
        }
        Ok(())
    }

    pub fn rect(&self, pane: &str) -> Result<Rect, String> {
        let text = run(&[
            "display-message",
            "-p",
            "-t",
            pane,
            "#{pane_left} #{pane_top} #{pane_width} #{pane_height}",
        ])?;
        let mut fields = text.split_whitespace().map(str::parse);
        match (fields.next(), fields.next(), fields.next(), fields.next()) {
            (Some(Ok(left)), Some(Ok(top)), Some(Ok(width)), Some(Ok(height))) => Ok(Rect {
                left,
                top,
                width,
                height,
            }),
            _ => Err(format!("tmux gave no rectangle for pane {pane}")),
        }
    }

    pub fn resize_width(&self, pane: &str, columns: u16) -> Result<(), String> {
        run(&["resize-pane", "-t", pane, "-x", &columns.to_string()]).map(drop)
    }

    pub fn resize_height(&self, pane: &str, rows: u16) -> Result<(), String> {
        run(&["resize-pane", "-t", pane, "-y", &rows.to_string()]).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmux_refuses_to_run_without_a_private_test_server() {
        let t = Tmux { pane: "%0".into() };
        assert_eq!(
            t.panes(),
            Err("no private tmux server set for this test".into())
        );
    }

    fn pane(id: &str, part: &str, pin: &str) -> Pane {
        Pane {
            id: id.into(),
            part: part.into(),
            pin: pin.into(),
            own: String::new(),
        }
    }

    /// The panes of his own in `named` that `=` would open, in the order named.
    fn not_open<'a>(named: &'a [String], panes: &[Pane]) -> Vec<&'a str> {
        named
            .iter()
            .filter(|name| open_for(panes, name).is_none())
            .map(String::as_str)
            .collect()
    }

    #[test]
    fn a_named_pane_is_opened_unless_the_window_has_it() {
        let named = ["files".to_owned(), "diff".to_owned()];
        // %1 is a part; %2 was opened for `diff` (a pane of his own marks no part, so no process of a part) and
        // still runs what atm started in it, process 77; %3 is his shell.
        let panes = parse_panes(
            "%1\ttrace\t\t100\t\t60\t60\t0\n%2\t\t\t\tdiff\t77\t77\t0\n%3\t\t\t\t\t\t90\t0\n",
            |_| true,
        );
        assert_eq!(panes[1].own, "diff");
        assert_eq!(not_open(&named, &panes), ["files"]);
        assert_eq!(
            not_open(&named, &panes[..1]),
            ["files", "diff"],
            "closed: again"
        );
        let both = parse_panes(
            "%2\t\t\t\tdiff\t77\t77\t0\n%4\t\t\t\tfiles\t78\t78\t0\n",
            |_| true,
        );
        assert!(not_open(&named, &both).is_empty(), "open: not twice");
        assert_eq!(open_for(&both, "files"), Some("%4"));
        assert!(not_open(&[], &panes).is_empty());
    }

    #[test]
    fn a_mark_on_a_dead_or_respawned_pane_is_not_an_open_pane() {
        let named = ["diff".to_owned()];
        let open = |line: &str| not_open(&named, &parse_panes(line, |_| true)).is_empty();
        // id, part, pin, the part's process, the pane of his own, what atm started, what runs now, dead
        assert!(open("%2\t\t\t\tdiff\t77\t77\t0"));
        // Its program ended and tmux kept the pane (remain-on-exit): with no process, as tmux 3.8 lists it,
        // or with the old one.
        assert!(!open("%2\t\t\t\tdiff\t77\t\t1"), "dead");
        assert!(!open("%2\t\t\t\tdiff\t77\t77\t1"), "dead");
        // Respawned: another process runs there now, whatever it is.
        assert!(!open("%2\t\t\t\tdiff\t77\t81\t0"), "respawned");
        // A mark with nothing to say atm started what runs there counts for nothing.
        assert!(!open("%2\t\t\t\tdiff\t\t77\t0"));
        assert!(!open("%2\t\t\t\tdiff"));
        // The part's own marks are read as before.
        let panes = parse_panes("%1\ttrace\tchief\t100\tdiff\t77\t81\t0", |_| true);
        assert_eq!(panes, [pane("%1", "trace", "chief")]);
    }

    #[test]
    fn popup_titles_escape_every_format_marker() {
        for (literal, format) in [
            ("#(", "##("),
            ("#{", "##{"),
            ("#[", "##["),
            ("#", "##"),
            ("##", "####"),
            ("x#y %H:%M", "x##y %H:%M"),
        ] {
            assert_eq!(
                popup_title(literal),
                format!("#[fg=terminal,bold] {format} #[default]")
            );
        }
    }

    #[test]
    fn popup_exit_distinguishes_editor_cancellation_from_a_tmux_error() {
        use std::os::unix::process::ExitStatusExt;

        let result = |status, stderr: &str| {
            popup_result(Output {
                status: std::process::ExitStatus::from_raw(status),
                stdout: Vec::new(),
                stderr: stderr.as_bytes().to_vec(),
            })
        };
        assert_eq!(result(0, ""), Ok(true));
        assert_eq!(result(1 << 8, ""), Ok(false));
        assert_eq!(result(libc::SIGTERM, ""), Ok(false));
        assert_eq!(
            result(1 << 8, "no current client\n"),
            Err("tmux display-popup: no current client".into())
        );
    }

    #[test]
    fn a_pane_is_shown_in_the_window_on_screen_unless_another_is_zoomed() {
        let shown = |text: &str| parse_poll(text).map(|p| p.shown);
        // focus, window active, clients attached, insert, zoomed, this pane active, quit
        assert_eq!(shown("chief\t1\t1\t\t0\t0"), Some(true));
        assert_eq!(shown("chief\t1\t1\t\t1\t1"), Some(true), "this pane zoomed");
        assert_eq!(shown("chief\t1\t1\t\t1\t0"), Some(false), "another zoomed");
        assert_eq!(shown("chief\t0\t1\t\t0\t0"), Some(false));
        assert_eq!(shown("chief\t1\t0\t\t0\t0"), Some(false));
    }

    #[test]
    fn a_part_reads_an_ask_to_end() {
        let quit = |text: &str| parse_poll(text).map(|p| p.quit);
        assert_eq!(quit("chief\t1\t1\t\t0\t0\t1"), Some(true));
        assert_eq!(quit("chief\t1\t1\t\t0\t0\t"), Some(false));
        assert_eq!(quit("chief\t1\t1\t\t0\t0"), Some(false));
    }

    #[test]
    fn a_part_reads_what_a_layout_left_for_it_to_say() {
        let notice = |text: &str| parse_poll(text).and_then(|p| p.notice);
        let why = "config.toml: [chat] panes: no atm-chat-files on PATH";
        assert_eq!(
            notice(&format!("chief\t1\t1\t\t0\t1\t\t{why}")).as_deref(),
            Some(why)
        );
        // It is the last field, so a tab in the reason does not cut it.
        assert_eq!(
            notice("chief\t1\t1\t\t0\t1\t\ta\tb").as_deref(),
            Some("a\tb")
        );
        assert_eq!(notice("chief\t1\t1\t\t0\t1\t\t"), None);
        assert_eq!(notice("chief\t1\t1\t\t0\t1\t"), None);
        // Nothing else is read differently for it.
        let poll = parse_poll(&format!("chief\t1\t1\t1\t0\t1\t1\t{why}")).unwrap();
        assert_eq!(poll.focus.as_deref(), Some("chief"));
        assert!(poll.shown && poll.quit);
        assert_eq!(poll.talk, Some(TalkRequest::Insert));
        let quick = parse_poll("chief\t1\t1\tquick\t0\t1").unwrap();
        assert_eq!(quick.talk, Some(TalkRequest::Quick));
    }

    #[test]
    fn split_output_that_is_not_a_pane_id_is_never_targeted() {
        for printed in ["", "1", "%", "%1 x", "%1\n%2", "%１"] {
            let mut marked = false;
            let mut closed = false;
            let result = marked_split(
                printed.into(),
                |_| {
                    marked = true;
                    Err("mark failed".into())
                },
                |_| {
                    closed = true;
                    Ok(())
                },
            );
            assert_eq!(
                (result, marked, closed),
                (
                    Err(format!(
                        "tmux split-window returned an invalid pane id: {printed:?}"
                    )),
                    false,
                    false,
                ),
                "printed {printed:?}"
            );
        }
    }

    #[test]
    fn a_pane_that_cannot_be_marked_is_closed_again() {
        // Unmarked it would stay open and unseen, and the next = would open a second one.
        let closed = std::cell::RefCell::new(Vec::new());
        let close = |pane: &str| {
            closed.borrow_mut().push(pane.to_owned());
            Ok(())
        };
        let why = "tmux set-option: no such pane: %12";
        assert_eq!(
            marked("%12".into(), |_| Err(why.into()), close),
            Err(why.into()),
            "the footer says why it was not opened"
        );
        assert_eq!(*closed.borrow(), ["%12"]);
        // The reason stays the mark's when the pane cannot be closed either (it has gone, say).
        let gone = |_: &str| Err("tmux display-message: can't find pane: %12".to_owned());
        assert_eq!(
            marked("%12".into(), |_| Err(why.into()), gone),
            Err(why.into())
        );
        // A pane that takes its mark stays.
        closed.borrow_mut().clear();
        assert_eq!(marked("%13".into(), |_| Ok(()), close), Ok("%13".into()));
        assert!(closed.borrow().is_empty());
    }

    #[test]
    fn only_a_pane_still_running_what_atm_started_in_it_is_killed() {
        assert!(atm_made("4242", "4242"));
        assert!(!atm_made("4242", "5151"), "respawned since");
        assert!(!atm_made("", "4242"), "started by hand");
        assert!(!atm_made("", ""));
    }

    #[test]
    fn a_part_that_has_ended_leaves_an_ordinary_pane() {
        // %1 runs a part; %2's part ended and left its shell; %3 was tagged by something that recorded no
        // process; %4 is no part.
        let text = "%1\ttrace\t\t100\n%2\ttrace\treviewer\t200\n%3\ttalk\t\t\n%4\t\t\t\n";
        assert_eq!(
            parse_panes(text, |pid| pid == 100),
            [
                pane("%1", "trace", ""),
                pane("%2", "", ""),
                pane("%3", "", ""),
                pane("%4", "", "")
            ]
        );
    }

    #[test]
    fn quit_chat_targets_only_other_running_builtin_parts() {
        let panes = parse_panes(
            "%1\tagents\t\t101\n%2\ttalk\t\t102\n%3\ttrace\t\t103\n%4\ttalk\tpinned\t104\n%5\t\t\t\n%6\ttrace\t\t106\n%7\tcustom\t\t107\n%8\tprofile\t\t108\n",
            |pid| pid != 106,
        );
        assert_eq!(
            chat_peers(&panes, "%2").collect::<Vec<_>>(),
            ["%1", "%3", "%4", "%8"]
        );
    }

    #[test]
    fn classify_finds_the_default_parts_and_the_rest() {
        let panes = [
            pane("%1", "agents", ""),
            pane("%2", "talk", ""),
            pane("%3", "talk", "chief"),
            pane("%4", "", ""),
            pane("%5", "trace", ""),
            pane("%6", "talk", ""),
            pane("%7", "profile", ""),
        ];
        assert_eq!(
            classify(&panes, "%1"),
            Layout {
                agents: Some("%1".into()),
                talk: Some("%2".into()),
                trace: Some("%5".into()),
                profile: Some("%7".into()),
                extra: vec!["%3".into(), "%6".into()],
            }
        );
        // The asking pane keeps its role over an earlier one.
        let l = classify(&panes, "%6");
        assert_eq!(l.talk.as_deref(), Some("%6"));
        assert!(l.extra.contains(&"%2".to_owned()));
        assert!(
            !l.extra.contains(&"%4".to_owned()),
            "his own panes are left alone"
        );
    }

    #[test]
    fn commands_are_quoted_for_the_shell() {
        assert_eq!(quote("talk"), "talk");
        assert_eq!(quote("/a b/atm"), "'/a b/atm'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote(""), "''");
        let mut launch = Launch {
            exe: "/x/target/debug/atm".into(),
            atm_core_home: Some("/tmp/a b".into()),
            home: Some("/home/user".into()),
            xdg_config_home: None,
            path: None,
        };
        // The live ATM's socket is removed and the explicit state folder is passed to the new pane.
        assert_eq!(
            launch.command(&["chat", "talk", "reviewer"]),
            "env -u ATM_SOCKET -u XDG_CONFIG_HOME 'ATM_CORE_HOME=/tmp/a b' HOME=/home/user /x/target/debug/atm chat talk reviewer"
        );
        // The part's PATH is restated, so a pane's bare `atm` is the one the part would find.
        launch.path = Some("/demo/bin:/usr/bin".into());
        assert_eq!(
            launch.program(Path::new("/demo/bin/atm-chat-diff"), &[]),
            "env -u ATM_SOCKET -u XDG_CONFIG_HOME 'ATM_CORE_HOME=/tmp/a b' HOME=/home/user PATH=/demo/bin:/usr/bin /demo/bin/atm-chat-diff"
        );
        // For a default state folder, don't set an override that would hide the XDG config.
        launch.atm_core_home = None;
        launch.xdg_config_home = Some("/x/config folder".into());
        assert_eq!(
            launch.command(&["chat", "talk", "reviewer"]),
            "env -u ATM_SOCKET -u ATM_CORE_HOME HOME=/home/user 'XDG_CONFIG_HOME=/x/config folder' PATH=/demo/bin:/usr/bin /x/target/debug/atm chat talk reviewer"
        );
    }
}
