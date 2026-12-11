//! HTML for the web conversation, from the terminal's Markdown tokens. Only fixed tags and
//! checked, escaped link targets are markup; even within code and tables the body is text.

use super::{
    aligns, blocks_with_boundary, cells, clean, links, styled_with_math, Align, Block, Shown, BOLD,
    CODE, ITALIC,
};
use ratatui::style::{Modifier, Style};
use std::ops::Range;

pub(crate) fn html(body: &str) -> String {
    render(&clean(body))
}

// None replaces an exact file line. Preserve the surrounding Markdown (including open fences).
const FILE_MARK: &str = "\0"; // clean() cannot produce it from message text.

pub(crate) fn html_with_file_marks<'a>(lines: impl Iterator<Item = Option<&'a str>>) -> String {
    let mut prepared = String::new();
    for line in lines {
        match line {
            Some(line) => prepared.push_str(&clean(line)),
            None => {
                prepared.push_str(FILE_MARK);
                prepared.push('\n');
            }
        }
    }
    render(&prepared)
}

fn render(cleaned: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let mut code = false;
    let mut list = None;
    let mut ordinal = 0;
    let lines: Vec<_> = cleaned.split('\n').collect();
    for block in blocks_with_boundary(&lines, |line| line == FILE_MARK) {
        let file = matches!(block, Block::Text(FILE_MARK, _) | Block::Code(FILE_MARK));
        if code && (file || !matches!(block, Block::Code(_))) {
            out.push_str("</code></pre>");
            code = false;
        }
        if file {
            close_list(&mut out, &mut list);
            // Only the ordinal is markup. The browser sets the name and title as text.
            let _ = write!(
                out,
                r#"<button type="button" class="msg-file" data-file-number="{ordinal}"></button>"#
            );
            ordinal += 1;
            continue;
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
                    inline(&mut out, text, style, false);
                    out.push_str("</li>");
                    continue;
                }
            }
        }
        close_list(&mut out, &mut list);
        match block {
            Block::Text(line, style) if !line.is_empty() => {
                inline(&mut out, line, style, true);
            }
            Block::Text(..) => (),
            Block::Quote(line) => {
                out.push_str("<blockquote>");
                inline(&mut out, line, Style::new(), false);
                out.push_str("</blockquote>");
            }
            Block::Math(lines) => {
                out.push_str("<div class=\"math display\">");
                escaped(&mut out, &lines.join("\n"));
                out.push_str("</div>");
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
            inline(
                out,
                cells.get(i).map_or("", String::as_str),
                Style::new(),
                false,
            );
            out.push_str(end);
        }
        out.push_str(if n == 0 { "</tr></thead>" } else { "</tr>" });
    }
    if lines.len() > 2 {
        out.push_str("</tbody>");
    }
    out.push_str("</table>");
}

fn inline(out: &mut String, text: &str, base: Style, paragraphs: bool) {
    let mut targets = Vec::new();
    let mut formulas = Vec::new();
    let tokens = styled_with_math(text, base, &mut targets, &mut formulas);
    let mut at = 0;
    let mut inline_formulas = Vec::new();
    let mut paragraph = false;
    for (span, kind) in formulas {
        if !kind.display() {
            inline_formulas.push(span);
            continue;
        }
        if let Some(before) = tokens.get(at..span.start).filter(|run| !run.is_empty()) {
            open_paragraph(out, paragraphs, &mut paragraph);
            runs(out, before, at, &inline_formulas, &targets);
        }
        inline_formulas.clear();
        at = span.end;
        let Some(formula) = tokens.get(span) else {
            continue;
        };
        close_paragraph(out, &mut paragraph);
        let target = formula.first().and_then(|&(_, _, target)| target);
        linked(out, target, &targets, |out| {
            out.push_str("<div class=\"math display\">");
            characters(out, formula);
            out.push_str("</div>");
        });
    }
    if let Some(after) = tokens.get(at..).filter(|run| !run.is_empty()) {
        open_paragraph(out, paragraphs, &mut paragraph);
        runs(out, after, at, &inline_formulas, &targets);
    }
    close_paragraph(out, &mut paragraph);
}

fn open_paragraph(out: &mut String, paragraphs: bool, open: &mut bool) {
    if paragraphs && !*open {
        out.push_str("<p>");
        *open = true;
    }
}

