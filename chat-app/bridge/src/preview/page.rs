//! A bounded head scanner, not an HTML renderer. Only complete title/meta tags yield text.

use super::{guard::MAX_URL, MAX_BODY};

pub(super) const MAX_SITE: usize = 60;
pub(super) const MAX_TITLE: usize = 140;
pub(super) const MAX_DESCRIPTION: usize = 280;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Page {
    pub(crate) site: String,
    pub(crate) title: String,
    pub(crate) description: Option<String>,
    pub(crate) image: Option<String>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Media {
    #[default]
    Html,
    Xhtml,
}

#[derive(Clone, Copy)]
enum Attr {
    TagName,
    BeforeName,
    Name, // Includes white space between the name and its `=`.
    ExpectValue,
    Unquoted,
    Quoted(u8),
}

#[derive(Default)]
enum Token {
    #[default]
    Text,
    Tag {
        start: usize,
        attr: Attr,
    },
    Comment {
        body: usize,
    },
}

struct Raw {
    close: &'static [u8],
    body: usize,
}

#[derive(Default)]
pub(super) struct Tags {
    media: Media,
    cursor: usize,
    token: Token,
    raw: Option<Raw>,
}

enum Tag<'a> {
    Meta(&'a [u8]),
    Title(&'a [u8]),
    End(usize),
}

fn name_end(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'/' | b'>')
}

impl Tags {
    pub(super) fn new(media: Media) -> Self {
        Self {
            media,
            ..Self::default()
        }
    }

    // The caller supplies a growing prefix. Only short markup prefixes are revisited.
    fn next<'a>(&mut self, bytes: &'a [u8]) -> Option<Tag<'a>> {
        while let Some(&b) = bytes.get(self.cursor) {
            let at = self.cursor;
            self.cursor += 1;
            if self.media == Media::Xhtml
                && b == b'['
                && matches!(self.token, Token::Text)
                && self.raw.is_some()
                && bytes.get(..self.cursor)?.ends_with(b"<![CDATA[")
            {
                return Some(Tag::End(self.cursor));
            }
            match &mut self.token {
                Token::Text if b == b'<' => {
                    if let Some(raw) = &self.raw {
                        let tail = bytes.get(at..)?;
                        let common = tail.len().min(raw.close.len());
                        if !tail
                            .get(..common)?
                            .eq_ignore_ascii_case(raw.close.get(..common)?)
                        {
                            continue;
                        }
                        let Some(&after) = tail.get(raw.close.len()) else {
                            self.cursor = at;
                            return None;
                        };
                        if !name_end(after) {
                            continue;
                        }
                    }
                    self.token = Token::Tag {
                        start: at,
                        attr: Attr::TagName,
                    };
                }
                // Don't guess where double-escaped script data (or an XML comment inside
                // raw text) ends. The stream and the final scan stop at the same marker.
                Token::Text
                    if b == b'-'
                        && self.raw.as_ref().is_some_and(|raw| {
                            raw.close == b"</script" || self.media == Media::Xhtml
                        })
                        && bytes.get(..self.cursor)?.ends_with(b"<!--") =>
                {
                    return Some(Tag::End(self.cursor))
                }
                Token::Text => (),
                Token::Comment { body } if b == b'>' => {
                    let content = bytes.get(*body..self.cursor)?;
                    let alternate = content.ends_with(b"--!>");
                    if alternate && self.media == Media::Xhtml {
                        return Some(Tag::End(self.cursor));
                    }
                    let abrupt = self.media == Media::Html && matches!(content, b">" | b"->");
                    if alternate || content.ends_with(b"-->") || abrupt {
                        self.token = Token::Text;
                    }
                }
                Token::Comment { .. } => (),
                Token::Tag { start, attr } => {
                    let markup = bytes.get(*start + 1..self.cursor)?;
                    let declaration = self.media == Media::Xhtml && markup.starts_with(b"!");
                    if self.media == Media::Html
                        && markup.len() == 1
                        && !b.is_ascii_alphabetic()
                        && !matches!(b, b'/' | b'!' | b'?')
                    {
                        // The `<` was text. This byte may itself begin a tag.
                        self.token = Token::Text;
                        self.cursor = at;
                    } else if markup == b"!--" {
                        self.token = Token::Comment { body: self.cursor };
                    } else if matches!(
                        (self.media, markup.first()),
                        (Media::Html, Some(b'!' | b'?')) | (Media::Xhtml, Some(b'?'))
                    ) || (self.media == Media::Html
                        && matches!(markup, [b'/', first, ..] if !first.is_ascii_alphabetic()))
                    {
                        // HTML declarations and malformed end tags end at `>`; XML instructions at `?>`.
                        if b == b'>'
                            && (self.media == Media::Html
                                || bytes.get(*start + 2..at)?.ends_with(b"?"))
                        {
                            self.token = Token::Text;
                        }
                    } else if let Attr::Quoted(delimiter) = *attr {
                        if b == delimiter {
                            *attr = Attr::BeforeName;
                        }
                    } else if matches!(b, b'\'' | b'"') {
                        if !declaration && !matches!(attr, Attr::ExpectValue) {
                            return Some(Tag::End(self.cursor));
                        }
                        *attr = Attr::Quoted(b);
                    } else if declaration && b == b'[' {
                        // Stop before an internal subset. Preserve the full CDATA opener
                        // as the boundary even when the stream splits the marker.
                        if at == *start + 2 {
                            let tail = bytes.get(at..)?;
                            let cdata = b"[CDATA[";
                            if tail.starts_with(cdata) {
                                self.cursor = at + cdata.len();
                            } else if cdata.starts_with(tail) {
                                self.cursor = at;
                                return None;
                            }
                        }
                        return Some(Tag::End(self.cursor));
                    } else if b == b'>' {
                        let start = *start;
                        self.token = Token::Text;
                        if let Some(raw) = self.raw.take() {
                            if raw.close == b"</title" {
                                return Some(Tag::Title(bytes.get(raw.body..start)?));
                            }
                        } else if let Some(tag) = self.tag(bytes.get(start + 1..at)?) {
                            return Some(tag);
                        }
                    } else {
                        *attr = match (*attr, b) {
                            (Attr::Name, b'=') => Attr::ExpectValue,
                            (Attr::ExpectValue, c) if !c.is_ascii_whitespace() => Attr::Unquoted,
                            (Attr::TagName | Attr::Unquoted, c) if c.is_ascii_whitespace() => {
                                Attr::BeforeName
                            }
                            (Attr::TagName | Attr::Name, b'/') if at != *start + 1 => {
                                Attr::BeforeName
                            }
                            (Attr::BeforeName, c) if !c.is_ascii_whitespace() && c != b'/' => {
                                Attr::Name
                            }
                            _ => *attr,
                        };
                    }
                }
            }
        }
        None
    }

    fn tag<'a>(&mut self, inside: &'a [u8]) -> Option<Tag<'a>> {
        let (closing, inside) = inside
            .strip_prefix(b"/")
            .map_or((false, inside), |s| (true, s));
        let n = inside
            .iter()
            .copied()
            .position(name_end)
            .unwrap_or(inside.len());
        let (name, attrs) = inside.split_at_checked(n)?;
        let is = |tag: &[u8]| name.eq_ignore_ascii_case(tag);
        if closing {
            return (is(b"head")
                || (self.media == Media::Html && (is(b"body") || is(b"html") || is(b"br"))))
            .then_some(Tag::End(self.cursor));
        }
        if is(b"meta") {
            return Some(Tag::Meta(attrs));
        }
        for (name, close) in [
            (&b"title"[..], &b"</title"[..]),
            (b"script", b"</script"),
            (b"style", b"</style"),
        ] {
            if is(name) {
                if !(self.media == Media::Xhtml && inside.ends_with(b"/")) {
                    self.raw = Some(Raw {
                        close,
                        body: self.cursor,
                    });
                }
                return None;
            }
        }
        // A non-head start tag implicitly closes an HTML head, even without `</head>`.
        let end = match self.media {
            Media::Html => ![
                &b"html"[..],
                b"head",
                b"link",
                b"base",
                b"basefont",
                b"bgsound",
            ]
            .into_iter()
            .any(is),
            Media::Xhtml => is(b"body") || is(b"template") || is(b"noscript"),
        };
        end.then_some(Tag::End(self.cursor))
    }

    pub(super) fn end(&mut self, prefix: &[u8]) -> Option<usize> {
        while let Some(tag) = self.next(prefix) {
            if let Tag::End(at) = tag {
                return Some(at);
            }
        }
        None
    }
}

