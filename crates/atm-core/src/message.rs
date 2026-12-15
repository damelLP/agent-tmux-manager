//! A stored message, and the draft a sender hands the store.

use crate::address::Address;
use crate::id::{MessageId, StoreId, ValidId};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// `m17`: the store's number for it, with an `m` in front.
    pub id: MessageId,
    pub from: Address,
    pub to: Address,
    pub body: String,
    /// The id of an earlier message this one answers or follows up.
    pub reply_to: Option<MessageId>,
    /// Other originals settled by the same answer or notice; `reply_to` is still its conversation anchor.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_answers: Vec<MessageId>,
    /// The earlier message this one replaces without delivering it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edits: Option<MessageId>,
    /// Superseded by a later edit; kept in history but not for delivery.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub withdrawn: bool,
    /// Its sender typed --blocker. Lines stored before 3 Dec may also have it on an answer to a blocker.
    pub blocker: bool,
    /// Waits for another message to start a turn and does not ask for an answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fyi: bool,
    /// Written by atmd itself, about `from`.
    pub notice: bool,
    /// What `from` said at the end of a turn. Messages stored before this field read as typed.
    #[serde(default)]
    pub final_text: bool,
    /// Written by atmd when a schedule came due: `from` is who set the schedule and `to` the seat it wakes. Its
    /// turn's answer and notices about it are addressed to the schedule's `for`, not the setter. If `for`
    /// is the seat itself, those messages stay in history and aren't delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firing: Option<Firing>,
    /// The pictures sent with it, each under the number of its `[Image #N]` label in the body. Only a person's
    /// message has any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
    /// Other attachments, in the order of their `[file]` lines appended by atmd.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Attachment>,
    /// When the store received it, in milliseconds since the Unix epoch.
    pub at: u64,
    /// When the sender says it was sent, in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<u64>,
    /// The local channel that relayed this message, stamped by atmd rather than supplied by the sender.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_channel: Option<ValidId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
}

/// Only a message that came in through the peer door has an origin: the install where it was first stored,
/// that store's id, and the message's number there. This lets a retry be stored once and a reply point across
/// installs. An install starts numbering at 1 again if its store is made anew; without the store id, a receiver
/// would mistake the new store's first messages for ones it already has and drop them.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Origin(Box<OriginFields>);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct OriginFields {
    peer: ValidId,
    store: StoreId,
    number: NonZeroU64,
}

impl Origin {
    pub fn new(peer: ValidId, store: StoreId, number: NonZeroU64) -> Self {
        Self(Box::new(OriginFields {
            peer,
            store,
            number,
        }))
    }

    pub fn peer(&self) -> &ValidId {
        &self.0.peer
    }

    pub fn store(&self) -> &StoreId {
        &self.0.store
    }

    pub fn number(&self) -> NonZeroU64 {
        self.0.number
    }
}

