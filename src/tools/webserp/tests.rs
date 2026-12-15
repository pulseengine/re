//! Parsing tests against recorded provider pages (markup captured from live Bing/DDG responses),
//! so a change here shows up as a failing test instead of silently empty search results.

use super::*;

/// A Bing HTML SERP block in today's shape: site-name anchor (`a.tilk`) first, then the `<h2>`
/// title whose href is a `bing.com/ck/a` redirect carrying the real URL base64-encoded.
const BING_HTML: &str = r#"<html><body>
<p class="js-junk">var x = 1;</p>
<li class="b_algo" data-id iid=SERP.5350>
  <div class="b_tpcn"><a class="tilk" aria-label="rust-lang.org" href="https://www.bing.com/ck/a?!&amp;&amp;p=9fab&amp;u=a1aHR0cHM6Ly9ydXN0LWxhbmcub3JnLw&amp;ntb=1"><div class="tptxt"><cite>https://rust-lang.org</cite></div></a></div>
  <h2><a target="_blank" href="https://www.bing.com/ck/a?!&amp;&amp;p=9fab&amp;u=a1aHR0cHM6Ly9ydXN0LWxhbmcub3JnLw&amp;ntb=1"><strong>Rust Programming</strong> Language</a></h2>
  <div class="b_caption"><p class="b_lineclamp2">Hundreds of companies use Rust in production.</p></div>
</li>
<li class="b_algo"><h2><a href="//ex.com/a-b_c+d/e">Second &amp; Result</a></h2></li>
</body></html>"#;

#[test]
fn bing_html_yields_title_real_url_and_snippet() {
    let r = parse_bing_results(BING_HTML);
    assert_eq!(r.len(), 2, "{r:?}");
    // the redirect's u=a1<base64url> parameter decodes to the real URL, not a bing.com link
    assert_eq!(r[0].title, "Rust Programming Language");
    assert_eq!(r[0].url, "https://rust-lang.org/");
    assert_eq!(
        r[0].snippet,
        "Hundreds of companies use Rust in production."
    );
    // protocol-relative href fixed up; entity decoded in the title
    assert_eq!(r[1].url, "https://ex.com/a-b_c+d/e");
    assert_eq!(r[1].title, "Second & Result");
    assert!(r[1].snippet.is_empty());
}

#[test]
fn bing_rss_items_become_results() {
    let xml = r#"<?xml version="1.0"?><rss version="2.0"><channel>
<item><title>Rust Programming Language</title><link>https://rust-lang.org/</link><description>Hundreds of companies &amp; friends use Rust.</description></item>
<item><title>Broken</title><link>not-a-url</link><description>x</description></item>
<item><title>No link</title><description>y</description></item>
</channel></rss>"#;
    let resp = parse_serp("bing-rss", xml);
    assert_eq!(resp.results.len(), 1, "{resp:?}");
    assert_eq!(resp.note, "");
    assert_eq!(resp.results[0].title, "Rust Programming Language");
    assert_eq!(resp.results[0].url, "https://rust-lang.org/");
    assert_eq!(
        resp.results[0].snippet,
        "Hundreds of companies & friends use Rust."
    );
}

#[test]
fn bing_json_payload_is_parsed() {
    let body = r#"{"webPages":{"value":[
      {"name":"Rust Programming Language","url":"https://rust-lang.org/","snippet":"Fast &amp; safe."},
      {"name":"","url":"https://x.dev/"},
      {"name":"No url","snippet":"s"}]}}"#;
    let resp = parse_serp("bing-json", body);
    assert_eq!(resp.results.len(), 1, "{resp:?}");
    assert_eq!(resp.results[0].url, "https://rust-lang.org/");
    // a JSON snippet is taken verbatim (no HTML involved)
    assert_eq!(resp.results[0].snippet, "Fast &amp; safe.");
}

#[test]
fn ddg_html_yields_title_url_and_own_snippet() {
    let html = r#"<html><body>
<div class="result results_links web-result">
  <h2 class="result__title"><a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2Fbooks%2Frust&amp;rut=xyz123" class='result__a'>The Rust Programming Language</a></h2>
  <a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2Fbooks%2Frust">Rust empowers everyone to build reliable software.</a>
</div>
<div class="result results_links web-result">
  <h2 class="result__title"><a href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa%26b%3D1&amp;rut=abc" class='result__a'>Second &amp; Result</a></h2>
</div>
</body></html>"#;
    let r = parse_ddg_results(html);
    assert_eq!(r.len(), 2, "{r:?}");
    assert_eq!(r[0].title, "The Rust Programming Language");
    assert_eq!(r[0].url, "https://rust-lang.org/books/rust");
    assert_eq!(
        r[0].snippet,
        "Rust empowers everyone to build reliable software."
    );
    // entities decoded in the title; the & inside the URL comes from %26, not the separator
    assert_eq!(r[1].title, "Second & Result");
    assert_eq!(r[1].url, "https://example.com/a&b=1");
    // a result without its own snippet must not steal the previous one's
    assert!(r[1].snippet.is_empty());
}

