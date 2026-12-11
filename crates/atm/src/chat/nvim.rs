//! The input box's editing engine: a hidden nvim. The chat passes it the keys that are the box's and copies back the
//! draft's text, the cursor and Vim's mode; the chat still draws the box. Where no nvim can be started the box is
//! plain.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

/// How long nvim has to answer before the box starts another.
const WAIT: Duration = Duration::from_millis(500);
const MINIMUM: (u32, u32) = (0, 10);
// A draft may be larger than a sendable message, but don't buffer an unlimited response from the child.
const MAX_FRAME: usize = 8 * 1024 * 1024;

/// Given to nvim once, with the channel to tell the box on. The two rules of the box's boundary are nvim's own, in
/// its normal mode alone, so `dk`, `fk` and `rk` on the first line stay Vim's and Esc after `d` or `v` only cancels.
/// The rest switches off what the box cannot show: other windows, Vim's command line, leaving nvim.
const SETUP: &str = r#"
local chan = ...
vim.o.modeline = false
vim.bo.buftype = 'nofile'
vim.bo.swapfile = false
local function tell(what) vim.rpcnotify(chan, 'box', what) end
for _, key in ipairs({'k', '<Up>'}) do
  vim.keymap.set('n', key, function()
    if vim.v.count == 0 and vim.fn.line('.') == 1 then tell('up') return '' end
    return 'k'
  end, {expr = true})
end
vim.keymap.set('n', '<Esc>', function() if vim.v.count == 0 then tell('leave') end end)
for _, keys in ipairs({'ZZ', 'ZQ', 'K', 'gQ', '<C-w>', '<C-z>', '<C-^>', '<C-]>', 'gf', 'gF', 'gx', '!'}) do
  vim.keymap.set({'n', 'x'}, keys, '<Nop>')
end
for _, keys in ipairs({':', '/', '?'}) do vim.keymap.set({'n', 'x', 'o'}, keys, '<Nop>') end
vim.api.nvim_create_autocmd('CmdwinEnter', {callback = function()
  vim.schedule(function() vim.cmd('quit') end)
end})
"#;

/// The draft as nvim holds it: its lines, the cursor, the mode, where a selection started. False when nvim is no
/// longer on the draft in its one window.
const STATE: &str = r#"
if #vim.api.nvim_list_wins() ~= 1 or vim.api.nvim_get_current_buf() ~= 1 or vim.fn.getcmdwintype() ~= '' then
  return false
end
local from = vim.fn.getpos('v')
return {vim.api.nvim_buf_get_lines(0, 0, -1, false), vim.api.nvim_win_get_cursor(0),
        vim.api.nvim_get_mode().mode, {from[2], from[3]}}
"#;

