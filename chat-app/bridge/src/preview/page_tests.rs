#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

const HOST: &str = "fixture.invalid";

fn scan(bytes: &[u8], host: &str) -> Option<Page> {
    super::scan(bytes, host, Media::Html)
}

#[test]
fn open_graph_overrides_plain_title_and_description() {
    // Synthetic: all supported fields, with fallbacks present but lower priority.
    let html = br#"<head><title>Plain</title>
        <meta name="description" content="Fallback">
        <meta property="og:title" content="OG">
        <meta property="og:site_name" content="Fixture Press">
        <meta property="og:description" content="OG summary">
        <meta property="og:image" content="https://pictures.invalid/x?a=1&amp;b=2">
        </head><meta property="og:title" content="Too late">"#;
    assert_eq!(
        scan(html, HOST),
        Some(Page {
            site: "Fixture Press".into(),
            title: "OG".into(),
            description: Some("OG summary".into()),
            image: Some("https://pictures.invalid/x?a=1&b=2".into()),
        })
    );
}

#[test]
fn plain_title_and_host_are_the_fallback() {
    // Synthetic: plain title with no OG fields and an implicit head.
    let page = scan(b"<!DOCTYPE html><title>Only title</title>", HOST).unwrap();
    assert_eq!(page.title, "Only title");
    assert_eq!(page.site, HOST);
    assert_eq!(page.description, None);
    assert_eq!(page.image, None);
}

#[test]
fn case_quote_style_and_attribute_order_do_not_change_fields() {
    // Synthetic: both quote styles in opposite attribute order; quoted > is not a delimiter.
    let html = br#"<META CONTENT='a > b' PROPERTY="OG:TITLE">
        <meta NAME='Description' content="x ' y"><meta content=Daily property=og:site_name />"#;
    let page = scan(html, HOST).unwrap();
    assert_eq!(page.title, "a > b");
    assert_eq!(page.description.as_deref(), Some("x ' y"));
    assert_eq!(page.site, "Daily");
}

#[test]
fn entities_controls_whitespace_and_utf8_replacement_are_plain_text() {
    // Synthetic: numeric and named entities, C0/C1 and spacing, plus a legacy-encoding byte.
    let html = b"<title>  &lt;x&gt; &amp;\n\t &quot;a&apos;b&quot;&nbsp; &#128578; &#x1f642; \x01\xc2\x85\xff  </title>";
    assert_eq!(scan(html, HOST).unwrap().title, "<x> & \"a'b\" 🙂 🙂 �");
}

#[test]
fn comments_and_raw_text_do_not_emit_metadata_or_end_the_head() {
    // Synthetic: fake ends and meta tags inside comments, raw text, and a quoted attribute.
    let html = br#"<!-- </head><meta property='og:title' content='comment'> -->
        <script>"<meta property='og:title' content='script'> </head>"</script>
        <STYLE>/* </head><meta property='og:title' content='style'> */</STYLE>
        <link data-fragment='</head>'>
        <title>Real</title></HeAd><title>Body</title>"#;
    let mut tags = Tags::default();
    let end = html.windows(7).rposition(|s| s == b"</HeAd>").unwrap() + 7;
    for n in 1..end {
        assert_eq!(tags.end(&html[..n]), None, "stopped at byte {n}");
    }
    assert_eq!(tags.end(html), Some(end));
    assert_eq!(scan(html, HOST).unwrap().title, "Real");
}

fn assert_head_boundary(media: Media, through_end: &str, tail: &str) {
    let html = format!("{through_end}{tail}");
    let bytes = html.as_bytes();
    assert_eq!(super::scan(bytes, HOST, media).unwrap().title, "Earlier");
    let end = through_end.len();
    let mut tags = Tags::new(media);
    for n in 0..end {
        assert_eq!(tags.end(&bytes[..n]), None, "stopped at prefix {n}");
    }
    assert_eq!(tags.end(&bytes[..end]), Some(end));
    assert_eq!(Tags::new(media).end(bytes), Some(end));
}

#[test]
fn html_less_than_before_a_non_tag_byte_is_text() {
    // Synthetic: neither a digit nor a space can start a tag; the next opener is real.
    for text in ["<1 a=\"", "< a=\""] {
        assert_head_boundary(
            Media::Html,
            &format!("<title>Earlier</title>{text}<script type=text/plain>\"> <meta property='og:title' content='Later'> </script></head>"),
            "",
        );
    }
    assert_head_boundary(
        Media::Html,
        "<<meta property='og:title' content='Earlier'></head>",
        "",
    );
}

