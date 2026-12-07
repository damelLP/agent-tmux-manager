//! Translate the small web API to the same daemon requests as terminal chat.

use crate::{
    chat::agents,
    client::{self, CallError, Lines},
};
use atm_core::{
    id::{AgentId, MessageId},
    limits::{MAX_BODY, MAX_IMAGE},
    message::image_type,
};
use atm_protocol::{
    code, HistoryImageLine, HistoryImageParams, HistoryParams, MeResult, SendImage, SendParams,
    StatusLine, Work,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

/// Room to pass a modestly oversized picture through to the daemon for its own size diagnostic.
const UPLOAD_LIMIT: usize = MAX_IMAGE as usize + 1024 * 1024;
pub(super) const SEND_LIMIT: usize = UPLOAD_LIMIT.div_ceil(3) * 4 + MAX_BODY * 6 + 1024;
const WAIT: Duration = Duration::from_secs(3);

pub(super) struct Fault(pub u16, pub String);

impl Fault {
    pub fn bad(message: impl Into<String>) -> Self {
        Self(400, message.into())
    }
    pub fn internal() -> Self {
        Self(500, "web request failed".into())
    }
}

impl From<CallError> for Fault {
    fn from(error: CallError) -> Self {
        match error {
            CallError::Daemon(e) => Self(
                match e.code.as_str() {
                    code::INVALID_PARAMS => 400,
                    code::NOT_FOUND => 404,
                    code::REFUSED => 403,
                    code::CONFLICT | code::ALREADY_TAKEN => 409,
                    _ => 502,
                },
                e.message,
            ),
            CallError::Timeout => Self(504, "atmd did not answer in time".into()),
            _ => Self(503, "Not connected to atmd".into()),
        }
    }
}

pub(super) struct Daemon {
    pub socket: PathBuf,
    pub uploads: PathBuf,
}

impl Daemon {
    pub fn owner(&self) -> Result<String, Fault> {
        let result = client::call(&self.socket, "me", json!({}), WAIT)?;
        match serde_json::from_value(result).map_err(|_| Fault::internal())? {
            MeResult::Person { address } => Ok(address),
            _ => Err(Fault(403, "atm web must run as a person".into())),
        }
    }

    pub fn open(&self, method: &str, params: Value) -> Result<Lines, Fault> {
        Ok(client::open(&self.socket, method, params, WAIT)?)
    }

    pub fn action(&self, method: &str, params: Value, wait: Duration) -> Result<Value, Fault> {
        self.owner()?;
        Ok(client::call(&self.socket, method, params, wait)?)
    }

    pub fn send(&self, request: Send) -> Result<Value, Fault> {
        let mut body = request.body;
        let mut file = None;
        let mut images = Vec::new();
        if let Some(encoded) = request.picture {
            let data = STANDARD
                .decode(encoded)
                .map_err(|_| Fault::bad("picture must be base64"))?;
            let number = (1..=u32::MAX)
                .find(|n| !body.contains(&format!("[Image #{n}]")))
                .ok_or_else(Fault::internal)?;
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&format!("[Image #{number}]"));
            let tmp = upload(&self.uploads, &data)?;
            images.push(SendImage {
                number,
                path: tmp.path().to_string_lossy().into_owned(),
            });
            file = Some(tmp);
        }
        let params = SendParams {
            to: request.to.map(|id| id.to_string()),
            reply_to: request.reply_to.map(|id| id.to_string()),
            body,
            images,
            as_: None,
            sent_at: None,
            edits: None,
            blocker: false,
            wait: false,
        };
        let result = self.action("send", json!(params), WAIT);
        drop(file);
        result
    }

    pub fn picture(&self, id: MessageId, number: u32) -> Result<(&'static str, Vec<u8>), Fault> {
        self.owner()?;
        let mut image = self.open("history.image", json!(HistoryImageParams { id, number }))?;
        let bad = || Fault(502, "atmd returned an incomplete or invalid picture".into());
        let Some(header) = image.next(Some(WAIT))? else {
            return Err(bad());
        };
        let HistoryImageLine::Image { media_type, bytes } =
            serde_json::from_value(header).map_err(|_| bad())?
        else {
            return Err(bad());
        };
        if bytes > MAX_IMAGE {
            return Err(bad());
        }
        let mut got = Vec::with_capacity(bytes as usize);
        while let Some(line) = image.next(Some(WAIT))? {
            let HistoryImageLine::Chunk(chunk) = serde_json::from_value(line).map_err(|_| bad())?
            else {
                return Err(bad());
            };
            let chunk = STANDARD.decode(chunk).map_err(|_| bad())?;
            if chunk.is_empty() || got.len() + chunk.len() > bytes as usize {
                return Err(bad());
            }
            got.extend(chunk);
        }
        let Some(kind) = image_type(&got) else {
            return Err(bad());
        };
        if got.len() != bytes as usize || kind != media_type {
            return Err(bad());
        }
        Ok((kind, got))
    }
}

