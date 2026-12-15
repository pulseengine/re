//! Tests for URL vetting and the HTML → text conversion (recorded-page fixtures, no network).

use super::*;

/// Ranges a gateway or a reserved block can turn into a private reach.
#[test]
fn translated_and_reserved_addresses_are_not_public() {
    for a in [
        "64:ff9b::a00:1",      // NAT64 of 10.0.0.1
        "64:ff9b::7f00:1",     // NAT64 of 127.0.0.1
        "64:ff9b:1::1",        // local-use NAT64
        "2002:c0a8:101::1",    // 6to4 of 192.168.1.1
        "2001:0:4136:e378::1", // Teredo
        "2001:db8::1",
        "::a00:1", // IPv4-compatible 10.0.0.1
        "198.18.0.1",
        "198.19.255.1",
        "240.0.0.1",
        "255.255.255.255",
        "192.0.0.8",
        "192.0.2.1",
        "198.51.100.1",
        "203.0.113.1",
    ] {
        assert!(!is_public_ip(&a.parse().unwrap()), "{a}");
    }
    for a in [
        "64:ff9b::808:808",
        "2002:808:808::1",
        "8.8.8.8",
        "2606:4700::1111",
    ] {
        assert!(is_public_ip(&a.parse().unwrap()), "{a}");
    }
}

#[test]
fn url_split_and_public_ip_rules() {
    assert_eq!(
        split_http_url("https://example.com/a?b").unwrap(),
        ("example.com".into(), 443)
    );
    assert_eq!(
        split_http_url("http://h:8080/x").unwrap(),
        ("h".into(), 8080)
    );
    assert_eq!(
        split_http_url("http://[::1]:9/x").unwrap(),
        ("::1".into(), 9)
    );
    assert!(split_http_url("file:///etc/passwd").is_err());
    assert!(split_http_url("http://user@host/").is_err());
    for bad in [
        "127.0.0.1",
        "10.1.2.3",
        "192.168.0.1",
        "169.254.169.254",
        "100.64.0.1",
        "0.0.0.0",
        "::1",
        "fc00::1",
        "fe80::1",
        "::ffff:127.0.0.1",
    ] {
        assert!(
            !is_public_ip(&bad.parse().unwrap()),
            "{bad} must be refused"
        );
    }
    for ok in ["93.184.216.34", "8.8.8.8", "2606:4700::1111"] {
        assert!(is_public_ip(&ok.parse().unwrap()), "{ok} is public");
    }
}

#[test]
fn html_to_text_strips_markup_and_keeps_paragraphs() {
    let h = concat!(
        "<html><head><title>Hi &amp; bye</title><style>p{x:y}</style></head>",
        "<body><h1>Head</h1><script>var a=1<2;</script>",
        "<p>one <b>two</b></p><div><p>three</p></div>",
        "<nav>Skip to main content</nav><noscript>enable js</noscript></body></html>"
    );
    let t = html_to_text(h);
    // the title leads, once — not repeated as body text
    let heading = t.lines().next().unwrap_or("");
    assert_eq!(heading, "Title: Hi & bye", "{t}");
    assert_eq!(t.matches("Hi & bye").count(), 1, "{t}");
    // block boundaries become single line breaks; inline markup does not
    assert!(t.contains("Head\none two\nthree"), "{t:?}");
    // code blocks and their content are gone, along with navigation chrome
    for junk in ["var a", "p{x", "Skip to main content", "enable js"] {
        assert!(!t.contains(junk), "still contains {junk:?}: {t}");
    }
}

#[test]
fn html_to_text_drops_repeated_boilerplate_and_is_capped() {
    // the same short line twice (a common artifact of nested block tags) collapses to one
    let h = "<html><body><div><p>Same</p></div><div>Same</div></body></html>";
    assert_eq!(html_to_text(h), "Same");

    // a long page is capped instead of swallowing the whole tool output
    let mut big = String::from("<html><body>");
    for i in 0..4_000 {
        big.push_str(&format!(
            "<p>paragraph number {i} with some more words to fill it out</p>"
        ));
    }
    big.push_str("</body></html>");
    let t = html_to_text(&big);
    // the cap stops the body text (the heading and the last line may push past it slightly)
    let total: usize = t.chars().count();
    assert!(
        (WEB_TEXT_MAX_CHARS..=WEB_TEXT_MAX_CHARS + 500).contains(&total),
        "cap not honoured: {total} chars"
    );
    assert!(t.contains("paragraph number 0"), "{t}");
}