/// Makes nvim hold the given lines, with nothing to undo back to, the cursor at their end.
const SET: &str = r#"
local lines = ...
local levels = vim.bo.undolevels
vim.bo.undolevels = -1
vim.api.nvim_buf_set_lines(0, 0, -1, false, lines)
vim.bo.undolevels = levels
vim.api.nvim_win_set_cursor(0, {#lines, #lines[#lines]})
"#;

/// A value of nvim's RPC (msgpack), as far as the box needs it.
#[derive(Clone, Debug, PartialEq)]
enum Val {
    Nil,
    Bool(bool),
    Int(i64),
    Str(String),
    Arr(Vec<Val>),
    Map(Vec<(Val, Val)>),
    /// Bytes, a float, one of nvim's own handles: read past, never used.
    Other,
}

impl Val {
    fn text(text: &str) -> Val {
        Val::Str(text.to_owned())
    }

    fn get(&self, key: &str) -> Option<&Val> {
        match self {
            Val::Map(pairs) => pairs
                .iter()
                .find(|(k, _)| k.str() == Some(key))
                .map(|(_, v)| v),
            _ => None,
        }
    }

    fn str(&self) -> Option<&str> {
        match self {
            Val::Str(s) => Some(s),
            _ => None,
        }
    }

    fn int(&self) -> Option<i64> {
        match self {
            Val::Int(n) => Some(*n),
            _ => None,
        }
    }

    /// Two numbers, as nvim gives a position.
    fn pair(&self) -> Option<(usize, usize)> {
        match self {
            Val::Arr(a) => Some((a.first()?.int()? as usize, a.get(1)?.int()? as usize)),
            _ => None,
        }
    }
}

fn encode(v: &Val, out: &mut Vec<u8>) {
    let len = |n: usize| (n as u32).to_be_bytes();
    match v {
        Val::Nil | Val::Other => out.push(0xc0),
        Val::Bool(b) => out.push(if *b { 0xc3 } else { 0xc2 }),
        Val::Int(n) => match *n {
            0..=127 => out.push(*n as u8),
            -32..=-1 => out.push(*n as i8 as u8),
            128..=0xffff_ffff => {
                out.push(0xce);
                out.extend((*n as u32).to_be_bytes());
            }
            _ => {
                out.push(0xd3);
                out.extend(n.to_be_bytes());
            }
        },
        Val::Str(s) => {
            match s.len() {
                n @ 0..=31 => out.push(0xa0 | n as u8),
                n => {
                    out.push(0xdb);
                    out.extend(len(n));
                }
            }
            out.extend(s.as_bytes());
        }
        Val::Arr(a) => {
            match a.len() {
                n @ 0..=15 => out.push(0x90 | n as u8),
                n => {
                    out.push(0xdd);
                    out.extend(len(n));
                }
            }
            a.iter().for_each(|x| encode(x, out));
        }
        Val::Map(m) => {
            out.push(0xdf);
            out.extend(len(m.len()));
            for (k, v) in m {
                encode(k, out);
                encode(v, out);
            }
        }
    }
}

/// The first value in `bytes` and how many of them it took; `None` while it is not all there.
fn decode(bytes: &[u8]) -> Option<(Val, usize)> {
    let mut cur = Cur { bytes, at: 0 };
    let val = cur.val(0)?;
    Some((val, cur.at))
}

struct Cur<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Cur<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let taken = self.bytes.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(taken)
    }

    fn uint(&mut self, n: usize) -> Option<u64> {
        Some(self.take(n)?.iter().fold(0, |v, b| v << 8 | u64::from(*b)))
    }

    fn many(&mut self, n: usize, depth: usize) -> Option<Vec<Val>> {
        if n > self.bytes.len() - self.at {
            return None;
        }
        (0..n).map(|_| self.val(depth)).collect()
    }

    fn val(&mut self, depth: usize) -> Option<Val> {
        if depth >= 32 {
            return None;
        }
        let t = self.uint(1)? as u8;
        Some(match t {
            0x00..=0x7f => Val::Int(i64::from(t)),
            0xe0..=0xff => Val::Int(i64::from(t as i8)),
            0x80..=0x8f | 0xde | 0xdf => {
                let n = match t {
                    0xde => self.uint(2)?,
                    0xdf => self.uint(4)?,
                    _ => u64::from(t & 15),
                };
                let mut pairs = Vec::new();
                for _ in 0..n {
                    pairs.push((self.val(depth + 1)?, self.val(depth + 1)?));
                }
                Val::Map(pairs)
            }
            0x90..=0x9f => Val::Arr(self.many(usize::from(t & 15), depth + 1)?),
            0xdc..=0xdd => {
                let n = self.uint(if t == 0xdc { 2 } else { 4 })? as usize;
                Val::Arr(self.many(n, depth + 1)?)
            }
            0xa0..=0xbf | 0xd9..=0xdb => {
                let n = match t {
                    0xd9..=0xdb => self.uint(1 << (t - 0xd9))?,
                    _ => u64::from(t & 31),
                };
                Val::Str(String::from_utf8_lossy(self.take(n as usize)?).into_owned())
            }
            0xc0 => Val::Nil,
            0xc2 => Val::Bool(false),
            0xc3 => Val::Bool(true),
            0xcc..=0xcf => Val::Int(self.uint(1 << (t - 0xcc))? as i64),
            0xd0..=0xd3 => {
                let n = 1usize << (t - 0xd0);
                let shift = 64 - 8 * n as u32;
                Val::Int(((self.uint(n)? << shift) as i64) >> shift)
            }
            // What the box never uses: bytes, floats, nvim's handles.
            0xc4..=0xc6 => {
                let n = self.uint(1 << (t - 0xc4))?;
                self.take(n as usize)?;
                Val::Other
            }
            0xc7..=0xc9 => {
                let n = self.uint(1 << (t - 0xc7))?;
                self.take(n as usize + 1)?;
                Val::Other
            }
            0xca => {
                self.take(4)?;
                Val::Other
            }
            0xcb => {
                self.take(8)?;
                Val::Other
            }
            0xd4..=0xd8 => {
                self.take(1 + (1 << (t - 0xd4)))?;
                Val::Other
            }
            0xc1 => Val::Other,
        })
    }
}

/// A hidden nvim and the channel to it.
struct Vim {
    child: Child,
    writes: SyncSender<Vec<u8>>,
    rx: Receiver<Val>,
    id: i64,
    /// What nvim told the box and the box has not yet taken: `up`, `leave`.
    told: Vec<String>,
}