#[test]
fn provider_providers_are_tried_in_order() {
    let urls = bing_urls("rust%20lang");
    assert_eq!(urls[0].0, "bing-rss");
    assert_eq!(urls[1].0, "bing-json");
    assert_eq!(urls[2].0, "bing-html");
    assert!(
        urls[0]
            .1
            .starts_with("https://www.bing.com/search?q=rust%20lang&format=rss")
    );
    assert!(ddg_url("rust").starts_with("https://html.duckduckgo.com/html/?q=rust"));
}

#[test]
fn challenges_and_empty_payloads_are_reported_not_guessed() {
    // DDG's 202 interstitial and Google's JS-required page are challenges, not "no results"
    assert!(is_bot_challenge(
        r#"<form id="challenge-form" action="//duckduckgo.com/anomaly.js?sv=lite&q=x"></form>"#
    ));
    assert!(!is_bot_challenge(
        "<html><body>real results here</body></html>"
    ));
    assert!(is_bot_challenge(
        r#"<noscript><meta content="0;url=/httpservice/retry/enablejs?sei=abc"></noscript>"#
    ));
    // a large page that merely mentions captcha (Wikipedia, GitHub) is content, not a challenge:
    // reporting it as blocked used to discard the whole page
    let big = format!(
        "<html><body>{}<p>captcha</p></body></html>",
        "x".repeat(CHALLENGE_MAX_BYTES)
    );
    assert!(!is_bot_challenge(&big));
    assert!(is_bot_challenge("Just a moment... checking your browser"));

    let resp = parse_serp(
        "duckduckgo",
        "<html><body>anomaly.js challenge-form</body></html>",
    );
    assert!(resp.results.is_empty());
    assert_eq!(resp.note, "bot challenge");

    // a JSON provider answering with HTML must not be reported as "the web has no answer"
    let resp = parse_serp("bing-json", "<html><body>oops</body></html>");
    assert_eq!(resp.note, "no usable payload");
    let resp = parse_serp("bing-json", "{not json");
    assert_eq!(resp.note, "malformed JSON");
    // a clean 200 with no organic results parses to nothing but stays an empty note
    let resp = parse_serp("bing-rss", "<rss><channel></channel></rss>");
    assert!(resp.results.is_empty());
    assert_eq!(resp.note, "no organic results parsed");
}

#[test]
fn non_http_urls_never_become_results() {
    let xml = r#"<rss><item><title>x</title><link>javascript:void(0)</link></item>
<item><title>y</title><link>/relative/path</link></item></rss>"#;
    assert!(parse_serp("bing-rss", xml).results.is_empty());
    assert!(is_http_url("https://rust-lang.org/"));
    assert!(!is_http_url("ftp://example.com/x"));
}

#[test]
fn attribute_and_tag_scanners_respect_boundaries() {
    // `data-href` must not answer for `href`, and `<header>` must not match a search for `<h`
    assert_eq!(attr(r#"class="tilk" data-href="/x""#, "href"), None);
    assert_eq!(
        attr(r#"target="_blank" href='https://a.dev/x?q=1'"#, "href").as_deref(),
        Some("https://a.dev/x?q=1")
    );
    assert!(tag_span("<header>x</header>", "h").is_none());
    assert_eq!(tag_span("<h2 id=a>title</h2>", "h2"), Some((0, 9)));
    // an anchor that never closes must not swallow the rest of the page
    let found = anchors(r#"<a href="/x">open <a class="result__a" href="/y">next</a>"#).count();
    assert_eq!(found, 1);
}

#[test]
fn snippets_are_cut_on_word_boundaries() {
    assert_eq!(truncate_words("one two three", 3), "one two three");
    assert_eq!(truncate_words("one two three four", 2), "one two…");
    assert_eq!(collapse_ws("  a \n\t b "), "a b");
}

#[test]
fn entity_and_url_decoders_handle_named_numeric_and_percent_refs() {
    assert_eq!(
        decode_entities("a &amp; b &#x27;c&#39; &lt;d&gt;"),
        "a & b 'c' <d>"
    );
    // a bare '&' without ';' stays literal
    assert_eq!(decode_entities("5 & 6"), "5 & 6");
    assert_eq!(
        url_decode("https%3A%2F%2Fa.com%2Fx%2By%3D1"),
        "https://a.com/x+y=1"
    );
    assert_eq!(url_decode("a+b+c"), "a b c");
}

#[test]
fn percent_encode_matches_form_encoding_rules() {
    assert_eq!(percent_encode(b"rust lang"), "rust%20lang");
    assert_eq!(percent_encode(b"a+b&c=d"), "a%2Bb%26c%3Dd");
    assert_eq!(percent_encode(b"~ok-_.x"), "~ok-_.x"); // unreserved pass through
}

#[test]
fn b64_url_decode_handles_urlsafe_and_missing_padding() {
    assert_eq!(
        b64_url_decode("aHR0cHM6Ly9ydXN0LWxhbmcub3Jn").as_deref(),
        Some("https://rust-lang.org")
    );
    // url-safe alphabet: - and _ stand in for + and /
    assert_eq!(
        b64_url_decode("aHR0cHM6Ly9leC5jb20vYS1iX2MrZC9l").as_deref(),
        Some("https://ex.com/a-b_c+d/e")
    );
    // invalid character → None, not a panic
    assert!(b64_url_decode("abc$def").is_none());
}
