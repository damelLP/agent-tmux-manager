use std::{
    borrow::Cow,
    collections::VecDeque,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use jiff::tz::TimeZone;
use whatsapp_rust::{
    Jid, Server, Timestamp,
    prelude::MessageExt,
    types::{
        message::{EditAttribute, MessageInfo, MessageSource},
        wire_enums::StanzaMessageType,
    },
    waproto::whatsapp::{
        Message,
        message::{AudioMessage, PollUpdateMessage},
    },
};

use crate::attachment::Attachment;

const LATE_AFTER: Duration = Duration::from_secs(120);
const RECENT_ID_LIMIT: usize = 512;

pub enum Inbound<'m> {
    Text(&'m str),
    Voice(&'m AudioMessage),
    File(Attachment<'m>),
    PollVote(&'m PollUpdateMessage),
}

pub fn classify<'i, 'm>(
    info: &'i MessageInfo,
    message: &'m Message,
    voice_enabled: bool,
) -> Result<(&'i str, Inbound<'m>), &'static str> {
    let source = &info.source;
    if source.is_from_me {
        return Err("own send");
    }
    if source.is_group || info.is_status_stanza || source.broadcast_list_owner.is_some() {
        return Err("not a direct chat");
    }
    let sender = sender_number(source).ok_or("not a direct phone-number sender")?;
    if info.edit != EditAttribute::Empty || message.edited_message.is_set() {
        return Err("edit");
    }
    if message.protocol_message.is_set() {
        return Err("not text");
    }
    let body = if let Some(vote) = poll_vote(message) {
        Inbound::PollVote(vote)
    } else if let Some(audio) = voice_enabled.then(|| voice_note(message)).flatten() {
        Inbound::Voice(audio)
    } else if let Some(file) = Attachment::from_message(message) {
        Inbound::File(file)
    } else {
        let extended_text = message.extended_text_message.text.as_deref();
        let text = match info.r#type {
            None | Some(StanzaMessageType::Text) => {
                message.conversation.as_deref().or(extended_text)
            }
            // WhatsApp labels link previews as media, but the body is still text.
            Some(StanzaMessageType::Media) => extended_text,
            _ => None,
        }
        .filter(|text| !text.is_empty())
        .ok_or("not text")?;
        Inbound::Text(text)
    };
    if info.id.is_empty() {
        return Err("missing message id");
    }
    Ok((sender, body))
}

fn poll_vote(mut message: &Message) -> Option<&PollUpdateMessage> {
    while let Some(inner) = message.ephemeral_message.message.as_option() {
        message = inner;
        if message.edited_message.is_set() || message.protocol_message.is_set() {
            return None;
        }
    }
    message.poll_update_message.as_option()
}

fn voice_note(message: &Message) -> Option<&AudioMessage> {
    // Peel only disappearing-chat wrappers, not view-once or edit wrappers.
    let mut body = message;
    while let Some(inner) = body.ephemeral_message.message.as_option() {
        body = inner;
        if body.edited_message.is_set() || body.protocol_message.is_set() {
            return None;
        }
    }
    body.audio_message
        .as_option()
        .filter(|audio| audio.ptt == Some(true) && !message.is_view_once())
}

pub fn mark_late<'m>(
    text: &'m str,
    sent: Timestamp,
    received: Timestamp,
    timezone: &TimeZone,
) -> Cow<'m, str> {
    if received
        .duration_since(sent)
        .is_none_or(|age| age <= LATE_AFTER)
    {
        return Cow::Borrowed(text);
    }
    let (Ok(sent), Ok(received)) = (
        jiff::Timestamp::from_millisecond(sent.as_millis()),
        jiff::Timestamp::from_millisecond(received.as_millis()),
    ) else {
        return Cow::Owned(format!("[sent at unknown time, delivered late] {text}"));
    };
    let sent = sent.to_zoned_datetime(timezone.clone());
    let format = if sent.date() == received.to_zoned_datetime(timezone.clone()).date() {
        "%H:%M"
    } else {
        "%Y-%m-%d %H:%M"
    };
    Cow::Owned(format!(
        "[sent {}, delivered late] {text}",
        sent.strftime(format)
    ))
}