fn meta(mut attrs: &str) -> Option<(&str, &str)> {
    let (mut property, mut name, mut content) = (None, None, None);
    loop {
        attrs = attrs.trim_ascii_start();
        let n = attrs
            .find(|c: char| c.is_ascii_whitespace() || matches!(c, '=' | '/'))
            .unwrap_or(attrs.len());
        let (key, rest) = attrs.split_at_checked(n)?;
        if key.is_empty() {
            break;
        }
        attrs = rest.trim_ascii_start();
        let Some(rest) = attrs.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_ascii_start();
        let (value, rest) = match rest.chars().next()? {
            quote @ ('\'' | '"') => rest.get(1..)?.split_once(quote)?,
            _ => rest.split_at_checked(
                rest.find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(rest.len()),
            )?,
        };
        attrs = rest;
        for (attr, slot) in [
            ("property", &mut property),
            ("name", &mut name),
            ("content", &mut content),
        ] {
            if key.eq_ignore_ascii_case(attr) {
                slot.get_or_insert(value);
                break;
            }
        }
    }
    property.or(name).zip(content)
}

fn entity(rest: &str) -> Option<(char, &str)> {
    let end = rest.bytes().take(16).position(|b| b == b';')?;
    let code = rest.get(..end)?;
    let ch = match code {
        "amp" | "AMP" => '&',
        "lt" | "LT" => '<',
        "gt" | "GT" => '>',
        "quot" | "QUOT" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "ndash" => '–',
        "mdash" => '—',
        "hellip" => '…',
        _ => {
            let code = code.strip_prefix('#')?;
            let n = match code.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => code.parse::<u32>().ok()?,
            };
            char::from_u32(n).unwrap_or(char::REPLACEMENT_CHARACTER)
        }
    };
    Some((ch, rest.get(end + 1..)?))
}