impl Vim {
    /// No configuration, no plugins, no files of its own.
    fn start(mut command: Command) -> Result<Vim, String> {
        // The chat uses stdio RPC, not nvim's listening socket. Close it at startup so it cannot
        // be left behind when the hidden process is killed.
        let mut child = command
            .args([
                "--embed",
                "--headless",
                "-u",
                "NONE",
                "-i",
                "NONE",
                "-n",
                "--cmd",
                "call serverstop(v:servername)",
            ])
            .env("NVIM_LOG_FILE", "/dev/null")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start nvim: {e}"))?;
        let (mut stdin, mut stdout) = match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => (stdin, stdout),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("cannot talk to nvim".to_owned());
            }
        };
        let (writes, pending) = mpsc::sync_channel::<Vec<u8>>(1);
        // Neither reading nor writing a draft can block the UI on a stalled child process.
        std::thread::spawn(move || {
            while let Ok(bytes) = pending.recv() {
                if stdin.write_all(&bytes).is_err() {
                    break;
                }
            }
        });
        let (tx, rx) = mpsc::sync_channel(16);
        std::thread::spawn(move || {
            let mut held = Vec::new();
            let mut chunk = [0u8; 8192];
            while let Ok(n @ 1..) = stdout.read(&mut chunk) {
                let Some(bytes) = chunk.get(..n) else { return };
                held.extend_from_slice(bytes);
                let mut remaining = held.as_slice();
                while let Some((val, used)) = decode(remaining) {
                    let Some(rest) = remaining.get(used..) else {
                        return;
                    };
                    remaining = rest;
                    if tx.send(val).is_err() {
                        return;
                    }
                }
                let consumed = held.len() - remaining.len();
                held.drain(..consumed);
                if held.len() > MAX_FRAME {
                    return;
                }
            }
        });
        let mut vim = Vim {
            child,
            writes,
            rx,
            id: 0,
            told: Vec::new(),
        };
        let info = vim.call("nvim_get_chan_info", vec![Val::Int(0)])?;
        let chan = info
            .get("id")
            .and_then(Val::int)
            .ok_or("nvim did not report its RPC channel")?;
        vim.lua(SETUP, vec![Val::Int(chan)])?;
        Ok(vim)
    }

    /// One request and its answer. What nvim tells the box meanwhile is kept in `told`.
    fn call(&mut self, method: &str, params: Vec<Val>) -> Result<Val, String> {
        self.id += 1;
        let mut out = Vec::new();
        let request = Val::Arr(vec![
            Val::Int(0),
            Val::Int(self.id),
            Val::text(method),
            Val::Arr(params),
        ]);
        encode(&request, &mut out);
        self.writes
            .try_send(out)
            .map_err(|e| format!("cannot write to nvim: {e}"))?;
        let deadline = Instant::now() + WAIT;
        loop {
            let timeout = || "nvim did not answer".to_owned();
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(timeout)?;
            let msg = self.rx.recv_timeout(remaining).map_err(|_| timeout())?;
            let Val::Arr(msg) = msg else { continue };
            match msg.as_slice() {
                [Val::Int(2), Val::Str(event), Val::Arr(args)] if event == "box" => {
                    if let Some(Val::Str(what)) = args.first() {
                        self.told.push(what.clone());
                    }
                }
                [Val::Int(1), Val::Int(id), err, result] if *id == self.id => {
                    return match err {
                        Val::Nil => Ok(result.clone()),
                        err => Err(format!("nvim reported an error: {err:?}")),
                    };
                }
                _ => {}
            }
        }
    }

    fn lua(&mut self, code: &str, args: Vec<Val>) -> Result<Val, String> {
        self.call("nvim_exec_lua", vec![Val::text(code), Val::Arr(args)])
    }

    fn input(&mut self, keys: &str) -> Result<(), String> {
        self.call("nvim_input", vec![Val::text(keys)]).map(|_| ())
    }
}

impl Drop for Vim {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn parse_version(output: &str) -> Option<(&str, (u32, u32))> {
    let mut words = output.lines().next()?.split_whitespace();
    if words.next()? != "NVIM" {
        return None;
    }
    let version = words.next()?.strip_prefix('v')?;
    let mut numbers = version.split('.');
    let release = (numbers.next()?.parse().ok()?, numbers.next()?.parse().ok()?);
    Some((version, release))
}

fn minimum_version() -> String {
    format!("{}.{}", MINIMUM.0, MINIMUM.1)
}

enum Version {
    Missing,
    Old(String),
    Try,
}

fn version(mut command: Command) -> Version {
    match command.arg("--version").stderr(Stdio::null()).output() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Version::Missing,
        Ok(out) => match parse_version(&String::from_utf8_lossy(&out.stdout)) {
            Some((name, release)) if release < MINIMUM => Version::Old(name.to_owned()),
            _ => Version::Try,
        },
        Err(_) => Version::Try,
    }
}