fn close_paragraph(out: &mut String, open: &mut bool) {
    if *open {
        out.push_str("</p>");
        *open = false;
    }
}

fn runs(
    out: &mut String,
    tokens: &[Shown],
    offset: usize,
    formulas: &[Range<usize>],
    targets: &[String],
) {
    let mut at = offset;
    let mut fi = 0;
    for link in tokens.chunk_by(|a, b| a.2 == b.2) {
        let end = at + link.len();
        let target = link.first().and_then(|&(_, _, target)| target);
        linked(out, target, targets, |out| {
            let mut pos = at;
            while let Some(span) = formulas.get(fi).filter(|span| span.start < end) {
                if let Some(before) = pos
                    .checked_sub(at)
                    .zip(span.start.checked_sub(at))
                    .and_then(|(from, to)| link.get(from..to))
                {
                    styled_runs(out, before);
                }
                if let Some(formula) = span
                    .start
                    .checked_sub(at)
                    .zip(span.end.checked_sub(at))
                    .and_then(|(from, to)| link.get(from..to))
                {
                    if let Some(&(_, style, _)) = formula.first() {
                        styled_run(out, style, |out| {
                            out.push_str("<span class=\"math\">");
                            characters(out, formula);
                            out.push_str("</span>");
                        });
                    }
                }
                pos = span.end.min(end);
                fi += 1;
            }
            if let Some(after) = pos.checked_sub(at).and_then(|from| link.get(from..)) {
                styled_runs(out, after);
            }
        });
        at = end;
    }
}

fn linked(
    out: &mut String,
    target: Option<usize>,
    targets: &[String],
    content: impl FnOnce(&mut String),
) {
    let href = target
        .and_then(|n| targets.get(n))
        .filter(|url| links::web(url));
    if let Some(url) = href {
        out.push_str("<a href=\"");
        escaped(out, url);
        out.push_str("\" target=\"_blank\" rel=\"noopener noreferrer\">");
    }
    content(out);
    if href.is_some() {
        out.push_str("</a>");
    }
}

fn styled_runs(out: &mut String, tokens: &[Shown]) {
    for run in tokens.chunk_by(|a, b| a.1 == b.1) {
        let Some(&(_, style, _)) = run.first() else {
            continue;
        };
        styled_run(out, style, |out| characters(out, run));
    }
}

fn styled_run(out: &mut String, style: Style, content: impl FnOnce(&mut String)) {
    let bold = style.add_modifier.contains(Modifier::BOLD) || style == BOLD;
    let italic = style.add_modifier.contains(Modifier::ITALIC) || style == ITALIC;
    let code = style.fg == CODE.fg;
    let tags = [
        (bold, "<strong>", "</strong>"),
        (italic, "<em>", "</em>"),
        (code, "<code>", "</code>"),
    ];
    for (_, open, _) in tags.iter().filter(|tag| tag.0) {
        out.push_str(open);
    }
    content(out);
    for (_, _, close) in tags.iter().rev().filter(|tag| tag.0) {
        out.push_str(close);
    }
}

