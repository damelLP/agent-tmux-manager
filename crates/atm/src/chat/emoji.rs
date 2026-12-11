//! GitHub shortcodes offered at the writing cursor. Nothing about this needs a terminal or nvim.

use super::text::width;

/// A property of the table (tested below), not a draft limit. It lets even the first long miss skip the table.
const LONGEST_SHORTCODE: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Item {
    pub glyph: &'static str,
    pub name: &'static str,
}

#[derive(Debug)]
pub(super) struct Offer {
    pub erase: usize,
    first: Item,
    rest: Vec<Item>,
}

impl Offer {
    pub fn items(&self) -> impl DoubleEndedIterator<Item = &Item> {
        std::iter::once(&self.first).chain(&self.rest)
    }

    pub fn len(&self) -> usize {
        1 + self.rest.len()
    }
}

/// What writing offers, based only on the draft and its byte cursor. Prefixes win over later words.
pub(super) fn offer(text: &str, cursor: usize, writing: bool) -> Option<Offer> {
    let name = name_at(text, cursor, writing)?;
    if name.len() < 2 {
        return None;
    }
    let query = name.to_ascii_lowercase();
    let mut items = Vec::new();
    let mut later = Vec::new();
    for emoji in emojis::iter() {
        let (target, name) = if let Some(name) = emoji.shortcodes().find(|s| s.starts_with(&query))
        {
            (&mut items, name)
        } else if let Some(name) = emoji
            .shortcodes()
            .find(|s| s.split('_').skip(1).any(|word| word.starts_with(&query)))
        {
            (&mut later, name)
        } else {
            continue;
        };
        if let Some(glyph) = plain(emoji) {
            target.push(Item { glyph, name });
        }
    }
    items.extend(later);
    let mut items = items.into_iter();
    Some(Offer {
        erase: name.len() + 1,
        first: items.next()?,
        rest: items.collect(),
    })
}

/// What a closing colon would take, or None to type it as usual.
pub(super) fn exact(text: &str, cursor: usize, writing: bool) -> Option<(usize, &'static str)> {
    let name = name_at(text, cursor, writing)?;
    let glyph = plain(emojis::get_by_shortcode(&name.to_ascii_lowercase())?)?;
    Some((name.len() + 1, glyph))
}

fn plain(emoji: &'static emojis::Emoji) -> Option<&'static str> {
    let glyph = emoji.as_str();
    (glyph.chars().count() == 1 && width(glyph) == 2).then_some(glyph)
}

fn name_at(text: &str, cursor: usize, writing: bool) -> Option<&str> {
    if !writing {
        return None;
    }
    let (before, _) = text.split_at_checked(cursor)?;
    let mut chars = before.char_indices().rev();
    let mut len = 0;
    while let Some((at, ch)) = chars.next() {
        if ch == ':' && len > 0 {
            if chars
                .next()
                .is_some_and(|(_, ch)| !matches!(ch, ' ' | '\n'))
            {
                return None;
            }
            return before.split_at_checked(at + 1).map(|(_, name)| name);
        }
        if len == LONGEST_SHORTCODE
            || !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '+' | '-'))
        {
            return None;
        }
        len += 1;
    }
    None
}

/// Just the selection. The caller compares offers on either side of an edit; none is kept here.
#[derive(Debug, Default)]
pub(super) struct Pick(usize);

impl Pick {
    /// Whether an edit needs to track the pick, even if its stored position no longer fits.
    pub fn is_default(&self) -> bool {
        self.0 == 0
    }