/// The box's editor: the hidden nvim, and the copy of what it holds that the box is drawn from.
#[derive(Default)]
pub struct Editor {
    tried: bool,
    /// Why the box went plain, until Talk shows it once.
    note: Option<String>,
    /// Vim's keys are on: an nvim was started. Off, the box is plain.
    pub on: bool,
    vim: Option<Vim>,
    /// The text nvim holds, as last read or set.
    held: Option<String>,
    /// The cursor: the draft's line, and the byte in it.
    pub at: (usize, usize),
    /// Where a selection started.
    from: (usize, usize),
    /// Vim's mode, as nvim names it: `n`, `i`, `v`, `no`...
    pub mode: String,
    /// nvim waits for a second key (after `f`, `r`, a count): it answers nothing but its mode until it comes.
    pub waiting: bool,
    // Inject the executable in tests without changing the process-wide PATH.
    #[cfg(test)]
    program: Option<std::path::PathBuf>,
}

impl std::fmt::Debug for Editor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Editor(on: {}, mode: {:?})", self.on, self.mode)
    }
}

impl Editor {
    /// Start the hidden nvim only when entering the box. Where it cannot start, keep the plain box.
    pub fn activate(&mut self) -> bool {
        if !self.tried {
            self.tried = true;
            match version(self.command()) {
                Version::Missing => (),
                Version::Old(name) => self.use_plain(format!(
                    "nvim {name} is too old for Vim keys ({} or newer)",
                    minimum_version()
                )),
                Version::Try => self.start(),
            }
        }
        self.on
    }

    fn command(&self) -> Command {
        #[cfg(test)]
        if let Some(program) = &self.program {
            return Command::new(program);
        }
        Command::new("nvim")
    }

    fn start(&mut self) {
        match Vim::start(self.command()) {
            Ok(vim) => {
                self.vim = Some(vim);
                self.on = true;
            }
            Err(why) => self.use_plain(why),
        }
    }

    fn use_plain(&mut self, why: String) {
        self.on = false;
        self.note = Some(format!("{why}; this is the plain box"));
    }

    pub fn take_note(&mut self) -> Option<String> {
        self.note.take()
    }