fn characters(out: &mut String, chars: &[Shown]) {
    for &(c, ..) in chars {
        character(out, c);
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
    fn maths_has_fixed_tags_and_escaped_literal_source() {
        assert_eq!(
            html(r"Let \(a_1 * b_2 \\ & < >\) and ($x^2$), [$y$] or {$z$}."),
            r#"<p>Let <span class="math">\(a_1 * b_2 \\ &amp; &lt; &gt;\)</span> and (<span class="math">$x^2$</span>), [<span class="math">$y$</span>] or {<span class="math">$z$</span>}.</p>"#
        );
        assert_eq!(
            html(r"$a$ $$b$$$$c$$ \[d\] after"),
            r#"<p><span class="math">$a$</span> </p><div class="math display">$$b$$</div><div class="math display">$$c$$</div><p> </p><div class="math display">\[d\]</div><p> after</p>"#
        );
        for source in [
            "$5 and $10",
            "$HOME and $PATH",
            "bin$BAR",
            r"\$",
            r"\$x$",
            "$ x$",
            "$x $",
            "a$x$",
            "1$x$",
            "$x$1",
            "$x$a",
        ] {
            assert_eq!(html(source), format!("<p>{source}</p>"));
        }
    }

    #[test]
    fn single_dollars_fit_punctuation_without_turning_prices_or_shell_into_maths() {
        for (source, expected) in [
            (
                "rank-$k$ approximation",
                r#"<p>rank-<span class="math">$k$</span> approximation</p>"#,
            ),
            (
                "**$x$**",
                r#"<p><strong><span class="math">$x$</span></strong></p>"#,
            ),
            ("“$x$”", r#"<p>“<span class="math">$x$</span>”</p>"#),
        ] {
            assert_eq!(html(source), expected);
        }
        for source in [
            "$5-$10",
            "price:$5, tax:$2",
            "a=$b;c=$d",
            "$(a)$(b)",
            "${a}-${b}",
        ] {
            assert_eq!(html(source), format!("<p>{source}</p>"));
        }
        assert_eq!(html(r#""$x" "$y""#), "<p>&quot;$x&quot; &quot;$y&quot;</p>");
    }

    #[test]
    fn display_maths_spans_lines_but_cannot_use_a_closer_inside_code() {
        for (open, close) in [("$$", "$$"), (r"\[", r"\]")] {
            let source = format!("  {open}\n*literal* & _x_\n {close}");
            assert_eq!(
                html(&source),
                format!(
                    "<div class=\"math display\">  {open}\n*literal* &amp; _x_\n {close}</div>"
                )
            );
        }
        assert_eq!(
            html("$$\n*not closed*"),
            "<p>$$</p><p><em>not closed</em></p>"
        );
        assert_eq!(
            html("$$\n```\n$$\n```"),
            "<p>$$</p><pre><code>$$</code></pre>"
        );
        assert_eq!(
            html("`$x$ \\(y\\)`\n~~~\n$$z$$\n\\[z\\]\n~~~"),
            "<p><code>$x$ \\(y\\)</code></p><pre><code>$$z$$\n\\[z\\]</code></pre>"
        );
    }

    #[test]
    fn bare_display_environments_keep_their_source() {
        for name in ["equation", "align", "gather", "alignat"] {
            for star in ["", "*"] {
                let open = format!(r"\begin{{{name}{star}}}");
                let close = format!(r"\end{{{name}{star}}}");
                assert_eq!(
                    html(&format!("  {open}{{2}}\n_x_ & < y \\\\\n {close}")),
                    format!(
                        "<div class=\"math display\">  {open}{{2}}\n_x_ &amp; &lt; y \\\\\n {close}</div>"
                    )
                );
                let single = format!("{open}x{close}");
                assert_eq!(
                    html(&single),
                    format!(r#"<div class="math display">{single}</div>"#)
                );
            }
        }
    }

    #[test]
    fn bare_display_environments_need_a_matching_end_of_line() {
        for source in [
            "\\begin{align}\n_x_",
            "\\begin{align}\n_x_\n\\end{gather}",
            "\\begin{align}\n_x_\n\\end{align} then prose",
            r"\begin{align} _x_ \end{align} then prose",
            "\\begin{align*}\n_x_\n\\end{align}",
            "\\begin{align}\n_x_\n\\end{align*}",
            "\\begin{align}\n_x_\n\\\\end{align}",
        ] {
            let rendered = html(source);
            assert!(!rendered.contains("class=\"math"), "{rendered}");
            assert!(rendered.contains("<em>x</em>"), "{rendered}");
        }
        for name in ["bmatrix", "cases", "aligned", "equation**"] {
            let source = format!(r"\begin{{{name}}} _x_ \end{{{name}}}");
            let rendered = html(&source);
            assert!(!rendered.contains("class=\"math"), "{rendered}");
            assert!(rendered.contains("<em>x</em>"), "{rendered}");
        }
        assert_eq!(
            html(r"$$\begin{bmatrix} x \end{bmatrix}$$"),
            r#"<div class="math display">$$\begin{bmatrix} x \end{bmatrix}$$</div>"#
        );
    }

    #[test]
    fn bare_display_environments_respect_code_and_file_boundaries() {
        assert_eq!(
            html("`\\begin{gather} x \\end{gather}`\n\\begin{align}\n```tex\n\\end{align}\n\\begin{align*}\nx \\\\\n\\end{align*}\n```"),
            "<p><code>\\begin{gather} x \\end{gather}</code></p><p>\\begin{align}</p><pre><code>\\end{align}\n\\begin{align*}\nx \\\\\n\\end{align*}</code></pre>"
        );
        let rendered = html_with_file_marks(
            [Some("\\begin{align}\n"), None, Some(r"\end{align}")].into_iter(),
        );
        assert!(!rendered.contains("class=\"math"), "{rendered}");
        assert!(rendered.contains("data-file-number=\"0\""), "{rendered}");
    }

    #[test]
    fn a_table_leaves_display_environments_to_the_block_parser() {
        let rendered = html(
            "A | B\n-- | --\n1 | 2\n\\begin{equation} |x| \\end{equation}\n\\begin{gather}\n_y_ & z\n\\end{gather}",
        );
        assert!(rendered.ends_with(
            "</table><div class=\"math display\">\\begin{equation} |x| \\end{equation}</div><div class=\"math display\">\\begin{gather}\n_y_ &amp; z\n\\end{gather}</div>"
        ), "{rendered}");
    }

    #[test]
    fn bare_display_environments_start_on_their_own_line_in_lists() {
        assert_eq!(
            html("- first\n  \\begin{equation}\n  x\n  \\end{equation}\n- last"),
            "<ul><li>first</li></ul><div class=\"math display\">  \\begin{equation}\n  x\n  \\end{equation}</div><ul><li>last</li></ul>"
        );
        assert_eq!(
            html(r"- \begin{equation} _x_ \end{equation}"),
            r"<ul><li>\begin{equation} <em>x</em> \end{equation}</li></ul>"
        );
    }

    #[test]
    fn list_items_and_table_cells_can_contain_formulae() {
        assert_eq!(
            html("- $x$ then $$y$$\n\na|b\n-| -\n\\(a\\|b\\)|$z$"),
            r#"<ul><li><span class="math">$x$</span> then <div class="math display">$$y$$</div></li></ul><table><thead><tr><th>a</th><th>b</th></tr></thead><tbody><tr><td><span class="math">\(a\|b\)</span></td><td><span class="math">$z$</span></td></tr></tbody></table>"#
        );
    }

    #[test]
    fn linked_formulae_keep_their_checked_anchors() {
        assert_eq!(
            html("[$x$](https://example.test)"),
            r#"<p><a href="https://example.test" target="_blank" rel="noopener noreferrer"><span class="math">$x$</span></a></p>"#
        );
        assert_eq!(
            html("[**$x$**](https://example.test)"),
            r#"<p><a href="https://example.test" target="_blank" rel="noopener noreferrer"><strong><span class="math">$x$</span></strong></a></p>"#
        );
        assert_eq!(
            html(r#"[see $x$ and $y$](https://example.test/?q="<&1)"#),
            r#"<p><a href="https://example.test/?q=&quot;&lt;&amp;1" target="_blank" rel="noopener noreferrer">see <span class="math">$x$</span> and <span class="math">$y$</span></a></p>"#
        );
        assert_eq!(
            html("[$x$](https://a.test)[$y$](https://b.test)"),
            r#"<p><a href="https://a.test" target="_blank" rel="noopener noreferrer"><span class="math">$x$</span></a><a href="https://b.test" target="_blank" rel="noopener noreferrer"><span class="math">$y$</span></a></p>"#
        );
        assert_eq!(
            html("[$$x$$](https://example.test)"),
            r#"<a href="https://example.test" target="_blank" rel="noopener noreferrer"><div class="math display">$$x$$</div></a>"#
        );
        assert_eq!(
            html("[see $$x$$ here](https://example.test)"),
            r#"<p><a href="https://example.test" target="_blank" rel="noopener noreferrer">see </a></p><a href="https://example.test" target="_blank" rel="noopener noreferrer"><div class="math display">$$x$$</div></a><p><a href="https://example.test" target="_blank" rel="noopener noreferrer"> here</a></p>"#
        );
        assert_eq!(
            html("- [$x$](https://example.test)"),
            r#"<ul><li><a href="https://example.test" target="_blank" rel="noopener noreferrer"><span class="math">$x$</span></a></li></ul>"#
        );
        let unsafe_link = html("[$x$](javascript:alert(1))");
        assert_eq!(
            unsafe_link,
            r#"<p>[<span class="math">$x$</span>](javascript:alert(1))</p>"#
        );
        assert!(!unsafe_link.contains("<a "));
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