#[test]
fn html_malformed_end_tags_finish_at_the_first_angle_bracket() {
    // Synthetic: quotes in a malformed end tag do not extend it into the next element.
    for text in ["</1 a=\"", "</ a=\"", "<//a=\""] {
        assert_head_boundary(
            Media::Html,
            &format!("<title>Earlier</title>{text}><script type=text/plain>\"> <meta property='og:title' content='Later'> </script></head>"),
            "",
        );
    }
    assert_head_boundary(Media::Html, "</><title>Earlier</title></head>", "");
}

#[test]
fn html_non_head_elements_and_document_end_tags_end_the_scan() {
    // Synthetic: the head is implicit; following text and foreign titles are not page metadata.
    let later = "<meta property='og:title' content='Later'>";
    for (tag, tail) in [
        ("<textarea>", format!("{later}</textarea>")),
        ("<noframes>", format!("{later}</noframes>")),
        ("<svg>", format!("<![CDATA[ > {later} ]]></svg>")),
        ("<div>", later.into()),
        ("</body>", later.into()),
        ("</html>", later.into()),
        ("</br>", later.into()),
    ] {
        assert_head_boundary(Media::Html, &format!("<title>Earlier</title>{tag}"), &tail);
    }
    assert!(scan(b"<svg><title>Later</title></svg>", HOST).is_none());
    assert_head_boundary(
        Media::Html,
        "<html><head><base><BASEFONT><bgsound><title>Earlier</title></head>",
        "",
    );
}

#[test]
fn an_unquoted_value_ends_before_the_next_attribute() {
    // Synthetic: ordinary mixed quoting on a stylesheet link and a compatibility meta.
    assert_head_boundary(
        Media::Html,
        r#"<link rel=stylesheet href="a.css"><meta http-equiv=X-UA-Compatible content="IE=edge"><title>Earlier</title></head>"#,
        "",
    );
}

#[test]
fn only_an_attribute_assignment_opens_a_quoted_value() {
    // Synthetic: these equals signs have no attribute name, unlike the final control.
    for tag in [
        r#"<link =""#,
        r#"<link a/=""#,
        r#"</a=""#,
        r#"<link /=""#,
        r#"<link a="x"=""#,
    ] {
        assert_head_boundary(
            Media::Html,
            &format!("<title>Earlier</title>{tag}"),
            "note\"><meta property='og:title' content='Later'></head>",
        );
    }
    assert_head_boundary(
        Media::Html,
        r#"<link/a="note"><title>Earlier</title></head>"#,
        "",
    );
}

#[test]
fn html_alternate_comment_end_preserves_the_head_boundary() {
    // Synthetic: the alternate HTML comment terminator precedes a normal head close.
    assert_head_boundary(
        Media::Html,
        "<!-- note --!><title>Earlier</title><!-- note --><title>Later</title></head>",
        "<p>Body</p>",
    );
}

#[test]
fn xhtml_stops_at_the_alternate_html_comment_end() {
    // Synthetic: the alternate HTML comment terminator is not an XML comment end.
    assert_head_boundary(
        Media::Xhtml,
        "<title>Earlier</title><!-- note --!>",
        "</head>",
    );
}

#[test]
fn html_unknown_declaration_ends_at_the_first_angle_bracket() {
    // Synthetic: quotes in an unknown declaration do not open an attribute value.
    assert_head_boundary(
        Media::Html,
        "<!note '><title>Earlier</title><!-- ' --><title>Later</title></head>",
        "<p>Body</p>",
    );
}

#[test]
fn html_question_markup_ends_at_the_first_angle_bracket() {
    // Synthetic: HTML treats this markup as a comment, not as an instruction or tag.
    assert_head_boundary(
        Media::Html,
        "<?note '><title>Earlier</title><!-- ' --><title>Later</title></head>",
        "<p>Body</p>",
    );
}

#[test]
fn html_question_markup_does_not_expose_an_embedded_meta() {
    // Synthetic: HTML question-mark markup contains what looks like a second title meta tag.
    assert_head_boundary(
        Media::Html,
        r#"<head><title>Earlier</title><?x <meta property="og:title" content="Later"></head>"#,
        "",
    );
}

