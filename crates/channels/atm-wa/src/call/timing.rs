//! Privacy-safe timing for confirmed utterances, matched to replies using ATM message IDs.

use std::collections::BTreeMap;

use tokio::time::Instant;

use crate::atm::MessageId;

#[derive(Clone, Copy)]
pub(super) struct Sample {
    pub speech_end: Instant,
    pub detected: Instant,
    pub requested: Option<Instant>,
    pub transcript: Option<Instant>,
    pub reply: Option<ReplyMarks>,
}

#[derive(Clone, Copy)]
pub(super) struct ReplyMarks {
    pub received: Instant,
    pub ready: Option<Instant>,
    pub played: Option<Instant>,
}

// Benchmark-only reference for locating chunk boundaries in decoded peer audio.
#[cfg(test)]
pub(super) struct Piece {
    pub handed_off: Instant,
    pub pcm: std::sync::Arc<[i16]>,
}

#[derive(Clone, Default)]
pub(super) struct Reporter {
    #[cfg(test)]
    pub samples: Option<tokio::sync::mpsc::UnboundedSender<Sample>>,
    #[cfg(test)]
    pub pieces: Option<tokio::sync::mpsc::UnboundedSender<Piece>>,
}

pub(super) struct Turn {
    sample: Sample,
    discarded: bool,
    #[cfg(test)]
    samples: Option<tokio::sync::mpsc::UnboundedSender<Sample>>,
}

impl Reporter {
    pub(super) fn turn(&self, speech_end: Instant, detected: Instant) -> Turn {
        Turn {
            discarded: false,
            sample: Sample {
                speech_end,
                detected,
                requested: None,
                transcript: None,
                reply: None,
            },
            #[cfg(test)]
            samples: self.samples.clone(),
        }
    }
}

impl Turn {
    pub(super) fn discard(mut self) {
        self.discarded = true;
    }

    pub(super) fn requested(&mut self, at: Instant) {
        self.sample.requested = Some(at);
    }

    pub(super) fn transcript(&mut self, at: Instant) {
        self.sample.transcript = Some(at);
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if self.discarded {
            return; // Only independent caller turns should emit timing.
        }
        let sample = self.sample;
        let marks = sample.reply;
        let ms = |instant: Option<Instant>| {
            instant.map_or_else(
                || "-".into(),
                |at| (at - sample.speech_end).as_millis().to_string(),
            )
        };
        eprintln!(
            "atm-wa: call: turn_timing detected_ms={} whisper_start_ms={} transcript_ms={} reply_ms={} audio_ready_ms={} first_frame_ms={}",
            ms(Some(sample.detected)),
            ms(sample.requested),
            ms(sample.transcript),
            ms(marks.map(|mark| mark.received)),
            ms(marks.and_then(|mark| mark.ready)),
            ms(marks.and_then(|mark| mark.played)),
        );
        #[cfg(test)]
        if let Some(tx) = &self.samples {
            let _ = tx.send(sample);
        }
    }
}

pub(super) struct Reply {
    answers: Vec<MessageId>,
    marks: ReplyMarks,
    turns: Vec<Turn>,
    finished: bool,
}

impl Reply {
    pub(super) fn new(answers: impl IntoIterator<Item = MessageId>) -> Self {
        Self {
            answers: answers.into_iter().collect(),
            marks: ReplyMarks {
                received: Instant::now(),
                ready: None,
                played: None,
            },
            turns: Vec::new(),
            finished: false,
        }
    }

    pub(super) fn answers(&self, id: MessageId) -> bool {
        self.answers.contains(&id)
    }

    fn attach(&mut self, mut turn: Turn) {
        turn.sample.reply = Some(self.marks);
        if !self.finished {
            self.turns.push(turn);
        }
    }

    pub(super) fn ready(&mut self) {
        self.marks.ready = Some(Instant::now());
        for turn in &mut self.turns {
            turn.sample.reply = Some(self.marks);
        }
    }
}

#[derive(Default)]
pub(super) struct Replies {
    waiting: BTreeMap<MessageId, Turn>,
    // ATM can publish a reply before `atm send` prints the ID of the utterance.
    // Hold only timing data until that send completes, without deferring playback.
    early: Vec<Reply>,
}

impl Replies {
    pub(super) fn received(&mut self, reply: &mut Reply) {
        for id in &reply.answers {
            if let Some(mut turn) = self.waiting.remove(id) {
                turn.sample.reply = Some(reply.marks);
                reply.turns.push(turn);
            }
        }
    }

    pub(super) fn finished(&mut self, mut reply: Reply, played: bool, sending: bool) {
        reply.finished = true;
        if played {
            reply.marks.played = Some(Instant::now());
        }
        for mut turn in reply.turns.drain(..) {
            turn.sample.reply = Some(reply.marks);
            drop(turn); // Emit once at first playout (or failure), not once per chunk.
        }
        if sending && !reply.answers.is_empty() {
            self.early.push(reply);
        }
    }

    pub(super) fn sent(
        &mut self,
        id: Option<MessageId>,
        turn: Turn,
        pending: Option<&mut Reply>,
    ) -> Option<Instant> {
        let played = id.and_then(|id| {
            self.early
                .iter()
                .filter(|reply| reply.answers(id))
                .filter_map(|reply| reply.marks.played)
                .min()
        });
        if let Some(id) = id {
            if let Some(reply) = self
                .early
                .iter_mut()
                .chain(pending)
                .find(|reply| reply.answers(id))
            {
                reply.attach(turn);
            } else {
                self.waiting.insert(id, turn);
            }
        }
        self.early.clear();
        played
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[tokio::test(start_paused = true)]
    async fn matches_early_playout_by_id_not_reply_order_and_keeps_partial_timings() {
        let id = |id| MessageId::parse(id).unwrap();
        let (tx, mut samples) = mpsc::unbounded_channel();
        let reporter = Reporter {
            samples: Some(tx),
            ..Reporter::default()
        };
        let now = Instant::now();
        let mut waiting = Replies::default();
        waiting.sent(Some(id("m1")), reporter.turn(now, now), None);
        for answers in [vec![], vec![id("m3")], vec![id("m2")]] {
            let mut reply = Reply::new(answers);
            waiting.received(&mut reply);
            reply.ready();
            waiting.finished(reply, true, true);
        }
        assert!(samples.try_recv().is_err());
        waiting.sent(Some(id("m2")), reporter.turn(now, now), None);
        assert!(samples.try_recv().unwrap().reply.unwrap().played.is_some());
        assert!(samples.try_recv().is_err());
        drop(waiting); // Call ended before the agent ever answered m1.
        assert!(samples.try_recv().unwrap().reply.is_none());
        assert!(samples.try_recv().is_err());
    }
}