    #[cfg(test)]
    pub fn with_program(program: std::path::PathBuf) -> Self {
        Self {
            program: Some(program),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn plain() -> Self {
        Self {
            tried: true,
            ..Self::default()
        }
    }

    /// After a send or agent switch, even identical text belongs to a new draft and must not share undo history.
    pub fn forget_draft(&mut self) {
        self.held = None;
        if self.on && !self.writing() {
            // A selection or operator can't carry over to a different buffer snapshot.
            self.mode = "n".to_owned();
        }
        if self.waiting {
            // A pending Vim key must not consume the reset or the next draft's first key.
            self.vim = None;
            self.waiting = false;
        }
    }

    /// Keys typed are text: Vim's insert or replace mode.
    pub fn writing(&self) -> bool {
        self.mode.starts_with(['i', 'R'])
    }

    /// On Vim's keys with nothing begun: the chat's own `:`, `/` and `?` are safe to take.
    pub fn idle(&self) -> bool {
        self.on && self.mode == "n" && !self.waiting
    }

    /// The copy is of this text: its cursor and selection are to be believed.
    pub fn holds(&self, text: &str) -> bool {
        self.on && self.held.as_deref() == Some(text)
    }

    /// Whether the byte at `byte` of the draft's line `line` is in Vim's selection.
    pub fn selected(&self, line: usize, byte: usize) -> bool {
        let (a, b) = (self.from.min(self.at), self.from.max(self.at));
        match self.mode.chars().next() {
            Some('v') => (a..=b).contains(&(line, byte)),
            Some('V') => (a.0..=b.0).contains(&line),
            Some('\u{16}') => {
                let cols = self.from.1.min(self.at.1)..=self.from.1.max(self.at.1);
                (a.0..=b.0).contains(&line) && cols.contains(&byte)
            }
            _ => false,
        }
    }

    /// Types `keys` (as nvim names them) into the draft `text`, which is brought up to what nvim then holds.
    /// Returns what nvim told the box (`up`, `leave`); `None` where there is no nvim, and the box is plain.
    pub fn keys(&mut self, text: &mut String, keys: &str) -> Option<Vec<String>> {
        self.act(text, |vim| vim.input(keys))
    }

    /// Replace the ASCII shortcode before the current cursor as one ordinary undoable edit.
    pub(super) fn complete(&mut self, text: &mut String, erase: usize, glyph: &str) {
        let replacing = self.mode.starts_with('R');
        let mut keys = "<C-g>u".to_owned();
        if replacing {
            // Insert the glyph without consuming the first character after the shortcode.
            keys.push_str("<Insert>");
        }
        keys.push_str(&"<BS>".repeat(erase));
        keys.push_str(&glyph.replace('<', "<lt>"));
        if replacing {
            keys.push_str("<Insert>");
        }
        // A restarted Vim puts the cursor at the end. Never retry position-dependent backspaces there.
        if self.attempt(text, &|vim| vim.input(&keys)).is_err() {
            self.vim = None;
            self.forget_draft();
        }
    }

    /// Text pasted in one go goes in as text, whatever it holds. False where there is no nvim.
    pub fn paste(&mut self, text: &mut String, pasted: &str) -> bool {
        let params = || vec![Val::text(pasted), Val::Bool(false), Val::Int(-1)];
        self.act(text, |vim| vim.call("nvim_paste", params()).map(|_| ()))
            .is_some()
    }

    /// The keys now go to the box: writing, or on Vim's keys.
    pub fn enter(&mut self, text: &mut String, writing: bool) {
        if self.keys(text, "").is_none() {
            return;
        }
        let keys = match (writing, self.writing()) {
            (true, false) => {
                // `a` puts the cursor back where Esc took it from; anywhere else, `i` writes at the cursor.
                let line = text.split('\n').nth(self.at.0).unwrap_or("");
                let last = line.char_indices().next_back().map_or(0, |(i, _)| i);
                if self.at.1 >= last {
                    "<C-\\><C-n>a"
                } else {
                    "<C-\\><C-n>i"
                }
            }
            (false, true) => "<C-\\><C-n>",
            _ => return,
        };
        self.keys(text, keys);
    }

    /// Makes nvim hold `text`, does `act`, and reads back what nvim then holds. If nvim has gone, or is somewhere
    /// the box cannot show, another takes its place with the text kept, and `act` is done there.
    fn act(
        &mut self,
        text: &mut String,
        act: impl Fn(&mut Vim) -> Result<(), String>,
    ) -> Option<Vec<String>> {
        if !self.on {
            return None;
        }
        for _ in 0..2 {
            if self.vim.is_none() {
                self.start();
                if !self.on {
                    return None;
                }
                self.held = None;
            }
            match self.attempt(text, &act) {
                Ok(told) => return Some(told),
                Err(_) => self.vim = None,
            }
        }
        // The key is dropped; the draft is as it was.
        Some(Vec::new())
    }

    fn attempt(
        &mut self,
        text: &mut String,
        act: &impl Fn(&mut Vim) -> Result<(), String>,
    ) -> Result<Vec<String>, String> {
        if !self.holds(text) {
            self.set(text)?;
        }
        let vim = self.vim.as_mut().ok_or("no nvim")?;
        act(vim)?;
        self.read()?;
        if let (false, Some(held)) = (self.waiting, &self.held) {
            text.clone_from(held);
        }
        Ok(self
            .vim
            .as_mut()
            .map(|vim| std::mem::take(&mut vim.told))
            .unwrap_or_default())
    }

    /// nvim takes the chat's text: after a send, for another agent's draft, in an nvim just started. It stays in
    /// the mode the box was in, so what is typed next is not read as Vim's commands.
    fn set(&mut self, text: &str) -> Result<(), String> {
        let writing = self.writing();
        let vim = self.vim.as_mut().ok_or("no nvim")?;
        let lines = text.split('\n').map(Val::text).collect();
        vim.input("<C-\\><C-n>")?;
        vim.lua(SET, vec![Val::Arr(lines)])?;
        if writing {
            vim.input("a")?;
        }
        self.read()
    }

    /// Reads nvim's mode, and unless it waits for a second key, the draft. The mode is asked first: it is the one
    /// question nvim answers while it waits.
    fn read(&mut self) -> Result<(), String> {
        let vim = self.vim.as_mut().ok_or("no nvim")?;
        let mut mode = vim.call("nvim_get_mode", Vec::new())?;
        let name = |mode: &Val| mode.get("mode").and_then(Val::str).unwrap_or("").to_owned();
        // Vim's command line, or a prompt of its own: the box cannot show them, so out of them.
        if name(&mode).starts_with(['c', 'r', '!', 't']) {
            vim.input("<C-\\><C-n>")?;
            mode = vim.call("nvim_get_mode", Vec::new())?;
        }
        self.mode = name(&mode);
        self.waiting = mode.get("blocking") == Some(&Val::Bool(true));
        if self.waiting {
            return Ok(());
        }
        let state = vim.lua(STATE, Vec::new())?;
        let strayed = || "nvim left the draft".to_owned();
        let Val::Arr(state) = state else {
            return Err(strayed());
        };
        let [Val::Arr(lines), cursor, Val::Str(mode), from] = state.as_slice() else {
            return Err(strayed());
        };
        let lines: Vec<&str> = lines.iter().filter_map(Val::str).collect();
        let (row, col) = cursor.pair().ok_or_else(strayed)?;
        let (line, byte) = from.pair().ok_or_else(strayed)?;
        self.held = Some(lines.join("\n"));
        self.at = (row.saturating_sub(1), col);
        self.from = (line.saturating_sub(1), byte.saturating_sub(1));
        self.mode.clone_from(mode);
        Ok(())
    }
}

/// A key as nvim names it; `None` for one the box has no use for.
pub fn name(key: KeyEvent) -> Option<String> {
    let has = |m: KeyModifiers| key.modifiers.contains(m);
    let (ctrl, alt) = (has(KeyModifiers::CONTROL), has(KeyModifiers::ALT));
    let held = |shift: bool| {
        let mut held = String::new();
        for (on, tag) in [(ctrl, "C-"), (alt, "M-"), (shift, "S-")] {
            if on {
                held.push_str(tag);
            }
        }
        held
    };
    let base = match key.code {
        // A character's Shift is in the character itself.
        KeyCode::Char(c) => {
            let named = match c {
                '<' => "lt".to_owned(),
                ' ' if ctrl || alt => "Space".to_owned(),
                c => c.to_string(),
            };
            return Some(match (ctrl || alt, c) {
                (false, '<') => "<lt>".to_owned(),
                (false, _) => named,
                (true, _) => format!("<{}{named}>", held(false)),
            });
        }
        KeyCode::Enter => "CR".to_owned(),
        KeyCode::Esc => "Esc".to_owned(),
        KeyCode::Backspace => "BS".to_owned(),
        KeyCode::Tab => "Tab".to_owned(),
        KeyCode::BackTab => return Some("<S-Tab>".to_owned()),
        KeyCode::Delete => "Del".to_owned(),
        KeyCode::Insert => "Insert".to_owned(),
        KeyCode::Left => "Left".to_owned(),
        KeyCode::Right => "Right".to_owned(),
        KeyCode::Up => "Up".to_owned(),
        KeyCode::Down => "Down".to_owned(),
        KeyCode::Home => "Home".to_owned(),
        KeyCode::End => "End".to_owned(),
        KeyCode::F(n) => format!("F{n}"),
        _ => return None,
    };
    Some(format!("<{}{base}>", held(has(KeyModifiers::SHIFT))))
}

#[cfg(test)]
pub fn available() -> bool {
    match version(Command::new("nvim")) {
        Version::Missing => eprintln!("skipped: nvim is not installed"),
        Version::Old(name) => eprintln!("skipped: nvim {name} is older than {}", minimum_version()),
        Version::Try => {
            Vim::start(Command::new("nvim"))
                .expect("nvim is installed but could not be initialized");
            return true;
        }
    }
    false
}

#[cfg(test)]
pub(super) fn test_program(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join(name);
    // Write in a child so other tests' concurrent forks cannot inherit our writable fd (ETXTBSY).
    assert!(Command::new("/bin/sh")
        .args([
            "-c",
            "printf '%s\\n' '#!/bin/sh' \"$2\" >\"$1\"",
            "test program"
        ])
        .arg(&path)
        .arg(body)
        .status()
        .unwrap()
        .success());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    /// An editor on a real nvim; `None` where this machine has none, and the test passes unrun.
    fn editor() -> Option<Editor> {
        let mut editor = Editor::default();
        if !available() {
            return None;
        }
        assert!(
            editor.activate(),
            "nvim is installed but could not be initialized"
        );
        Some(editor)
    }

    #[test]
    fn values_come_back_as_they_went() {
        let val = Val::Arr(vec![
            Val::Int(0),
            Val::Int(-1),
            Val::Int(300),
            Val::Int(-70_000),
            Val::Bool(true),
            Val::Nil,
            Val::text("short"),
            Val::text(&"long ".repeat(20)),
            Val::Arr((0..20).map(Val::Int).collect()),
            Val::Map(vec![(Val::text("mode"), Val::text("n"))]),
        ]);
        let mut bytes = Vec::new();
        encode(&val, &mut bytes);
        assert_eq!(decode(&bytes), Some((val, bytes.len())));
        // Not all there yet: nothing, and no harm.
        assert_eq!(decode(&bytes[..bytes.len() - 1]), None);
    }

    #[test]
    fn the_hidden_nvim_does_not_leave_a_socket_when_killed() {
        if !available() {
            return;
        }
        let runtime = tempfile::tempdir().unwrap();
        let mut command = Command::new("nvim");
        command.env("XDG_RUNTIME_DIR", runtime.path());
        let vim = Vim::start(command).expect("start hidden nvim");
        drop(vim); // kills the child; nvim does not get to remove a file on graceful shutdown
        assert_eq!(runtime.path().read_dir().unwrap().count(), 0);
    }

    #[test]
    fn keys_get_nvims_names() {
        let none = KeyModifiers::NONE;
        let named = |code, modifiers| name(key(code, modifiers)).unwrap();
        assert_eq!(named(KeyCode::Char('x'), none), "x");
        assert_eq!(named(KeyCode::Char('X'), KeyModifiers::SHIFT), "X");
        assert_eq!(named(KeyCode::Char('<'), none), "<lt>");
        assert_eq!(named(KeyCode::Char('w'), KeyModifiers::CONTROL), "<C-w>");
        assert_eq!(named(KeyCode::Char('b'), KeyModifiers::ALT), "<M-b>");
        assert_eq!(named(KeyCode::Esc, none), "<Esc>");
        assert_eq!(named(KeyCode::Left, KeyModifiers::CONTROL), "<C-Left>");
        assert_eq!(name(key(KeyCode::CapsLock, none)), None);
    }

    #[test]
    fn nvim_edits_the_draft_and_says_where_the_cursor_is() {
        let Some(mut editor) = editor() else { return };
        let mut text = String::new();
        editor.enter(&mut text, true);
        for c in "hello world".chars() {
            editor.keys(&mut text, &c.to_string());
        }
        assert_eq!(
            (text.as_str(), editor.at, editor.writing()),
            ("hello world", (0, 11), true)
        );
        // Esc stays in the box, on Vim's keys; nothing is told.
        assert_eq!(editor.keys(&mut text, "<Esc>"), Some(vec![]));
        assert_eq!((editor.mode.as_str(), editor.at), ("n", (0, 10)));
        for keys in ["0", "c", "w", "there", "<Esc>", "o", "two", "<Esc>"] {
            editor.keys(&mut text, keys);
        }
        assert_eq!((text.as_str(), editor.at), ("there world\ntwo", (1, 2)));
        // A selection: from where v was typed to the cursor.
        for keys in ["0", "v", "l"] {
            editor.keys(&mut text, keys);
        }
        assert!(editor.selected(1, 0) && editor.selected(1, 1) && !editor.selected(1, 2));
        editor.keys(&mut text, "<Esc>");
        // A paste goes in as text, after the cursor as Vim's p puts it.
        assert!(editor.paste(&mut text, " <Esc>dd"));
        assert_eq!(text, "there world\ntw <Esc>ddo");
    }

    #[test]
    fn the_boundary_is_vims_own_to_tell() {
        let Some(mut editor) = editor() else { return };
        let mut text = "one\ntwo".to_owned();
        editor.enter(&mut text, false);
        // The cursor starts at the end. k moves within the draft; on the first line it tells the box.
        assert_eq!(
            (editor.at.0, editor.keys(&mut text, "k")),
            (1, Some(vec![]))
        );
        assert_eq!(editor.keys(&mut text, "k"), Some(vec!["up".to_owned()]));
        // An operator's k, a search for k and a count's k are Vim's.
        for keys in ["d", "k", "f", "k", "2", "k"] {
            assert_eq!(editor.keys(&mut text, keys), Some(vec![]), "{keys}");
        }
        assert_eq!(text, "one\ntwo");
        // Esc with something to cancel cancels it; with nothing, it leaves the box.
        for keys in ["d", "<Esc>", "v", "<Esc>", "i", "<Esc>"] {
            assert_eq!(editor.keys(&mut text, keys), Some(vec![]), "{keys}");
        }
        assert_eq!(
            editor.keys(&mut text, "<Esc>"),
            Some(vec!["leave".to_owned()])
        );
    }

    #[test]
    fn a_waiting_nvim_does_not_hang_the_box() {
        let Some(mut editor) = editor() else { return };
        let mut text = "find me".to_owned();
        editor.enter(&mut text, false);
        editor.keys(&mut text, "0");
        // After f, nvim answers only its mode until the letter comes.
        editor.keys(&mut text, "f");
        assert!(editor.waiting && !editor.idle());
        editor.keys(&mut text, "m");
        assert_eq!((editor.waiting, editor.at), (false, (0, 5)));
    }

    #[test]
    fn the_draft_outlives_its_nvim() {
        let Some(mut editor) = editor() else { return };
        let mut text = String::new();
        editor.enter(&mut text, true);
        editor.keys(&mut text, "k");
        // Where the box cannot follow: Vim's command line is left at once, and ZQ does nothing.
        for keys in ["<Esc>", "Z", "Q", "v", ":", "<Esc>", "q", ":"] {
            editor.keys(&mut text, keys);
        }
        assert_eq!((text.as_str(), editor.mode.as_str()), ("k", "n"));
        // nvim is killed: the next key starts another, with the text, and is typed there.
        editor.vim.as_mut().unwrap().child.kill().unwrap();
        editor.keys(&mut text, "A");
        editor.keys(&mut text, "ept");
        assert_eq!((text.as_str(), editor.on), ("kept", true));
        // Killed while writing: the next letter is still text, not a command.
        editor.vim.as_mut().unwrap().child.kill().unwrap();
        editor.keys(&mut text, "!");
        assert_eq!((text.as_str(), editor.writing()), ("kept!", true));
    }

    #[test]
    fn version_uses_only_the_first_lines_major_and_minor() {
        for (reported, release) in [
            ("0.9.5", (0, 9)),
            ("0.10.4", (0, 10)),
            ("0.12.7", (0, 12)),
            ("1.0.0", (1, 0)),
            ("0.11.0-dev-1234+gabc", (0, 11)),
        ] {
            let output = format!("NVIM v{reported}\nBuild type: Release");
            assert_eq!(parse_version(&output), Some((reported, release)));
            assert_eq!(release < MINIMUM, reported == "0.9.5");
        }
        for not_a_version in ["nonsense", "", "\nNVIM v0.9.5", "NVIM v0.xy.5"] {
            assert!(parse_version(not_a_version).is_none());
        }
    }

    #[test]
    fn old_nvim_is_reported_once_and_never_started() {
        let dir = tempfile::tempdir().unwrap();
        let program = test_program(
            dir.path(),
            "old",
            r#"
            if [ "$1" = --version ]; then echo 'NVIM v0.9.5'; else touch "$0.started"; fi
        "#,
        );
        let mut editor = Editor::with_program(program.clone());
        assert!(!editor.activate());
        assert_eq!(
            editor.take_note().as_deref(),
            Some("nvim 0.9.5 is too old for Vim keys (0.10 or newer); this is the plain box")
        );
        assert!(!editor.activate());
        assert!(editor.take_note().is_none());
        assert!(!program.with_extension("started").exists());
    }

    #[test]
    fn without_an_nvim_that_answers_the_box_stays_plain() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let exits = test_program(
            dir.path(),
            "exits",
            r#"
            if [ "$1" = --version ]; then echo 'NVIM v0.12.7'; fi
        "#,
        );
        // An unreadable version is tried. This process stays alive but never answers the RPC.
        let impostor = test_program(
            dir.path(),
            "impostor",
            "printf 'not nvim\\n'; while IFS= read -r line; do :; done",
        );
        let fault = Some("nvim did not answer; this is the plain box");
        for (program, expected) in [(missing, None), (exits, fault), (impostor, fault)] {
            let mut editor = Editor::with_program(program.clone());
            assert!(!editor.activate(), "{program:?}");
            assert_eq!(editor.take_note().as_deref(), expected, "{program:?}");
            assert!(!editor.activate());
            assert!(editor.take_note().is_none());
            let mut text = "kept".to_owned();
            editor.enter(&mut text, true);
            assert_eq!(editor.keys(&mut text, "x"), None, "{program:?}");
            assert!(!editor.paste(&mut text, "pasted"), "{program:?}");
            assert_eq!((text.as_str(), editor.holds(&text)), ("kept", false));
        }
    }

    #[test]
    fn an_nvim_that_cannot_restart_leaves_the_draft_and_a_plain_box() {
        let Some(mut editor) = editor() else { return };
        let mut text = String::new();
        editor.enter(&mut text, true);
        editor.keys(&mut text, "kept");
        let dir = tempfile::tempdir().unwrap();
        editor.program = Some(dir.path().join("removed-nvim"));
        editor.vim.as_mut().unwrap().child.kill().unwrap();
        assert_eq!(editor.keys(&mut text, "!"), None);
        assert_eq!((text.as_str(), editor.on), ("kept", false));
        let note = editor
            .take_note()
            .expect("fallback notice on restart failure");
        assert!(note.starts_with("cannot start nvim: "), "{note}");
        assert!(note.ends_with("; this is the plain box"), "{note}");
        assert!(!editor.activate());
        assert!(editor.take_note().is_none());
    }

    #[test]
    fn nvim_takes_the_chats_text_with_nothing_to_undo() {
        let Some(mut editor) = editor() else { return };
        let mut text = String::new();
        editor.enter(&mut text, true);
        editor.keys(&mut text, "first agent's draft");
        // The chat shows another agent's draft (or sent this one): nvim takes it, still writing, at its end.
        let mut text = "second".to_owned();
        editor.keys(&mut text, "!");
        assert_eq!((text.as_str(), editor.at), ("second!", (0, 7)));
        // Undo does not bring the first agent's draft into the second's box.
        for keys in ["<Esc>", "u", "u", "u"] {
            editor.keys(&mut text, keys);
        }
        assert_eq!(text, "second");
    }
}
