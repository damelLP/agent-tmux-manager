//! HTML for Markdown files. The CommonMark parser supplies events, not HTML.

use pulldown_cmark::{Alignment, Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd};
use std::fmt::Write as _;

pub(super) fn html(source: &str) -> String {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    let mut events = Parser::new_ext(source, options);
    let mut writer = Writer::default();
    let mut linked = false;
    while let Some(event) = events.next() {
        if !matches!(event, Event::End(_) | Event::DisplayMath(_)) {
            writer.open_paragraph();
        }
        match event {
            Event::Start(Tag::Image { dest_url, .. }) => {
                let label = inline_text(&mut events);
                let link = !linked && linkable(&dest_url);
                if link {
                    start_link(&mut writer.out, &dest_url);
                }
                escape(
                    &mut writer.out,
                    if label.is_empty() { &dest_url } else { &label },
                );
                if link {
                    writer.out.push_str("</a>");
                }
            }
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                ..
            }) => {
                // The parser identifies email autolinks structurally, without adding a scheme.
                let dest_url = if link_type == LinkType::Email {
                    format!("mailto:{dest_url}").into()
                } else {
                    dest_url
                };
                if linkable(&dest_url) {
                    linked = true;
                    start_link(&mut writer.out, &dest_url);
                    writer.ends.push(End::Tags("</a>"));
                } else {
                    escape(&mut writer.out, &inline_text(&mut events));
                }
            }
            Event::Start(tag) => writer.start(tag),
            Event::End(tag) => {
                if tag == TagEnd::Link {
                    linked = false;
                }
                writer.end(tag);
            }
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                escape(&mut writer.out, &text)
            }
            Event::Code(text) => {
                writer.out.push_str("<code>");
                escape(&mut writer.out, &text);
                writer.out.push_str("</code>");
            }
            Event::InlineMath(text) => {
                writer.out.push_str("<span class=\"math\">$");
                escape(&mut writer.out, &text);
                writer.out.push_str("$</span>");
            }
            Event::DisplayMath(text) => {
                // A display on its own line is a block, not a div inside a paragraph.
                writer.close_paragraph();
                writer.out.push_str("<div class=\"math display\">$$");
                escape(&mut writer.out, &text);
                writer.out.push_str("$$</div>");
            }
            Event::SoftBreak => writer.out.push(' '),
            Event::HardBreak => writer.out.push_str("<br>"),
            Event::Rule => writer.out.push_str("<hr>"),
            Event::TaskListMarker(checked) => {
                writer.out.push_str(if checked { "☑ " } else { "☐ " })
            }
            Event::FootnoteReference(_) => (), // Not enabled.
        }
    }
    writer.out
}

#[derive(Default)]
struct Writer {
    out: String,
    ends: Vec<End>,
    table: Table,
}

enum End {
    Paragraph(bool),
    Tags(&'static str),
}

#[derive(Default)]
struct Table {
    alignments: Vec<Alignment>,
    column: usize,
    head: bool,
    body: bool,
}

impl Writer {
    fn open_paragraph(&mut self) {
        if let Some(End::Paragraph(open @ false)) = self.ends.last_mut() {
            self.out.push_str("<p>");
            *open = true;
        }
    }

