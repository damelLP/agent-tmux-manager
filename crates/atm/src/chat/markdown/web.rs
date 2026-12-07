//! HTML for the web conversation, from the terminal's Markdown tokens. Only fixed tags and
//! checked, escaped link targets are markup; even within code and tables the body is text.

use super::{aligns, blocks, cells, clean, links, styled, Align, Block, BOLD, CODE, ITALIC};
use ratatui::style::{Modifier, Style};

pub(crate) fn html(body: &str) -> String {
    let mut out = String::new();
    let cleaned = clean(body);
    let mut code = false;
    let mut list = None;
    for block in blocks(&cleaned) {
        if code && !matches!(block, Block::Code(_)) {
            out.push_str("</code></pre>");
            code = false;
        }
        if let Block::Text(line, style) = block {
            if style == Style::new() {
                if let Some((kind, text)) = list_item(line) {
                    if list != Some(kind) {
                        close_list(&mut out, &mut list);
                        out.push_str(if kind { "<ol>" } else { "<ul>" });
                        list = Some(kind);
                    }
                    out.push_str("<li>");
                    inline(&mut out, text, style);
                    out.push_str("</li>");
                    continue;
                }
            }
        }
        close_list(&mut out, &mut list);
        match block {
            Block::Text(line, style) if !line.is_empty() => {
                out.push_str("<p>");
                inline(&mut out, line, style);
                out.push_str("</p>");
            }
            Block::Text(..) => (),
            Block::Quote(line) => {
                out.push_str("<blockquote>");
                inline(&mut out, line, Style::new());
                out.push_str("</blockquote>");
            }
            Block::Rule => out.push_str("<hr>"),
            Block::Table(lines) => table(&mut out, &lines),
            Block::Code(line) => {
                if code {
                    out.push('\n');
                } else {
                    out.push_str("<pre><code>");
                }
                escaped(&mut out, line);
                code = true;
            }
        }
    }
    close_list(&mut out, &mut list);
    if code {
        out.push_str("</code></pre>");
    }
    out
}

fn close_list(out: &mut String, list: &mut Option<bool>) {
    if let Some(ordered) = list.take() {
        out.push_str(if ordered { "</ol>" } else { "</ul>" });
    }
}

fn list_item(line: &str) -> Option<(bool, &str)> {
    let (mark, text) = line.trim_start().split_once(' ')?;
    if matches!(mark, "-" | "*" | "+") {
        return Some((false, text));
    }
    let number = mark.strip_suffix('.')?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some((true, text))
}

fn table(out: &mut String, lines: &[&str]) {
    let [head, dashes, body @ ..] = lines else {
        return;
    };
    let Some(columns) = aligns(dashes) else {
        return;
    };
    out.push_str("<table><thead>");
    for (n, row) in std::iter::once(head).chain(body).enumerate() {
        let (tag, end) = if n == 0 {
            ("th", "</th>")
        } else {
            ("td", "</td>")
        };
        if n == 1 {
            out.push_str("<tbody>");
        }
        out.push_str("<tr>");
        let cells = cells(row);
        for (i, align) in columns.iter().enumerate() {
            out.push('<');
            out.push_str(tag);
            out.push_str(match align {
                Align::Centre => " class=\"centre\">",
                Align::Right => " class=\"right\">",
                Align::Left => ">",
            });
            inline(out, cells.get(i).map_or("", String::as_str), Style::new());
            out.push_str(end);
        }
        out.push_str(if n == 0 { "</tr></thead>" } else { "</tr>" });
    }
    if lines.len() > 2 {
        out.push_str("</tbody>");
    }
    out.push_str("</table>");
}

fn inline(out: &mut String, text: &str, base: Style) {
    let mut targets = Vec::new();
    let tokens = styled(text, base, &mut targets);
    for link in tokens.chunk_by(|a, b| a.2 == b.2) {
        let href = link
            .first()
            .and_then(|&(_, _, target)| target)
            .and_then(|n| targets.get(n))
            .filter(|url| links::web(url));
        if let Some(url) = href {
            out.push_str("<a href=\"");
            escaped(out, url);
            out.push_str("\" target=\"_blank\" rel=\"noopener noreferrer\">");
        }
        for run in link.chunk_by(|a, b| a.1 == b.1) {
            let Some(&(_, style, _)) = run.first() else {
                continue;
            };
            let bold = style.add_modifier.contains(Modifier::BOLD) || style == BOLD;
            let italic = style.add_modifier.contains(Modifier::ITALIC) || style == ITALIC;
            let code = style.fg == CODE.fg;
            if bold {
                out.push_str("<strong>");
            }
            if italic {
                out.push_str("<em>");
            }
            if code {
                out.push_str("<code>");
            }
            for &(c, ..) in run {
                character(out, c);
            }
            if code {
                out.push_str("</code>");
            }
            if italic {
                out.push_str("</em>");
            }
            if bold {
                out.push_str("</strong>");
            }
        }
        if href.is_some() {
            out.push_str("</a>");
        }
    }
}

fn escaped(out: &mut String, text: &str) {
    for c in text.chars() {
        character(out, c);
    }
}

fn character(out: &mut String, c: char) {
    out.push_str(match c {
        '&' => "&amp;",
        '<' => "&lt;",
        '>' => "&gt;",
        '"' => "&quot;",
        '\'' => "&#39;",
        _ => {
            out.push(c);
            return;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emitted_markup_is_only_ours() {
        let rendered = html("<iframe src=x></iframe> &amp; [unsafe](javascript:words) [safe](https://example.test/?q=\"<&x=1)\n```\n</code><img src=x>\n```");
        for piece in [
            "&lt;iframe src=x&gt;&lt;/iframe&gt;",
            "&amp;amp;",
            "[unsafe](javascript:words)",
            "href=\"https://example.test/?q=&quot;&lt;&amp;x=1\"",
            "<pre><code>&lt;/code&gt;&lt;img src=x&gt;</code></pre>",
        ] {
            assert!(
                rendered.contains(piece),
                "{piece:?} missing in {rendered:?}"
            );
        }
        assert!(!rendered.contains("href=\"javascript:"));
    }

    #[test]
    fn styles_code_and_fits_tables_into_real_cells() {
        let rendered = html("# Title\n1. _hey_\n2. `code`\n\na|b\n---|---:\n<hello>|**world**");
        for piece in [
            "<strong>Title</strong>",
            "<ol><li><em>hey</em></li><li><code>code</code></li></ol>",
            "<th class=\"right\">b</th>",
            "<td>&lt;hello&gt;</td>",
            "<td class=\"right\"><strong>world</strong></td>",
        ] {
            assert!(
                rendered.contains(piece),
                "{piece:?} missing in {rendered:?}"
            );
        }
    }
}