fn upload(folder: &Path, data: &[u8]) -> Result<tempfile::NamedTempFile, Fault> {
    let mut file = tempfile::Builder::new()
        .prefix("upload-")
        .tempfile_in(folder)
        .map_err(|_| Fault::internal())?;
    file.write_all(data).map_err(|_| Fault::internal())?;
    Ok(file)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Send {
    to: Option<AgentId>,
    reply_to: Option<MessageId>,
    body: String,
    picture: Option<String>,
}

pub(super) fn history(agent: &AgentId, last: usize) -> Value {
    json!(HistoryParams {
        with: vec![agent.to_string()],
        last: Some(last),
        follow: true
    })
}

#[derive(Serialize)]
struct Group<'a> {
    title: Option<&'a str>,
    needs: bool,
    ids: Vec<&'a str>,
}

pub(super) fn status(line: StatusLine, me: &str) -> Value {
    let all = agents::arrange(line.agents);
    let needs: Vec<_> = all
        .iter()
        .filter(|a| agents::blocked(a))
        .map(|a| a.id.as_str())
        .collect();
    let blocked = needs.len();
    let mut groups = Vec::new();
    if blocked > 0 {
        groups.push(Group {
            title: Some("needs you"),
            needs: true,
            ids: needs,
        });
    }
    let mut within = None;
    for agent in &all {
        let section = agents::section(agent, &all);
        if let Some(group) = groups.last_mut().filter(|_| within == Some(section)) {
            group.ids.push(&agent.id);
        } else {
            within = Some(section);
            groups.push(Group {
                title: section
                    .map(|head| line.section_names.get(head).map_or(head, String::as_str))
                    .or((blocked > 0).then_some("all")),
                needs: false,
                ids: vec![&agent.id],
            });
        }
    }
    let mut working = 0;
    let rows: Vec<_> = all.iter().map(|a| {
        let (since, step) = match &a.work {
            Work::Idle => (None, None),
            Work::Working {since, step, ..} => (Some(*since), step.as_deref()),
        };
        let state = if agents::blocked(a) { "blocked" } else if since.is_some() { working += 1; "working" } else { "idle" };
        json!({"id": a.id, "summary": a.summary, "model": a.model.as_deref().map(agents::short), "context": a.context,
            "state": state, "since": since, "step": step, "unseen": a.unseen, "untaken": a.untaken})
    }).collect();
    json!({"me": me, "working": working, "blocked": blocked, "groups": groups, "agents": rows,
        "picture_limit": MAX_IMAGE, "upload_limit": UPLOAD_LIMIT})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_names_change_only_the_heading() {
        let agent = |id: &str, lead: Option<&str>, blocked: &[&str]| {
            json!({"id": id, "lead": lead, "blocked": blocked, "harness": "pi",
                "work": {"state": "idle"}, "interrupt": false})
        };
        let line = serde_json::from_value(json!({
            "agents": [
                agent("core", Some("@tester"), &[]),
                agent("helper", Some("bravo"), &[]),
                agent("worker", Some("alpha"), &[]),
                agent("alpha", None, &[]),
                agent("coder", Some("core"), &[]),
                agent("solo", None, &["m1"])
            ],
            "section_names": {"alpha": "Writing crew", "bravo": "Writing crew", "solo": "Not a section"}
        }))
        .unwrap();
        assert_eq!(
            status(line, "@tester")["groups"],
            json!([
                {"title": "needs you", "needs": true, "ids": ["solo"]},
                {"title": "all", "needs": false, "ids": ["solo"]},
                {"title": "Writing crew", "needs": false, "ids": ["alpha", "worker"]},
                {"title": "Writing crew", "needs": false, "ids": ["helper"]},
                {"title": "core", "needs": false, "ids": ["core", "coder"]}
            ])
        );
    }
}