    fn close_paragraph(&mut self) {
        if let Some(End::Paragraph(open @ true)) = self.ends.last_mut() {
            self.out.push_str("</p>");
            *open = false;
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        let (open, close) = match tag {
            Tag::Paragraph => {
                self.ends.push(End::Paragraph(false));
                return;
            }
            Tag::Heading { level, .. } => match level {
                HeadingLevel::H1 => ("<h1>", "</h1>"),
                HeadingLevel::H2 => ("<h2>", "</h2>"),
                HeadingLevel::H3 => ("<h3>", "</h3>"),
                HeadingLevel::H4 => ("<h4>", "</h4>"),
                HeadingLevel::H5 => ("<h5>", "</h5>"),
                HeadingLevel::H6 => ("<h6>", "</h6>"),
            },
            Tag::List(None) => ("<ul>", "</ul>"),
            Tag::List(Some(1)) => ("<ol>", "</ol>"),
            Tag::List(Some(start)) => {
                let _ = write!(self.out, "<ol start=\"{start}\">");
                ("", "</ol>")
            }
            Tag::Item => ("<li>", "</li>"),
            Tag::BlockQuote(_) => ("<blockquote>", "</blockquote>"),
            Tag::CodeBlock(_) => ("<pre><code>", "</code></pre>"),
            Tag::MetadataBlock(_) | Tag::HtmlBlock => ("<pre>", "</pre>"),
            Tag::Emphasis => ("<em>", "</em>"),
            Tag::Strong => ("<strong>", "</strong>"),
            Tag::Strikethrough => ("<del>", "</del>"),
            Tag::Table(alignments) => {
                self.table = Table {
                    alignments,
                    ..Table::default()
                };
                ("<table>", "</table>")
            }
            Tag::TableHead => {
                self.table.head = true;
                self.table.column = 0;
                ("<thead><tr>", "</tr></thead>")
            }
            Tag::TableRow => {
                if !self.table.body {
                    self.out.push_str("<tbody>");
                    self.table.body = true;
                }
                self.table.column = 0;
                ("<tr>", "</tr>")
            }
            Tag::TableCell => {
                let (start, close) = if self.table.head {
                    ("<th", "</th>")
                } else {
                    ("<td", "</td>")
                };
                self.out.push_str(start);
                self.out
                    .push_str(match self.table.alignments.get(self.table.column) {
                        Some(Alignment::Center) => " class=\"centre\">",
                        Some(Alignment::Right) => " class=\"right\">",
                        _ => ">",
                    });
                self.table.column += 1;
                ("", close)
            }
            _ => ("", ""), // Disabled extensions add no tags.
        };
        self.out.push_str(open);
        self.ends.push(End::Tags(close));
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::TableHead => self.table.head = false,
            TagEnd::Table if self.table.body => self.out.push_str("</tbody>"),
            _ => (),
        }
        match self.ends.pop() {
            Some(End::Tags(close)) => self.out.push_str(close),
            Some(End::Paragraph(true)) => self.out.push_str("</p>"),
            _ => (),
        }
    }
}

/// Read an image's alt or a refused link's label as text, through any nested inline tags.
fn inline_text<'a>(events: &mut impl Iterator<Item = Event<'a>>) -> String {
    let mut text = String::new();
    let mut depth = 0;
    for event in events {
        match event {
            Event::Start(_) => depth += 1,
            Event::End(_) if depth == 0 => break,
            Event::End(_) => depth -= 1,
            Event::Text(s) | Event::Code(s) | Event::Html(s) | Event::InlineHtml(s) => {
                text.push_str(&s)
            }
            Event::InlineMath(s) => {
                let _ = write!(text, "${s}$");
            }
            Event::DisplayMath(s) => {
                let _ = write!(text, "$${s}$$");
            }
            Event::SoftBreak | Event::HardBreak => text.push(' '),
            _ => (),
        }
    }
    text
}

fn linkable(target: &str) -> bool {
    target.split_once(':').is_some_and(|(scheme, _)| {
        ["http", "https", "mailto"]
            .iter()
            .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
    })
}

fn start_link(out: &mut String, target: &str) {
    out.push_str("<a href=\"");
    escape(out, target);
    out.push_str("\" target=\"_blank\" rel=\"noopener noreferrer\">");
}

