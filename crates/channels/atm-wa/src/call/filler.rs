use std::sync::Arc;

const CLIPS: [&str; 3] = ["Mm", "Let me see", "One sec"];

#[derive(Default)]
pub(super) struct Fillers {
    clips: [Option<Arc<[i16]>>; CLIPS.len()],
    warm: usize,
    last: Option<usize>,
}

impl Fillers {
    pub(super) fn next_request(&mut self) -> Option<(usize, String)> {
        let index = self.warm;
        let text = CLIPS.get(index)?;
        self.warm += 1;
        Some((index, (*text).to_owned()))
    }

    pub(super) fn cache(&mut self, index: usize, pcm: Vec<i16>) {
        if !pcm.is_empty()
            && let Some(clip) = self.clips.get_mut(index)
        {
            *clip = Some(pcm.into());
        }
    }

    pub(super) fn next_clip(&mut self) -> Option<(&'static str, Arc<[i16]>)> {
        let first = self.last.map_or(0, |last| (last + 1) % CLIPS.len());
        for offset in 0..CLIPS.len() {
            let index = (first + offset) % CLIPS.len();
            if self.last != Some(index)
                && let Some(clip) = self.clips.get(index).and_then(Option::as_ref)
            {
                self.last = Some(index);
                return Some((CLIPS.get(index)?, clip.clone()));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warms_neutral_clips_and_does_not_repeat_if_only_one_is_cached() {
        let mut fillers = Fillers::default();
        assert!(fillers.next_clip().is_none());
        for (index, text) in [(0, "Mm"), (1, "Let me see"), (2, "One sec")] {
            assert_eq!(fillers.next_request(), Some((index, text.into())));
        }
        assert!(fillers.next_request().is_none());
        fillers.cache(0, vec![1]);
        let (text, pcm) = fillers.next_clip().unwrap();
        assert_eq!(text, "Mm");
        assert_eq!(&*pcm, [1]);
        assert!(fillers.next_clip().is_none());
        fillers.cache(1, Vec::new());
        fillers.cache(2, vec![2]);
        for expected in [2, 1, 2, 1] {
            assert_eq!(&*fillers.next_clip().unwrap().1, [expected]);
        }
    }
}