#[test]
fn dropped_elements_take_their_content_with_them() {
    // script/style/svg/template carry code or markup, never prose — and a nested one leaves nothing
    let h = "<div><script>var leak = 1;</script><p>kept</p><style>p{x:y}</style></div>";
    let t = html_to_text(h);
    assert_eq!(t, "kept", "{t}");
    // navigation chrome goes with its links
    let h = "<nav>Skip to main content<a href='/x'>Home</a></nav><p>body text</p>";
    assert_eq!(html_to_text(h), "body text");
    // an unterminated dropped element removes the rest rather than leaking it
    assert_eq!(html_to_text("<p>keep</p><script>var leak = 1;"), "keep");
}

#[test]
fn a_stray_angle_bracket_in_code_does_not_swallow_the_page() {
    // `var a = 1 < 2` used to read `<` as a tag, leaving the scanner inside <script> forever and
    // dropping every line after it — the page came back as its title alone
    let h = concat!(
        "<html><body><p>before</p><script>if (a < b && c > d) { go(); }</script>",
        "<p>after</p></body></html>"
    );
    assert_eq!(html_to_text(h), "before\nafter");
    // an unterminated raw element still removes the rest rather than leaking it as prose
    assert!(!html_to_text("<p>keep</p><style>p { color: red").contains("color"));
}

#[test]
fn comments_are_markup_not_prose() {
    // two comments with real markup between them: skipping to the *second* terminator (the first `>`
    // inside a comment is not its end) used to eat everything in between, title included
    let h = concat!(
        "<html><head><!-- generated by mdBook --><title>Real Title</title></head>",
        "<body><p>first</p><!-- another note --><p>second</p><!-- tail --></body></html>"
    );
    assert_eq!(html_to_text(h), "Title: Real Title\n\nfirst\nsecond");
    // a comment's own text is markup-shaped and never becomes a line, even with `<` and `>` inside
    let h = "<!-- a nav comment with <b>markup</b> and a > sign --><p>real text</p><!-- tail -->";
    assert_eq!(html_to_text(h), "real text");
}

#[test]
fn void_elements_do_not_leave_a_dropped_element_open() {
    // `<form>`/`<svg>` around void elements: if `<meta>`/`<input>`/`<path/>` stayed on the element
    // stack, a dropped ancestor never closed and the rest of the page was discarded as chrome
    let h = concat!(
        "<html><body><div><form action='/s'><input name='q'><link rel='x'><br></form>",
        "<svg viewBox='0 0 1 1'><path d='M0 0'/></svg></div>",
        "<p>the article text</p></body></html>"
    );
    assert_eq!(html_to_text(h), "the article text");
}

#[test]
fn content_sniffing_tells_html_and_json_apart() {
    assert!(looks_like_html("\n\n  <!doctype html><html><body>hi"));
    assert!(!looks_like_html("plain text, no markup at all"));
    // a stray "<html" deep in prose is not a document (the probe only looks at the head)
    assert!(!looks_like_html(&format!("{} <html>", "x".repeat(300))));
    assert!(looks_like_json(r#"{"a":1}"#));
    assert!(looks_like_json("[1, 2]"));
    assert!(!looks_like_json("not json"));
}

#[test]
fn page_text_keeps_documents_and_refuses_binaries() {
    let html = "<html><head><title>T</title></head><body><p>hello <b>world</b></p></body></html>";
    assert!(page_text("text/html; charset=utf-8", html).is_some());
    // no Content-Type: sniffed from the body
    assert!(page_text("", html).is_some());
    assert_eq!(
        page_text("application/json", "{\"a\":1}").as_deref(),
        Some("{\"a\":1}")
    );
    assert_eq!(
        page_text("text/plain", "just text").as_deref(),
        Some("just text")
    );
    // an image or a PDF is refused instead of dumped as mojibake
    assert!(page_text("image/png", "\u{8}PNG").is_none());
    assert!(page_text("application/pdf", "%PDF-1.4").is_none());
}

#[test]
fn code_inside_a_script_is_never_read_as_markup() {
    // a `</main>` or `<article>` written inside JS must not end (or start) the content region
    let h = concat!(
        "<html><body><script>const s = '</main>'; const t = '<article>';</script>",
        "<main><p>the real article body text stays intact</p></main></body></html>"
    );
    assert_eq!(html_to_text(h), "the real article body text stays intact");
}