    /// Read the pick against this offer; a position past the end picks the first item.
    pub fn at<'a>(&self, offer: &'a Offer) -> (usize, &'a Item) {
        self.0
            .checked_sub(1)
            .and_then(|index| offer.rest.get(index))
            .map_or((0, &offer.first), |item| (self.0, item))
    }

    pub fn step(&mut self, offer: &Offer, back: bool) {
        let (at, _) = self.at(offer);
        let count = offer.len();
        self.0 = if back {
            at.checked_sub(1).unwrap_or(count - 1)
        } else if at + 1 < count {
            at + 1
        } else {
            0
        };
    }

    pub fn after(&mut self, before: &Offer, after: Option<&Offer>) {
        if after.is_none_or(|after| before.items().ne(after.items())) {
            self.0 = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(text: &str) -> Vec<Item> {
        offer(text, text.len(), true)
            .unwrap()
            .items()
            .copied()
            .collect()
    }

    #[test]
    fn trigger_is_a_name_at_the_writing_cursor() {
        for text in [":musc", "hello :musc", "line\n:musc", ":MUSC"] {
            assert_eq!(
                items(text).first(),
                Some(&Item {
                    glyph: "💪",
                    name: "muscle"
                }),
                "{text:?}"
            );
            assert!(offer(text, text.len(), false).is_none());
        }
        for text in [
            "10:30",
            "note:todo",
            "http://x",
            ":)",
            ":D",
            ":q",
            ":qa",
            "musc",
            "\t:musc",
            "::musc",
            ":no_matching_emoji_name",
            ":musc ",
        ] {
            assert!(offer(text, text.len(), true).is_none(), "{text:?}");
        }
        for text in [":+1", ":100", ":musical_", ":e-ma"] {
            assert!(!items(text).is_empty());
        }
    }

    #[test]
    fn offer_reads_only_up_to_a_valid_byte_cursor() {
        let text = "é 💪 :musc more text";
        let at = "é 💪 :musc".len();
        let offered = offer(text, at, true).unwrap();
        assert_eq!(offered.erase, 5);
        assert_eq!(offered.first.name, "muscle");
        assert!(offer(text, 1, true).is_none());
        assert!(offer(text, text.len() + 1, true).is_none());
    }

    #[test]
    fn prefixes_precede_later_words_and_aliases_do_not_duplicate_a_glyph() {
        let offered = items(":mus");
        assert_eq!(
            offered
                .iter()
                .take(3)
                .map(|item| item.name)
                .collect::<Vec<_>>(),
            ["muscle", "mushroom", "musical_score"]
        );
        let offered = items(":heart");
        assert!(offered.iter().any(|item| !item.name.starts_with("heart")));
        let prefix_count = offered
            .iter()
            .take_while(|item| item.name.starts_with("heart"))
            .count();
        assert!(prefix_count > 0);
        assert!(offered
            .iter()
            .skip(prefix_count)
            .all(|item| !item.name.starts_with("heart")
                && item
                    .name
                    .split('_')
                    .skip(1)
                    .any(|word| word.starts_with("heart"))));
        assert_eq!(
            offered.len(),
            offered
                .iter()
                .map(|item| item.glyph)
                .collect::<std::collections::HashSet<_>>()
                .len()
        );
    }

    #[test]
    fn exact_before_a_closing_colon_and_only_plain_emoji() {
        for (text, result) in [
            (":muscle", Some((7, "💪"))),
            ("line\n:TADA", Some((5, "🎉"))),
            (":+1", Some((3, "👍"))),
            (":musc", None),
            (":heart", None),
            (":us", None),
            (":family_man_woman_girl_boy", None),
            ("word:muscle", None),
        ] {
            assert_eq!(exact(text, text.len(), true), result, "{text:?}");
            assert!(exact(text, text.len(), false).is_none());
        }
        assert_eq!(
            exact("é :muscle rest", "é :muscle".len(), true),
            Some((7, "💪"))
        );
        for item in items(":heart") {
            assert_eq!(item.glyph.chars().count(), 1);
            assert_eq!(super::super::text::width(item.glyph), 2);
        }
    }

    #[test]
    fn a_name_straight_after_a_backtick_stays_literal() {
        for text in ["`:tada", "say `:tada"] {
            assert!(offer(text, text.len(), true).is_none(), "{text:?}");
            assert!(exact(text, text.len(), true).is_none(), "{text:?}");
        }
    }

    #[test]
    fn the_scanner_bound_is_exactly_the_longest_shortcode() {
        assert_eq!(
            emojis::iter()
                .flat_map(|emoji| emoji.shortcodes())
                .map(str::len)
                .max(),
            Some(LONGEST_SHORTCODE)
        );
    }

    #[test]
    fn unsupported_characters_and_oversized_names_are_not_offered() {
        for text in [
            ":é",
            ":мус",
            ":muscé",
            ":mu\u{301}sc",
            ":🚀",
            ":עברית",
            ":mu🚀sc",
        ] {
            assert!(offer(text, text.len(), true).is_none(), "{text:?}");
            assert!(exact(text, text.len(), true).is_none());
        }
        let text = format!(":{}", "a".repeat(100_000));
        assert!(offer(&text, text.len(), true).is_none());
        assert!(exact(&text, text.len(), true).is_none());
    }

    #[test]
    fn pick_wraps_and_resets_when_the_items_not_just_the_text_change() {
        let first = offer(":mus", 4, true).unwrap();
        let same = offer("hi :MUS", 7, true).unwrap();
        assert!(first.len() > 1);
        let other = offer(":ta", 3, true).unwrap();
        let mut pick = Pick::default();
        pick.step(&first, true);
        assert_eq!(pick.at(&first).0, first.len() - 1);
        pick.after(&first, Some(&same));
        assert_eq!(pick.at(&same).0, first.len() - 1);
        pick.step(&same, false);
        assert_eq!(pick.at(&same).0, 0);
        pick.step(&first, false);
        pick.after(&first, Some(&other));
        assert_eq!(pick.at(&other).0, 0);
        pick.step(&other, false);
        pick.after(&other, None);
        assert!(pick.is_default());
    }

    #[test]
    fn stepping_a_stale_pick_starts_at_the_first_item() {
        let long = offer(":heart", 6, true).unwrap();
        let short = offer(":mus", 4, true).unwrap();
        assert!(long.len() > short.len() && short.len() > 1);
        let mut pick = Pick::default();
        pick.step(&long, false);
        assert_eq!(
            pick.at(&short).0,
            1,
            "a position that still fits stays picked"
        );
        for (back, expected) in [(false, 1), (true, short.len() - 1)] {
            let mut pick = Pick(long.len() - 1);
            assert_eq!(pick.at(&short), (0, &short.first));
            pick.step(&short, back);
            assert_eq!(pick.at(&short).0, expected);
        }
    }
}