fn text(mut raw: &str, limit: usize) -> Option<String> {
    let mut out = String::new();
    let (mut len, mut space) = (0, false);
    while let Some(mut ch) = raw.chars().next() {
        raw = raw.get(ch.len_utf8()..)?;
        if ch == '&' {
            if let Some((decoded, tail)) = entity(raw) {
                ch = decoded;
                raw = tail;
            }
        }
        if ch.is_whitespace() {
            space = len != 0;
        } else if !ch.is_control() {
            if len + usize::from(space) >= limit {
                break;
            }
            if space {
                out.push(' ');
                len += 1;
            }
            out.push(ch);
            len += 1;
            space = false;
        }
    }
    (!out.is_empty()).then_some(out)
}

pub(super) fn scan(bytes: &[u8], host: &str, media: Media) -> Option<Page> {
    let bytes = bytes.get(..MAX_BODY).unwrap_or(bytes);
    let mut tags = Tags::new(media);
    let (mut title, mut og_title, mut site, mut desc, mut og_desc, mut image) =
        (None, None, None, None, None, None);
    while let Some(tag) = tags.next(bytes) {
        match tag {
            Tag::End(_) => break,
            Tag::Title(raw) if title.is_none() => {
                title = text(&String::from_utf8_lossy(raw), MAX_TITLE)
            }
            Tag::Title(_) => (),
            Tag::Meta(attrs) => {
                let attrs = String::from_utf8_lossy(attrs);
                if let Some((field, raw)) = meta(&attrs) {
                    for (key, slot, limit) in [
                        ("og:title", &mut og_title, MAX_TITLE),
                        ("og:site_name", &mut site, MAX_SITE),
                        ("og:description", &mut og_desc, MAX_DESCRIPTION),
                        ("description", &mut desc, MAX_DESCRIPTION),
                        ("og:image", &mut image, MAX_URL + 1),
                    ] {
                        if field.eq_ignore_ascii_case(key) {
                            if slot.is_none() {
                                *slot = text(raw, limit)
                                    .filter(|s| limit <= MAX_URL || s.len() <= MAX_URL);
                            }
                            break;
                        }
                    }
                }
            }
        }
    }
    Some(Page {
        site: site.unwrap_or_else(|| host.chars().take(MAX_SITE).collect()),
        title: og_title.or(title)?,
        description: og_desc.or(desc),
        image,
    })
}

#[cfg(test)]
#[path = "page_tests.rs"]
mod tests;