#[test]
fn xhtml_template_contents_do_not_supply_page_metadata() {
    // Synthetic: an XHTML template holds a title meta tag meant for the template, not the page.
    assert_head_boundary(
        Media::Xhtml,
        "<head><title>Earlier</title><template>",
        r#"<meta property="og:title" content="Later"/></template></head>"#,
    );
}

#[test]
fn xhtml_br_end_tag_allows_a_following_meta() {
    // Synthetic: an XHTML head contains an explicitly closed br before its title meta tag.
    assert_head_boundary(
        Media::Xhtml,
        r#"<head><br></br><meta property="og:title" content="Earlier"/></head>"#,
        "",
    );
}

#[test]
fn xhtml_processing_instruction_ignores_angle_brackets_until_its_terminator() {
    // Synthetic: an XML declaration followed by an instruction with angle brackets in its data.
    assert_head_boundary(
        Media::Xhtml,
        r#"<?xml version="1.0"?><?note > <!-- ?> <title>Earlier</title><!-- note --><title>Later</title></head>"#,
        "<p>Body</p>",
    );
}

#[test]
fn a_quote_not_adjacent_to_equals_ends_the_scan() {
    // Synthetic: a stray quote in an unquoted attribute value has no reliable boundary.
    for media in [Media::Html, Media::Xhtml] {
        for quote in ['\'', '"'] {
            assert_head_boundary(
                media,
                &format!("<title>Earlier</title><link rel=note{quote}"),
                &format!("{quote}><meta property='og:title' content='Later'></head>"),
            );
        }
    }
}

#[test]
fn equals_inside_an_unquoted_attribute_does_not_open_a_quote() {
    // Synthetic: a second equals sign belongs to the unquoted value, not the next quote.
    for (attr, quote) in [("rel=a=", '"'), ("rel==", '\'')] {
        assert_head_boundary(
            Media::Html,
            &format!("<head><title>Earlier</title><link {attr}{quote}"),
            &format!("><script type=text/plain>{quote}> <meta property='og:title' content='Later'> </script></head>"),
        );
    }
}

#[test]
fn xhtml_declaration_allows_quoted_identifiers() {
    // Synthetic: a quoted external identifier, including declaration punctuation as data.
    for id in ["fixture.dtd", "fixture>[edition]</head>.dtd"] {
        assert_head_boundary(
            Media::Xhtml,
            &format!(
                r#"<?xml version="1.0"?><!DOCTYPE html PUBLIC "Edition" "{id}"><html><head><title>Earlier</title></head>"#
            ),
            "</html>",
        );
    }
}

#[test]
fn xhtml_internal_subset_ends_the_scan() {
    // Synthetic: the subset has its own declarations and is not scanned for page metadata.
    assert_head_boundary(
        Media::Xhtml,
        "<title>Earlier</title><!DOCTYPE html [",
        "<!ELEMENT note EMPTY>]><meta property='og:title' content='Later'/></head>",
    );
    assert_head_boundary(
        Media::Xhtml,
        "<title>Earlier</title><![CDATA[",
        "note]]></head>",
    );
}

#[test]
fn whitespace_around_an_attribute_equals_preserves_the_title() {
    // Synthetic: a charset attribute with legal spacing in HTML and self-closing XHTML.
    for (media, close) in [(Media::Html, ">"), (Media::Xhtml, "/>")] {
        assert_head_boundary(
            media,
            &format!("<head><meta charset = \"utf-8\"{close}<title>Earlier</title></head>"),
            "",
        );
    }
}

#[test]
fn comment_terminators_do_not_borrow_opener_dashes() {
    // Synthetic: the bang is comment text until two dashes follow the opener.
    for media in [Media::Html, Media::Xhtml] {
        for opener in ["<!--!>", "<!---!>"] {
            assert_head_boundary(
                media,
                &format!("<head><title>Earlier</title>{opener}<meta property='og:title' content='Later'>--></head>"),
                "",
            );
        }
    }
    for short in ["<!-->", "<!--->"] {
        assert_head_boundary(
            Media::Xhtml,
            &format!("<title>Earlier</title>{short}<meta property='og:title' content='Later'/>--></head>"),
            "",
        );
    }
    for short in ["<!-->", "<!--->", "<!----!>", "<!-- note --!>"] {
        assert_head_boundary(
            Media::Html,
            &format!("{short}<title>Earlier</title></head>"),
            "",
        );
    }
}

