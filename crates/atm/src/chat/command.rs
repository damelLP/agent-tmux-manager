//! The `:` command line: an atm command typed without the leading `atm`, split into words as a shell would (quotes,
//! backslashes) but never given to a shell, with `%` standing for the selected agent. It runs this same atm, by its
//! full path and with the parts' own environment, so nothing the login shell sets can change which atm answers.

use super::feed::Update;
use super::tmux::Launch;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::process::{Child, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The words of `line`. `%` outside quotes is the selected agent; `\%` and a quoted `%` are a plain `%`.
pub fn parse(line: &str, selected: Option<&str>) -> Result<Vec<String>, String> {
    let line = line.trim();
    if line.starts_with('!') {
        return Err("only atm commands here, not the shell".into());
    }
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => words.extend(word.take()),
            '\'' => {
                let w = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => w.push(c),
                        None => return Err("a ' is not closed".into()),
                    }
                }
            }
            '"' => {
                let w = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\')) => w.push(c),
                            Some(c) => {
                                w.push('\\');
                                w.push(c);
                            }
                            None => return Err("a \" is not closed".into()),
                        },
                        Some(c) => w.push(c),
                        None => return Err("a \" is not closed".into()),
                    }
                }
            }
            '\\' => {
                if let Some(c) = chars.next() {
                    word.get_or_insert_with(String::new).push(c);
                }
            }
            '%' => match selected {
                Some(id) => word.get_or_insert_with(String::new).push_str(id),
                None => return Err("% stands for the selected agent, and none is".into()),
            },
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    Ok(words)
}

/// `line` with its last word completed: a subcommand name for the first word, else an agent id. Completes as far as
/// every match agrees, and adds a space when only one matches.
pub fn complete(line: &str, commands: &[String], agents: &[String]) -> String {
    // After the last whitespace, whatever its width in bytes.
    let start = line
        .char_indices()
        .rfind(|(_, c)| c.is_whitespace())
        .map_or(0, |(at, c)| at + c.len_utf8());
    let (head, last) = line.split_at(start);
    let pool = if head.trim().is_empty() {
        commands
    } else {
        agents
    };
    let hits: Vec<&String> = pool.iter().filter(|w| w.starts_with(last)).collect();
    let Some(first) = hits.first() else {
        return line.to_owned();
    };
    if hits.len() == 1 {
        return format!("{head}{first} ");
    }
    let mut common = first.as_str();
    for hit in &hits {
        let same = common
            .char_indices()
            .zip(hit.chars())
            .find(|((_, a), b)| a != b)
            .map_or(common.len().min(hit.len()), |((at, _), _)| at);
        common = common.get(..same).unwrap_or(common);
    }
    format!("{head}{common}")
}

/// A command started from the `:` line, for stopping it.
pub struct Running {
    pub run: u64,
    child: Arc<Mutex<Child>>,
}

impl Running {
    pub fn stop(&self) {
        let mut child = self.child.lock().unwrap_or_else(|p| p.into_inner());
        let _ = child.kill();
    }
}

/// Starts `atm <args>` for run number `run`: its output lines and its end come back as updates. It reads no input
/// and gets a process group of its own, so the part's terminal stays the part's.
pub fn start(launch: &Launch, run: u64, args: Vec<String>, tx: Sender<Update>) -> Option<Running> {
    let spawned = launch
        .process()
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => {
            let _ = tx.send(Update::Ran(run, Err(format!("cannot run atm: {e}"))));
            return None;
        }
    };
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let child = Arc::new(Mutex::new(child));
    let waited = Arc::clone(&child);
    std::thread::spawn(move || {
        let err_tx = tx.clone();
        let errs = err.map(|e| std::thread::spawn(move || lines(e, run, true, &err_tx)));
        if let Some(out) = out {
            lines(out, run, false, &tx);
        }
        if let Some(errs) = errs {
            let _ = errs.join();
        }
        // Both pipes are closed; wait without holding the child, so a stop is never kept waiting.
        let status = loop {
            let tried = waited.lock().unwrap_or_else(|p| p.into_inner()).try_wait();
            match tried {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => break Err(e),
            }
        };
        let ended = match status {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => Err(s.code().map_or("stopped".into(), |c| format!("exit {c}"))),
            Err(e) => Err(format!("cannot wait for atm: {e}")),
        };
        let _ = tx.send(Update::Ran(run, ended));
    });
    Some(Running { run, child })
}

fn lines(from: impl Read, run: u64, err: bool, tx: &Sender<Update>) {
    let mut reader = BufReader::new(from);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let text = String::from_utf8_lossy(&buf);
                let line = text.strip_suffix('\n').unwrap_or(&text).to_owned();
                if tx.send(Update::Output(run, line, err)).is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Result<Vec<String>, String> {
        parse(line, Some("reviewer"))
    }

    #[test]
    fn words_split_like_a_shell_with_no_shell() {
        assert_eq!(
            words(r#"send reviewer "hi there" 'it''s' a\ b"#).unwrap(),
            ["send", "reviewer", "hi there", "its", "a b"]
        );
        assert_eq!(
            words(r#"send x "say \"no\" \n""#).unwrap()[2],
            r#"say "no" \n"#
        );
        assert_eq!(words("  ").unwrap(), Vec::<String>::new());
        assert_eq!(words(r#"send x """#).unwrap(), ["send", "x", ""]);
        assert!(words(r#"send x "open"#).is_err());
        assert!(words("send x 'open").is_err());
        assert!(words("!ls").unwrap_err().contains("not the shell"));
    }

    #[test]
    fn percent_is_the_selected_agent_outside_quotes() {
        assert_eq!(words("history %").unwrap(), ["history", "reviewer"]);
        assert_eq!(
            words(r#"send % "100% done" \%"#).unwrap(),
            ["send", "reviewer", "100% done", "%"]
        );
        assert!(parse("history %", None).is_err());
        assert_eq!(parse("status", None).unwrap(), ["status"]);
    }

    #[test]
    fn tab_completes_commands_then_agents() {
        let commands: Vec<String> = ["send", "status", "history"].map(String::from).into();
        let agents: Vec<String> = ["reviewer", "designer3", "designer4"]
            .map(String::from)
            .into();
        assert_eq!(complete("se", &commands, &agents), "send ");
        // A pasted no-break or ideographic space is whitespace of more than one byte.
        assert_eq!(
            complete("send\u{a0}re", &commands, &agents),
            "send\u{a0}reviewer "
        );
        assert_eq!(
            complete("send\u{3000}de", &commands, &agents),
            "send\u{3000}designer"
        );
        assert_eq!(complete("s", &commands, &agents), "s");
        assert_eq!(complete("st", &commands, &agents), "status ");
        assert_eq!(complete("send rev", &commands, &agents), "send reviewer ");
        assert_eq!(complete("send des", &commands, &agents), "send designer");
        assert_eq!(complete("send zz", &commands, &agents), "send zz");
        assert_eq!(complete("", &commands, &agents), "");
    }
}