pub struct RecentMessages {
    file: PathBuf,
    ids: VecDeque<String>,
}

impl RecentMessages {
    pub fn load(state_dir: &Path) -> Result<Self> {
        let file = state_dir.join("whatsapp-recent.json");
        let mut ids: VecDeque<String> = match fs::read(&file) {
            Ok(contents) => serde_json::from_slice(&contents)
                .map_err(|_| anyhow::anyhow!("invalid WhatsApp recent message IDs"))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => VecDeque::new(),
            Err(error) => return Err(error).context("read WhatsApp recent message IDs"),
        };
        ids.drain(..ids.len().saturating_sub(RECENT_ID_LIMIT));
        Ok(Self { file, ids })
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids.iter().any(|seen| seen == id)
    }

    pub fn record(&mut self, id: &str) -> Result<()> {
        if self.contains(id) {
            return Ok(());
        }
        if self.ids.len() == RECENT_ID_LIMIT {
            self.ids.pop_front();
        }
        self.ids.push_back(id.to_owned());
        crate::state::write_atomic(&self.file, &serde_json::to_vec(&self.ids)?)
            .context("save WhatsApp recent message IDs")
    }
}

fn sender_number(source: &MessageSource) -> Option<&str> {
    fn bare(jid: &Jid) -> bool {
        jid.agent == 0 && jid.device == 0 && jid.integrator == 0
    }

    let sender = &source.sender;
    if sender.to_non_ad() != source.chat {
        return None;
    }
    let pn = match (sender.server, &source.sender_alt) {
        (Server::Pn, None) => sender,
        (Server::Pn, Some(lid)) if lid.server == Server::Lid && bare(lid) => sender,
        (Server::Lid, Some(pn)) if pn.server == Server::Pn && bare(pn) => pn,
        _ => return None,
    };
    Some(pn.user.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::waproto::whatsapp::{
        ContextInfo,
        message::{ExtendedTextMessage, FutureProofMessage, ImageMessage, VideoMessage},
    };

    fn info(sender: Jid) -> MessageInfo {
        MessageInfo {
            source: MessageSource {
                chat: sender.to_non_ad(),
                sender,
                ..Default::default()
            },
            id: "message-1".into(),
            timestamp: Timestamp::from_secs(100).unwrap(),
            ..Default::default()
        }
    }

    fn filter<'m>(info: &MessageInfo, message: &'m Message) -> Result<&'m str, &'static str> {
        let (number, Inbound::Text(text)) = classify(info, message, false)? else {
            return Err("not text");
        };
        (number == "200")
            .then_some(text)
            .ok_or("sender not allowed")
    }

    #[test]
    fn accepts_pn_and_typed_alternates() {
        let text = Message::default().with_conversation("hello");
        let mut pn = info(Jid::pn("200").with_device(3));
        let mut lid = info(Jid::lid("999"));
        assert_eq!(filter(&pn, &text), Ok("hello"));
        assert!(filter(&lid, &text).is_err());
        lid.source.sender_alt = Some(Jid::pn("200"));
        assert_eq!(filter(&lid, &text), Ok("hello"));
        pn.source.sender_alt = Some(Jid::lid("999"));
        assert_eq!(filter(&pn, &text), Ok("hello"));
        lid.source.sender_alt = Some(Jid::pn("200").with_device(3));
        assert!(filter(&lid, &text).is_err());
        pn.source.sender_alt = Some(Jid::pn("200"));
        assert!(filter(&pn, &text).is_err());
    }

    #[test]
    fn rejects_other_senders_and_chats() {
        let text = Message::default().with_conversation("hello");
        assert!(filter(&info(Jid::pn("300")), &text).is_err());
        let pn = info(Jid::pn("200"));
        let mut group = pn.clone();
        group.source.is_group = true;
        assert!(filter(&group, &text).is_err());
        let mut status = pn.clone();
        status.is_status_stanza = true;
        assert!(filter(&status, &text).is_err());
        assert!(filter(&info(Jid::status_broadcast()), &text).is_err());
        let mut other_chat = pn.clone();
        other_chat.source.chat = Jid::pn("300");
        assert!(filter(&other_chat, &text).is_err());
        other_chat.source.chat = Jid::pn("200").with_device(3);
        assert!(filter(&other_chat, &text).is_err());
        let mut own = pn;
        own.source.is_from_me = true;
        assert!(filter(&own, &text).is_err());
    }

    #[test]
    fn takes_quoted_reply_text_but_not_media_or_edits() {
        let mut pn = info(Jid::pn("200"));
        let mut context = ContextInfo::default();
        context.quoted_message = Message::default().with_conversation("old text").into();
        let mut extended = ExtendedTextMessage::default().with_text("my reply");
        extended.context_info = context.into();
        let mut quoted_reply = Message::default();
        quoted_reply.extended_text_message = extended.into();
        assert_eq!(filter(&pn, &quoted_reply), Ok("my reply"));
        let mut media = Message::default();
        media.image_message = ImageMessage::default().with_caption("caption").into();
        assert!(filter(&pn, &media).is_err());
        pn.edit = EditAttribute::MessageEdit;
        assert!(filter(&pn, &quoted_reply).is_err());
    }

    #[test]
    fn accepts_media_link_preview_as_full_text() {
        let mut pn = info(Jid::pn("200"));
        pn.r#type = Some(StanzaMessageType::Media);
        let url = "https://example.com/preview";
        let text = "Read https://example.com/preview when you have time";
        let mut extended = ExtendedTextMessage::default().with_text(text);
        extended.matched_text = Some(url.into());
        let mut message = Message::default();
        message.extended_text_message = extended.into();
        assert_eq!(filter(&pn, &message), Ok(text));
    }

    #[test]
    fn rejects_media_without_attachment_or_nonempty_extended_text() {
        let mut pn = info(Jid::pn("200"));
        pn.r#type = Some(StanzaMessageType::Media);
        let mut message = Message::default();
        assert_eq!(classify(&pn, &message, false).err(), Some("not text"));
        message = message.with_conversation("not extended text");
        assert_eq!(classify(&pn, &message, false).err(), Some("not text"));
        message.extended_text_message = ExtendedTextMessage::default().with_text("").into();
        assert_eq!(classify(&pn, &message, false).err(), Some("not text"));
    }

    #[test]
    fn accepts_only_enabled_direct_push_to_talk_voice_notes_not_view_once() {
        let mut pn = info(Jid::pn("200"));
        pn.r#type = Some(StanzaMessageType::Media);
        let mut audio = AudioMessage::default();
        let mut message = Message::default();
        for ptt in [None, Some(false)] {
            audio.ptt = ptt;
            message.audio_message = audio.clone().into();
            assert!(classify(&pn, &message, true).is_err());
        }
        audio.ptt = Some(true);
        audio.seconds = Some(62);
        message.audio_message = audio.clone().into();
        assert!(
            matches!(classify(&pn, &message, true), Ok(("200", Inbound::Voice(audio))) if audio.seconds == Some(62))
        );
        assert!(classify(&pn, &message, false).is_err());
        let mut group = pn.clone();
        group.source.is_group = true;
        assert!(classify(&group, &message, true).is_err());

        let mut wrapper = FutureProofMessage::default();
        wrapper.message = message.clone().into();
        let mut ephemeral = Message::default();
        ephemeral.ephemeral_message = wrapper.clone().into();
        assert!(matches!(
            classify(&pn, &ephemeral, true),
            Ok((_, Inbound::Voice(_)))
        ));

        let mut view_once = Message::default();
        view_once.view_once_message_v2 = wrapper.into();
        assert!(classify(&pn, &view_once, true).is_err());
        ephemeral.ephemeral_message.as_option_mut().unwrap().message = view_once.into();
        assert!(classify(&pn, &ephemeral, true).is_err());
        audio.view_once = Some(true);
        message.audio_message = audio.into();
        assert!(classify(&pn, &message, true).is_err());
        ephemeral.ephemeral_message.as_option_mut().unwrap().message = message.into();
        assert!(classify(&pn, &ephemeral, true).is_err());
    }

    #[test]
    fn files_require_direct_chat_and_exclude_view_once_images_and_other_media() {
        let mut pn = info(Jid::pn("200"));
        pn.r#type = Some(StanzaMessageType::Media);
        let mut image = Message::default();
        image.image_message = ImageMessage::default().with_caption("caption").into();
        assert!(matches!(
            classify(&pn, &image, false),
            Ok(("200", Inbound::File(_)))
        ));
        let mut group = pn.clone();
        group.source.is_group = true;
        assert!(classify(&group, &image, false).is_err());
        let mut no_id = pn.clone();
        no_id.id = "".into();
        assert!(classify(&no_id, &image, false).is_err());

        let mut wrapper = FutureProofMessage::default();
        wrapper.message = image.clone().into();
        let mut view_once = Message::default();
        view_once.view_once_message_v2 = wrapper.into();
        assert!(classify(&pn, &view_once, false).is_err());
        image.image_message.as_option_mut().unwrap().view_once = Some(true);
        assert!(classify(&pn, &image, false).is_err());
        let mut video = Message::default();
        video.video_message = VideoMessage::default().with_caption("not forwarded").into();
        assert!(classify(&pn, &video, false).is_err());
    }

    #[test]
    fn accepts_offline_text_but_requires_an_id() {
        let mut pn = info(Jid::pn("200"));
        pn.is_offline = true;
        let text = Message::default().with_conversation("hello");
        assert_eq!(filter(&pn, &text), Ok("hello"));
        pn.id = "".into();
        assert_eq!(filter(&pn, &text), Err("missing message id"));
    }

    #[test]
    fn labels_late_text_in_local_time_and_adds_date_across_midnight() {
        let zone = TimeZone::fixed(jiff::tz::offset(2));
        let at = |iso: &str| {
            Timestamp::from_millis(iso.parse::<jiff::Timestamp>().unwrap().as_millisecond())
                .unwrap()
        };
        let received = at("2026-01-03T22:05:00Z"); // 00:05 on Jan 4 locally
        for (sent, expected) in [
            ("2026-01-03T22:05:01Z", "hello"), // clock skew
            ("2026-01-03T22:03:00Z", "hello"), // exactly two minutes
            ("2026-01-03T22:02:59Z", "[sent 00:02, delivered late] hello"),
            (
                "2026-01-03T21:59:00Z",
                "[sent 2026-01-03 23:59, delivered late] hello",
            ),
        ] {
            assert_eq!(mark_late("hello", at(sent), received, &zone), expected);
        }
    }

    #[test]
    fn remembers_only_recent_forwarded_ids_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let mut recent = RecentMessages::load(dir.path()).unwrap();
        assert!(!recent.contains("oldest"));
        recent.record("oldest").unwrap();
        recent.record("oldest").unwrap();
        assert_eq!(recent.ids.len(), 1);
        recent
            .ids
            .extend((1..RECENT_ID_LIMIT).map(|i| format!("id-{i}")));
        recent.record("newest").unwrap();
        let restarted = RecentMessages::load(dir.path()).unwrap();
        assert_eq!(restarted.ids.len(), RECENT_ID_LIMIT);
        assert!(!restarted.contains("oldest"));
        assert!(restarted.contains("id-1"));
        assert!(restarted.contains("newest"));
    }
}