/// A picture sent with a message: which label in the body it is, what kind of file, and how large.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    /// The N of its `[Image #N]` label.
    pub number: u32,
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`: read from the file itself (see `image_type`).
    pub media_type: String,
    pub bytes: u64,
}

/// Metadata for a local attachment kept in the message store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub name: String,
    pub media_type: String,
    pub bytes: u64,
}

/// What kind of picture a file is, from its first bytes: one of the four kinds a message may carry, or `None`.
/// A file's name and what a clipboard calls it are not believed.
pub fn image_type(first: &[u8]) -> Option<&'static str> {
    if first.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if first.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if first.starts_with(b"GIF87a") || first.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if first.starts_with(b"RIFF") && first.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

/// The mark on a stored firing: which schedule, which occasion and which try.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Firing {
    /// `s3`: the schedule's id.
    pub schedule: crate::id::ScheduleId,
    /// Who the schedule is for: its turn's answer and notices are addressed here (history only for itself).
    #[serde(rename = "for")]
    pub for_: Address,
    /// The occasion, in milliseconds since the Unix epoch.
    pub due: u64,
    /// 1 for the first try, 2 and 3 for the retries.
    #[serde(rename = "try")]
    pub attempt: u32,
    /// The same check result on every try of this occasion, if there was a check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<FiringCheck>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiringCheck {
    pub command: String,
    pub result: CheckResult,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub exit: CheckExit,
    pub stdout: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stderr: String,
    #[serde(default)]
    pub cut: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CheckExit {
    Exited { code: i32 },
    TimedOut,
    CouldNotRun { why: String },
}

impl CheckResult {
    /// Standard error alone is not a finding when the command exits successfully.
    pub fn quiet(&self) -> bool {
        self.exit == (CheckExit::Exited { code: 0 }) && self.stdout.is_empty() && !self.cut
    }

    pub fn unavailable(why: impl Into<String>) -> Self {
        Self {
            exit: CheckExit::CouldNotRun { why: why.into() },
            stdout: String::new(),
            stderr: String::new(),
            cut: false,
        }
    }
}

impl Message {
    /// The number in the id: 17 for `m17`.
    pub fn number(&self) -> u64 {
        self.id.number()
    }

    /// The install whose message was received. A local delivery notice has a remote routing address,
    /// but no origin: its text came from this daemon, not from the peer.
    pub fn received_peer(&self) -> Option<&ValidId> {
        self.origin.as_ref().map(Origin::peer)
    }

    /// Every original this answers or follows up, with the conversation anchor first.
    pub fn answer_ids(&self) -> impl Iterator<Item = &MessageId> {
        self.reply_to.iter().chain(&self.also_answers)
    }

    /// A typed request can get a turn's final text back. FYIs, notices and final texts do not ask for one,
    /// so nothing bounces between two agents by accident.
    pub fn wants_answer(&self) -> bool {
        !self.fyi && !self.notice && !self.final_text && !self.withdrawn
    }

    /// A self-schedule's final text and notices are stored in the seat's history without a recipient.
    /// They use the seat's address for history, but must never be offered to the seat.
    pub fn history_only(&self) -> bool {
        (self.final_text || self.notice)
            && matches!(self.to, Address::Agent(_))
            && self.from == self.to
    }

    /// Delivered as a blocker: its sender typed --blocker, or it answers a message whose sender did. `blocker`
    /// is only ever the sender's own, so one step back is the whole rule and urgency goes no further down a
    /// thread. `about`: the message `reply_to` names, if the store has it.
    pub fn urgent(&self, about: Option<&Message>) -> bool {
        !self.fyi
            && (self.blocker
                || (self.reply_to.is_some()
                    && about.is_some_and(|about| about.to == self.from && about.blocker)))
    }

    /// A person's slash command (`/clear`, `/model sonnet`): no images, and the whole body, trimmed, is one line
    /// starting with `/`. It goes to the harness as its own turn, as the bare text. An agent's message is never one.
    pub fn command(&self) -> Option<&str> {
        (self.wants_answer()
            && self.firing.is_none()
            && self.images.is_empty()
            && matches!(self.from, Address::Person(_)))
        .then(|| slash_line(&self.body))
        .flatten()
    }

    /// Who a turn this message starts answers, and who hears if it is never answered: the sender, or for a
    /// firing the schedule's `for`.
    pub fn answer_to(&self) -> &Address {
        match &self.firing {
            Some(firing) => &firing.for_,
            None => &self.from,
        }
    }

    /// The two sides of the conversation it is in: the sender and the recipient, or for a firing the seat and
    /// the schedule's `for`.
    fn sides(&self) -> (&Address, &Address) {
        (self.answer_to(), &self.to)
    }

    /// It is in the conversation between `a` and `b`, either way round.
    pub fn between(&self, a: &Address, b: &Address) -> bool {
        let (x, y) = self.sides();
        (x == a && y == b) || (x == b && y == a)
    }

    /// `a` sent it, received it, or is a side of its conversation.
    pub fn involves(&self, a: &Address) -> bool {
        let (x, y) = self.sides();
        &self.from == a || x == a || y == a
    }

    /// The other side from `me`, where a message pointing at this one goes: for a firing, the seat from the
    /// schedule's `for` and its setter, and `for` from the seat.
    pub fn other_side(&self, me: &Address) -> &Address {
        let (x, y) = self.sides();
        if x == me && y != me {
            y
        } else if y == me {
            x
        } else {
            y
        }
    }
}

/// The shape of a bare slash command, independent of who sent it.
pub fn slash_line(body: &str) -> Option<&str> {
    let body = body.trim();
    (body.starts_with('/') && !body.contains(['\n', '\r'])).then_some(body)
}

/// A message before the store gives it an id and an arrival time.
#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    pub from: Address,
    pub to: Address,
    pub body: String,
    pub reply_to: Option<MessageId>,
    pub blocker: bool,
    pub fyi: bool,
    pub notice: bool,
    pub final_text: bool,
    pub firing: Option<Firing>,
    pub sent_at: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(name: &str) -> Address {
        Address::Agent(name.into())
    }

    fn message(id: &str, from: Address, to: Address) -> Message {
        Message {
            firing: None,
            id: id.parse().unwrap(),
            from,
            to,
            body: "hi".into(),
            reply_to: None,
            also_answers: Vec::new(),
            edits: None,
            withdrawn: false,
            blocker: false,
            fyi: false,
            notice: false,
            final_text: false,
            images: Vec::new(),
            files: Vec::new(),
            at: 1,
            sent_at: None,
            via_channel: None,
            origin: None,
        }
    }

    #[test]
    fn message_helpers() {
        let person = Address::Person("ada".into());
        let m = message("m17", person.clone(), agent("reviewer"));
        assert_eq!(m.number(), 17);
        assert!(m.wants_answer());

        let follow_up = Message {
            reply_to: Some("m17".parse().unwrap()),
            ..message("m18", agent("reviewer"), person.clone())
        };
        assert!(follow_up.wants_answer());
        let final_text = Message {
            final_text: true,
            ..follow_up.clone()
        };
        assert!(!final_text.wants_answer());
        let notice = Message {
            notice: true,
            ..message("m19", agent("reviewer"), person.clone())
        };
        assert!(!notice.wants_answer());

        assert!(m.between(&person, &agent("reviewer")));
        assert!(m.between(&agent("reviewer"), &person));
        assert!(!m.between(&person, &agent("chief")));
        assert!(!m.between(&person, &person));

        assert!(m.involves(&person));
        assert!(m.involves(&agent("reviewer")));
        assert!(!m.involves(&agent("chief")));
    }

    #[test]
    fn only_a_persons_one_line_slash_body_is_a_command() {
        let person = Address::Person("p".into());
        let mut m = message("m1", person.clone(), agent("a"));
        m.body = "  /compact keep the plan \n".into();
        assert_eq!(m.command(), Some("/compact keep the plan"));
        m.body = "/clear\nand more".into();
        assert_eq!(m.command(), None);
        m.body = "please /clear".into();
        assert_eq!(m.command(), None);
        m.body = "/clear".into();
        m.from = agent("b");
        assert_eq!(m.command(), None);
        m.from = person;
        m.notice = true;
        assert_eq!(m.command(), None);
    }

    #[test]
    fn a_remote_person_is_a_conversation_side_but_not_a_command_sender() {
        let local = Address::Person("ada".into());
        let remote = Address::parse_wire("@ada@south").unwrap();
        let recipient = agent("reviewer");
        let mut m = message("m1", local.clone(), recipient.clone());
        m.body = "/clear".into();
        assert_eq!(m.command(), Some("/clear"));

        m.from = remote.clone();
        assert_eq!(m.command(), None);
        assert!(m.between(&remote, &recipient) && m.between(&recipient, &remote));
        assert!(!m.between(&local, &recipient));
        assert!(m.involves(&remote) && m.involves(&recipient));
        assert!(!m.involves(&local));
        assert_eq!(m.other_side(&recipient), &remote);
        assert_eq!(m.other_side(&remote), &recipient);
        assert_eq!(m.answer_to(), &remote);
    }

    #[test]
    fn urgent_is_the_senders_blocker_or_an_answer_to_one() {
        let person = Address::Person("ada".into());
        // reviewer asks Ada m1; Ada's m2 points at it.
        let asked = |blocker| Message {
            blocker,
            ..message("m1", agent("reviewer"), person.clone())
        };
        let pointing = |blocker| Message {
            reply_to: Some("m1".parse().unwrap()),
            blocker,
            ..message("m2", person.clone(), agent("reviewer"))
        };
        assert!(asked(true).urgent(None));
        assert!(!asked(false).urgent(None));
        // An answer to a blocker is urgent; to a plain message only by its own --blocker.
        assert!(pointing(false).urgent(Some(&asked(true))));
        assert!(!pointing(false).urgent(Some(&asked(false))));
        assert!(pointing(true).urgent(Some(&asked(false))));
        assert!(!pointing(false).urgent(None));
        // A follow-up of the sender's own blocker is not an answer to it.
        let own = Message {
            blocker: true,
            ..message("m1", person.clone(), agent("reviewer"))
        };
        assert!(!pointing(false).urgent(Some(&own)));
    }

    #[test]
    fn message_json_uses_address_strings() {
        let m = message("m1", Address::Person("ada".into()), agent("reviewer"));
        let json = serde_json::to_value(&m).unwrap();
        assert_eq!(json["from"], "@ada");
        assert_eq!(json["to"], "reviewer");
        let back: Message = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back, m);

        // A line stored before `final_text` existed reads as typed.
        let mut old = json;
        old.as_object_mut().unwrap().remove("final_text");
        let back: Message = serde_json::from_value(old).unwrap();
        assert!(!back.final_text);
        // An ordinary message's line has no firing in it.
        assert!(serde_json::to_value(&m).unwrap().get("firing").is_none());
    }

    #[test]
    fn a_firing_is_between_the_seat_and_its_for() {
        let person = Address::Person("ada".into());
        let seat = agent("assistant");
        let firing = |from: Address, for_: Address| Message {
            firing: Some(Firing {
                schedule: "s3".parse().unwrap(),
                for_,
                due: 7,
                attempt: 1,
                check: None,
            }),
            ..message("m40", from, seat.clone())
        };
        // Set by the seat for the person: never shown as from the person, yet in their conversation.
        let m = firing(seat.clone(), person.clone());
        assert_eq!(m.answer_to(), &person);
        assert!(m.between(&person, &seat));
        assert!(!m.between(&seat, &seat));
        assert!(m.involves(&person) && m.involves(&seat));
        assert!(!m.involves(&agent("chief")));
        assert_eq!(m.other_side(&seat), &person);
        assert_eq!(m.other_side(&person), &seat);
        assert!(m.wants_answer());
        // Set by a person for an agent: in the seat's conversation with that agent; the setter may still see it.
        let m = firing(person.clone(), agent("reviewer"));
        assert_eq!(m.answer_to(), &agent("reviewer"));
        assert!(m.between(&agent("reviewer"), &seat));
        assert!(!m.between(&person, &seat));
        assert!(m.involves(&person));
        assert_eq!(m.other_side(&person), &seat);
        assert_eq!(m.other_side(&seat), &agent("reviewer"));
        let json = serde_json::to_value(&m).unwrap();
        assert_eq!(
            json["firing"],
            serde_json::json!({"schedule": "s3", "for": "reviewer", "due": 7, "try": 1})
        );
        let back: Message = serde_json::from_value(json).unwrap();
        assert_eq!(back, m);
    }
    #[test]
    fn a_pictures_kind_is_read_from_its_first_bytes() {
        assert_eq!(
            image_type(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"),
            Some("image/png")
        );
        assert_eq!(
            image_type(b"\xff\xd8\xff\xe0\0\x10JFIF"),
            Some("image/jpeg")
        );
        assert_eq!(image_type(b"GIF89a\x01\0\x01\0"), Some("image/gif"));
        assert_eq!(image_type(b"GIF87a\x01\0\x01\0"), Some("image/gif"));
        assert_eq!(image_type(b"RIFF\x24\0\0\0WEBPVP8 "), Some("image/webp"));
        // A sound file is RIFF too; text, a vector drawing and a cut-off header are no picture.
        assert_eq!(image_type(b"RIFF\x24\0\0\0WAVEfmt "), None);
        assert_eq!(image_type(b"<svg xmlns="), None);
        assert_eq!(image_type(b"\x89PNG"), None);
        assert_eq!(image_type(b""), None);
    }

    #[test]
    fn a_message_stored_before_pictures_or_edits_has_neither() {
        let old = r#"{"id":"m1","from":"@me","to":"a","body":"x","reply_to":null,"blocker":false,"notice":false,"at":5}"#;
        let m: Message = serde_json::from_str(old).unwrap();
        assert!(m.images.is_empty());
        assert!(m.edits.is_none() && !m.withdrawn);
        // These absent fields are still omitted when writing the message.
        assert!(!serde_json::to_string(&m).unwrap().contains("images"));
        let with = r#"{"id":"m2","from":"@me","to":"a","body":"[Image #1]","reply_to":null,"blocker":false,"notice":false,"images":[{"number":1,"media_type":"image/png","bytes":245760}],"at":5}"#;
        let m: Message = serde_json::from_str(with).unwrap();
        let image = Image {
            number: 1,
            media_type: "image/png".into(),
            bytes: 245_760,
        };
        assert_eq!(m.images, [image]);
        let again: Message = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(again, m);
    }
}