fn escape(out: &mut String, text: &str) {
    for ch in text.chars() {
        out.push_str(match ch {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '"' => "&quot;",
            '\'' => "&#39;",
            _ => {
                out.push(ch);
                continue;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paragraphs_breaks_and_headings_follow_commonmark() {
        assert_eq!(
            html("A hard-wrapped\nparagraph over\nthree source lines.  \nA hard break.\n\n# One\n## Two\n### Three\n#### Four\n##### Five\n###### Six\n\n---"),
            "<p>A hard-wrapped paragraph over three source lines.<br>A hard break.</p><h1>One</h1><h2>Two</h2><h3>Three</h3><h4>Four</h4><h5>Five</h5><h6>Six</h6><hr>"
        );
    }

    #[test]
    fn lists_keep_their_continuation_nesting_start_and_tasks() {
        assert_eq!(
            html("- First line\n  continued\n  - Nested\n- Last\n\n3. Third\n4. Fourth\n\n- [ ] Open\n- [x] Done"),
            "<ul><li>First line continued<ul><li>Nested</li></ul></li><li>Last</li></ul><ol start=\"3\"><li>Third</li><li>Fourth</li></ol><ul><li>☐ Open</li><li>☑ Done</li></ul>"
        );
        assert_eq!(html("1. First"), "<ol><li>First</li></ol>");
    }

    #[test]
    fn formatting_quotes_code_and_front_matter_keep_their_structure() {
        assert_eq!(
            html("---\nname: Demo & notes\n---\n\n> A *quote* with **weight**\n> and ~~a cut~~ and `x < y`.\n\n```rust\n<x>\n```"),
            "<pre>name: Demo &amp; notes\n</pre><blockquote><p>A <em>quote</em> with <strong>weight</strong> and <del>a cut</del> and <code>x &lt; y</code>.</p></blockquote><pre><code>&lt;x&gt;\n</code></pre>"
        );
        assert_eq!(
            html("# Head {#id}\n\n\"words\" -- end [^1]"),
            "<h1>Head {#id}</h1><p>&quot;words&quot; -- end [^1]</p>"
        );
    }

    #[test]
    fn tables_and_math_use_the_page_markup() {
        assert_eq!(
            html("a | b | c\n:-- | :-: | --:\nA | B | C"),
            "<table><thead><tr><th>a</th><th class=\"centre\">b</th><th class=\"right\">c</th></tr></thead><tbody><tr><td>A</td><td class=\"centre\">B</td><td class=\"right\">C</td></tr></tbody></table>"
        );
        assert_eq!(
            html("A $x^2$ term.\n\n$$\n\\begin{aligned}a &= b \\\\\n&= c\\end{aligned}\n$$"),
            "<p>A <span class=\"math\">$x^2$</span> term.</p><div class=\"math display\">$$\n\\begin{aligned}a &amp;= b \\\\\n&amp;= c\\end{aligned}\n$$</div>"
        );
    }

    #[test]
    fn only_allowed_schemes_link_and_images_are_labels_not_resources() {
        let a = |href, text| {
            format!(r#"<a href="{href}" target="_blank" rel="noopener noreferrer">{text}</a>"#)
        };
        assert_eq!(
            html("[site](HtTpS://example.test/?a=1&b=2) <http://example.test> <person@example.test>\n\n[local](/file) [inside](#next) [disk](file:///file)\n\n![**alt**](https://example.test/p.png) ![](http://example.test/p.png) ![](/local.png)"),
            format!("<p>{} {} {}</p><p>local inside disk</p><p>{} {} /local.png</p>",
                a("HtTpS://example.test/?a=1&amp;b=2", "site"),
                a("http://example.test", "http://example.test"),
                a("mailto:person@example.test", "person@example.test"),
                a("https://example.test/p.png", "alt"),
                a("http://example.test/p.png", "http://example.test/p.png"))
        );
    }

    /// This writer never emits unquoted attributes, comments or other special tokens. Check its
    /// entire vocabulary, attribute shape and balance, not just the absence of a few known tags.
    fn fixed_markup(mut html: &str) -> usize {
        let mut stack = Vec::new();
        let mut deepest = 0;
        while let Some((_, rest)) = html.split_once('<') {
            let (tag, tail) = rest.split_once('>').expect("terminated tag");
            html = tail;
            if let Some(end) = tag.strip_prefix('/') {
                assert_eq!(stack.pop(), Some(end), "unexpected closer {tag}");
                continue;
            }
            let (name, attrs) = tag.split_once(' ').unwrap_or((tag, ""));
            match name {
                "ol" if !attrs.is_empty() => assert!(attrs
                    .strip_prefix("start=\"")
                    .and_then(|value| value.strip_suffix('"'))
                    .is_some_and(|value| value.parse::<u64>().is_ok())),
                "th" | "td" => {
                    assert!(matches!(attrs, "" | "class=\"centre\"" | "class=\"right\""))
                }
                "span" => assert_eq!(attrs, "class=\"math\""),
                "div" => assert_eq!(attrs, "class=\"math display\""),
                "a" => {
                    let href = attrs
                        .strip_prefix("href=\"")
                        .and_then(|attr| {
                            attr.strip_suffix("\" target=\"_blank\" rel=\"noopener noreferrer\"")
                        })
                        .expect("exact link attributes");
                    assert!(!href.contains(['"', '\'', '<', '>']));
                    assert!(matches!(
                        href.to_ascii_lowercase()
                            .split_once(':')
                            .map(|(scheme, _)| scheme),
                        Some("http" | "https" | "mailto")
                    ));
                }
                "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "ul" | "ol" | "li"
                | "blockquote" | "pre" | "code" | "em" | "strong" | "del" | "hr" | "br"
                | "table" | "thead" | "tbody" | "tr" => {
                    assert_eq!(attrs, "", "attributes on {tag}")
                }
                _ => panic!("unexpected markup: {tag}"),
            }
            if !matches!(name, "hr" | "br") {
                stack.push(name);
                deepest = deepest.max(stack.len());
            }
        }
        assert!(stack.is_empty(), "unclosed tags");
        deepest
    }

    #[test]
    fn hostile_markdown_has_only_fixed_markup_and_escaped_input() {
        for (input, expected) in [
            (
                "<script>alert(1)</script>",
                "&lt;script&gt;alert(1)&lt;/script&gt;",
            ),
            (
                "Inline <script>alert(1)</script> and <img src=x onerror=alert(1)>",
                "&lt;script&gt;alert(1)&lt;/script&gt; and &lt;img src=x onerror=alert(1)&gt;",
            ),
            (
                "<img src=x onerror=alert(1)>",
                "&lt;img src=x onerror=alert(1)&gt;",
            ),
            ("[**x**](javascript:alert(1))", "<p>x</p>"),
            ("[x](JaVaScRiPt:alert(1))", "<p>x</p>"),
            ("[x](data:text/html,..)", "<p>x</p>"),
            ("<javascript:alert(1)>", "<p>javascript:alert(1)</p>"),
            (
                r#"[x](https://example.com "a\" onmouseover=\"x")"#,
                "href=\"https://example.com\" target=",
            ),
            (
                r#"![<img src=x onerror=alert(1)>](javascript:alert(1))"#,
                "&lt;img src=x onerror=alert(1)&gt;",
            ),
            (
                "&lt;script&gt; &#x3C;script&#x3E; &amp;lt;",
                "<p>&lt;script&gt; &lt;script&gt; &amp;lt;</p>",
            ),
            (
                "~~~\"<hidden info>\n</code><script>\n~~~",
                "<pre><code>&lt;/code&gt;&lt;script&gt;\n</code></pre>",
            ),
            (
                "one | two\n-- | --\n<img src=x onerror=alert(1)> | &lt;b&gt;",
                "<td>&lt;img src=x onerror=alert(1)&gt;</td><td>&lt;b&gt;</td>",
            ),
            ("$<script>$", "<span class=\"math\">$&lt;script&gt;$</span>"),
            (
                r#"[x](<https://example.com/?q="&>)"#,
                "href=\"https://example.com/?q=&quot;&amp;\"",
            ),
        ] {
            let rendered = html(input);
            fixed_markup(&rendered);
            assert!(
                rendered.contains(expected),
                "{expected:?} missing in {rendered:?}"
            );
            assert!(!rendered.contains("hidden info"));
        }
    }

    #[test]
    fn very_deep_documents_balance_without_using_the_call_stack() {
        let emphasis = "*".repeat(10_000);
        for source in [
            format!("{}text", "> ".repeat(5_000)),
            format!("{}text", "- ".repeat(5_000)),
            format!("{emphasis}text{emphasis}"),
        ] {
            let rendered = html(&source);
            assert!(fixed_markup(&rendered) >= 5_000);
            assert!(rendered.contains("text"));
        }
    }
}