#[test]
fn plain_script_does_not_hide_a_following_title() {
    // Synthetic: ordinary raw text, no legacy comment state or embedded tags.
    assert_head_boundary(
        Media::Html,
        "<script>/* note */</script><title>Earlier</title></head>",
        "",
    );
}

#[test]
fn ambiguous_script_stops_at_the_same_byte_in_every_chunking() {
    // Synthetic: an ordinary legacy script opener; only the preceding title may survive.
    for prefix in ["", "<title>Earlier</title>"] {
        let stop = format!("{prefix}<script><!--");
        let html = format!(
            "{stop}legacy script</script><meta property='og:title' content='Later'></head>"
        );
        let mut tags = Tags::default();
        for n in 0..stop.len() {
            assert_eq!(tags.end(&html.as_bytes()[..n]), None);
        }
        assert_eq!(tags.end(html.as_bytes()), Some(stop.len()));
        assert_eq!(
            scan(html.as_bytes(), HOST).map(|p| p.title),
            (!prefix.is_empty()).then(|| "Earlier".into())
        );
    }
}

#[test]
fn unsupported_xml_sections_end_metadata_scanning() {
    // Synthetic: XML CDATA is legal inside the head and inside an XHTML script.
    for section in ["<![CDATA[a > b]]>", "<script><![CDATA[a > b]]></script>"] {
        let html =
            format!("<title>Earlier</title>{section}<meta property='og:title' content='Later' />");
        assert_eq!(
            super::scan(html.as_bytes(), HOST, Media::Xhtml)
                .unwrap()
                .title,
            "Earlier"
        );
    }
}

#[test]
fn template_contents_are_not_a_reliable_head_boundary() {
    // Synthetic: templates can nest; a raw-name search cannot establish their end.
    let html=b"<title>Before</title><template><template></template></template><meta property='og:title' content='After'>";
    assert_eq!(scan(html, HOST).unwrap().title, "Before");
}

#[test]
fn html_noscript_ends_the_scan() {
    // Synthetic: a disabled-script fallback has a parsing mode the scanner does not track.
    assert_head_boundary(
        Media::Html,
        "<title>Earlier</title><noscript>",
        "Fallback text</noscript></head>",
    );
}

#[test]
fn xhtml_comment_inside_style_or_title_ends_the_scan() {
    // Synthetic: a legal XML comment inside an element the scanner treats as raw text.
    for name in ["style", "title"] {
        assert_head_boundary(
            Media::Xhtml,
            &format!("<title>Earlier</title><{name}><!--"),
            &format!("Note --></{name}></head>"),
        );
    }
}

#[test]
fn unfinished_tag_at_byte_cut_cannot_supply_a_field() {
    // Synthetic: the first 256 KiB ends in a quoted attribute; later bytes cannot close it.
    let unfinished = b"<meta property='og:title' content='";
    let mut html = b"<title>Kept</title>".to_vec();
    html.resize(MAX_BODY - unfinished.len(), b' ');
    html.extend_from_slice(unfinished);
    assert_eq!(html.len(), MAX_BODY);
    html.extend_from_slice(b"must not be read'>");
    assert_eq!(scan(&html, HOST).unwrap().title, "Kept");
    assert!(scan(unfinished, HOST).is_none());
}

#[test]
fn text_limits_count_characters_not_bytes() {
    // Synthetic: a 10,000-character title and overlong metadata values.
    let html = format!("<title>{}</title><meta property='og:site_name' content='{}'><meta name='description' content='{}'><meta property='og:image' content='https://x.invalid/{}'>", "海".repeat(10_000), "è".repeat(61), "ß".repeat(281), "x".repeat(2048));
    let page = scan(html.as_bytes(), HOST).unwrap();
    assert_eq!(page.title, "海".repeat(140));
    assert_eq!(page.site, "è".repeat(60));
    assert_eq!(page.description.unwrap(), "ß".repeat(280));
    assert_eq!(page.image, None);
}

#[test]
fn missing_empty_or_body_only_title_means_no_card() {
    // Synthetic: none of these gives the head a usable title.
    for html in [
        "<meta name='description' content='Only summary'>",
        "<title> &nbsp; \x01 </title>",
        "<title>Incomplete",
        "<head></head><title>Not in head</title>",
        "<body><title>Not in head</title>",
        "<meta property='og:title' content=' '><title>Incomplete",
    ] {
        assert!(scan(html.as_bytes(), HOST).is_none(), "accepted {html:?}");
    }
}
