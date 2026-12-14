//! Translate the small web API to the same daemon requests as terminal chat.

use crate::{
    chat::agents,
    client::{self, CallError, Lines},
};
use atm_core::{
    id::{AgentId, MessageId},
    limits::{MAX_BODY, MAX_IMAGE, MAX_IMAGE_COUNT, MAX_IMAGE_TOTAL},
    message::image_type,
};
use atm_protocol::{
    code, HistoryImageLine, HistoryImageParams, HistoryParams, MeResult, SendImage, SendParams,
    StatusLine, StepBodyParams, TraceLine, TraceParams, UpdateInstallParams, UsageRow, Work,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{
    de::{self, IgnoredAny, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fmt,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MIB: u64 = 1024 * 1024;
const ENCODED_IMAGE_LIMIT: usize = (MAX_IMAGE as usize).div_ceil(3) * 4;
// Allow separate base64 padding, quotes and commas per picture, worst-case JSON escaping for
// the message text, and the short remainder of the object's fields.
pub(super) const SEND_LIMIT: usize =
    (MAX_IMAGE_TOTAL as usize).div_ceil(3) * 4 + MAX_IMAGE_COUNT * 7 + MAX_BODY * 6 + 1024;
const WAIT: Duration = Duration::from_secs(3);
const USAGE_WAIT: Duration = Duration::from_secs(15);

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
                    code::REFUSED | code::FILE_NOT_NAMED | code::FILE_OUTSIDE_FOLDERS => 403,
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

#[derive(Serialize)]
pub(super) struct Usage {
    rows: Vec<UsageRow>,
    /// Time at which the web worker received these rows (the daemon may have cached a probe).
    at: u64,
}

#[derive(Clone)]
pub(super) struct Daemon {
    pub socket: PathBuf,
    pub uploads: PathBuf,
}

impl Daemon {
    pub fn owner(&self) -> Result<String, Fault> {
        let result = client::call(&self.socket, "me", json!({}), WAIT)?;
        match serde_json::from_value(result).map_err(|_| Fault::internal())? {
            MeResult::Person { address, .. } => Ok(address),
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

    pub fn install(
        &self,
        params: UpdateInstallParams,
        wait: Duration,
    ) -> Result<(u16, Value), Fault> {
        self.owner()?;
        match client::call(&self.socket, "update.install", json!(params), wait) {
            Ok(value) => Ok((200, value)),
            Err(CallError::Daemon(error)) if error.code != code::TIMEOUT => {
                // A daemon error such as a refusal from systemd is not a lost reply, even when
                // it maps to 502. atmd uses TIMEOUT when systemd may have started the updater
                // without confirming it, including errors observing systemd-run after spawn.
                let fault = Fault::from(CallError::Daemon(error));
                if fault.0 == 502 {
                    Ok((fault.0, json!({"error": fault.1, "refused": true})))
                } else {
                    Err(fault)
                }
            }
            Err(error) => Err(Fault::from(error)),
        }
    }

    pub fn usage(&self) -> Result<Usage, Fault> {
        let rows = self.action("usage", json!({}), USAGE_WAIT)?;
        Ok(Usage {
            rows: serde_json::from_value(rows)
                .map_err(|_| Fault(502, "atmd returned invalid usage rows".into()))?,
            at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        })
    }

    pub fn send(&self, request: Send) -> Result<Value, Fault> {
        if request.pictures.len() + usize::from(request.picture.is_some()) > MAX_IMAGE_COUNT {
            return Err(Fault::bad(format!(
                "A message can have at most {MAX_IMAGE_COUNT} pictures."
            )));
        }
        let mut body = request.body;
        if body.len() > MAX_BODY {
            return Err(Fault::bad(format!(
                "Message text can be at most {MAX_BODY} bytes."
            )));
        }
        let used: HashSet<_> = body
            .split("[Image #")
            .skip(1)
            .filter_map(|tail| tail.split_once(']').map(|(number, _)| number))
            .collect();
        let mut numbers = (1..=u32::MAX).filter(|n| !used.contains(n.to_string().as_str()));
        let mut files = Vec::new();
        let mut images = Vec::new();
        let mut total = 0;
        let too_large = || {
            Fault::bad(format!(
                "Each picture can be at most {} MB.",
                MAX_IMAGE / MIB
            ))
        };
        for encoded in request.picture.into_iter().chain(request.pictures) {
            if encoded.len() > ENCODED_IMAGE_LIMIT {
                return Err(too_large());
            }
            let data = STANDARD
                .decode(encoded)
                .map_err(|_| Fault::bad("picture must be base64"))?;
            let bytes = data.len() as u64;
            if bytes > MAX_IMAGE {
                return Err(too_large());
            }
            total += bytes;
            if total > MAX_IMAGE_TOTAL {
                return Err(Fault::bad(format!(
                    "Pictures in one message can be at most {} MB together.",
                    MAX_IMAGE_TOTAL / MIB
                )));
            }
            let number = numbers.next().ok_or_else(Fault::internal)?;
            let tmp = upload(&self.uploads, &data)?;
            images.push(SendImage {
                number,
                path: tmp.path().to_string_lossy().into_owned(),
            });
            files.push(tmp);
        }
        for image in &images {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&format!("[Image #{}]", image.number));
        }
        let params = SendParams {
            to: request.to.map(|id| id.to_string()),
            reply_to: request.reply_to.map(|id| id.to_string()),
            body,
            images,
            files: Vec::new(),
            as_: None,
            sent_at: None,
            edits: None,
            blocker: false,
            wait: false,
            fyi: false,
        };
        let result = self.action("send", json!(params), WAIT);
        drop(files);
        result
    }

    pub fn trace(&self, params: TraceParams) -> Result<(String, Lines), Fault> {
        self.owner()?;
        let mut lines = self.open("trace", json!(params))?;
        // The first reply is either the daemon's refusal or the run named by the trace. Read it
        // before sending HTTP headers so the browser gets the daemon's actual authorization result.
        let run = lines.next(Some(WAIT))?.and_then(|value| {
            match serde_json::from_value::<TraceLine>(value) {
                Ok(TraceLine::Run(run)) => Some(run),
                _ => None,
            }
        });
        let run = run.ok_or_else(|| Fault(502, "atmd did not name the trace's run".into()))?;
        Ok((run, lines))
    }

    pub fn step_body(&self, params: StepBodyParams) -> Result<Value, Fault> {
        self.action("trace.step", json!(params), WAIT)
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
    // Pages loaded before the multi-picture update still send this field, even for text-only sends.
    picture: Option<String>,
    #[serde(default, deserialize_with = "picture_list")]
    pictures: Vec<String>,
}

// Stop parsing at the first excess item instead of allocating a large vector of tiny strings.
fn picture_list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    struct Pictures;
    impl<'de> Visitor<'de> for Pictures {
        type Value = Vec<String>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a list of pictures")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut pictures = Vec::new();
            while pictures.len() < MAX_IMAGE_COUNT {
                let Some(picture) = seq.next_element()? else {
                    return Ok(pictures);
                };
                pictures.push(picture);
            }
            if seq.next_element::<IgnoredAny>()?.is_some() {
                return Err(de::Error::custom("too many pictures"));
            }
            Ok(pictures)
        }
    }
    deserializer.deserialize_seq(Pictures)
}

pub(super) fn history(agent: &AgentId, last: usize) -> Value {
    json!(HistoryParams {
        with: vec![agent.to_string()],
        last: Some(last),
        after: None,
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
    // Older pages also need upload_limit to bound their FileReader before sending.
    json!({"me": me, "working": working, "blocked": blocked, "groups": groups, "agents": rows,
        "picture_limit": MAX_IMAGE, "picture_count_limit": MAX_IMAGE_COUNT,
        "picture_total_limit": MAX_IMAGE_TOTAL, "upload_limit": MAX_IMAGE})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_limits_bound_the_list_and_agree_with_status() {
        let status = status(StatusLine::default(), "@tester");
        assert_eq!(status["picture_limit"], MAX_IMAGE);
        assert_eq!(status["upload_limit"], MAX_IMAGE);
        assert_eq!(status["picture_count_limit"], MAX_IMAGE_COUNT);
        assert_eq!(status["picture_total_limit"], MAX_IMAGE_TOTAL);
        let read = |n| serde_json::from_value::<Send>(json!({"body":"", "pictures":vec![""; n]}));
        assert_eq!(
            read(MAX_IMAGE_COUNT).ok().unwrap().pictures.len(),
            MAX_IMAGE_COUNT
        );
        assert!(read(MAX_IMAGE_COUNT + 1).is_err());
    }

    #[test]
    fn oversize_pictures_fail_before_forwarding_and_drop_partial_uploads() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon {
            socket: dir.path().join("missing.sock"),
            uploads: dir.path().to_owned(),
        };
        let send = |pictures| {
            daemon.send(Send {
                to: None,
                reply_to: None,
                body: String::new(),
                picture: None,
                pictures,
            })
        };
        let max = STANDARD.encode(vec![0; MAX_IMAGE as usize]);
        let Fault(status, message) =
            send(vec![STANDARD.encode(vec![0; MAX_IMAGE as usize + 1])]).unwrap_err();
        assert_eq!(status, 400);
        assert_eq!(message, "Each picture can be at most 10 MB.");
        let Fault(status, message) = send(vec![max.clone(), max, "AA==".into()]).unwrap_err();
        assert_eq!(status, 400);
        assert_eq!(
            message,
            "Pictures in one message can be at most 20 MB together."
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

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
