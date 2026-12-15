//! Keyless web search for the `web_fetch` tool. No API key, no HTML-scraping house of cards:
//! results come from two *structured* endpoints that Bing serves without a challenge —
//! the RSS feed (`search?format=rss`) and its JSON API (`search?format=json`). Both carry the
//! real destination URL, so nothing has to be decoded out of a `bing.com/ck/a` redirect.
//! DuckDuckGo's HTML endpoints are kept as a last resort; they answer most datacenter IPs with
//! a bot challenge (HTTP 202 + an `anomaly.js` page), so their output is only used when it is
//! verifiably organic.
//!
//! Everything in here is pure string handling — no I/O, no network — which keeps the parsing
//! unit-testable against recorded pages. The curl side lives in [`super::webfetch`].

use serde_json::Value;

// entity decoding and whitespace collapsing are shared with the page reader (`webtext`)
use super::webtext::{collapse_ws, decode_entities};

/// One search hit: title, destination URL and snippet as the provider reported it.
#[derive(Debug)]
pub(super) struct WebResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// A provider's answer for one query. `results` is already filtered to organic hits; `note`
/// explains why a call yielded nothing usable (challenge, rate limit, parse miss) so the
/// caller can tell "the web has no answer" apart from "this provider blocked us".
#[derive(Debug)]
pub(super) struct SerpResponse {
    pub results: Vec<WebResult>,
    pub note: String,
}

impl SerpResponse {
    fn ok(results: Vec<WebResult>) -> Self {
        Self {
            results,
            note: String::new(),
        }
    }
    fn blocked(what: &str) -> Self {
        Self {
            results: Vec::new(),
            note: what.to_string(),
        }
    }
}

/// Percent-encode a query for use in a URL (`application/x-www-form-urlencoded` rules).
pub(super) fn percent_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Bing search URLs for one already-percent-encoded query. `setlang=en` keeps titles and
/// snippets in English even when the serving region would otherwise localize them; the HTML
/// variant is only a fallback (see the module docs).
pub(super) fn bing_urls(q: &str) -> [(&'static str, String); 3] {
    [
        (
            "bing-rss",
            format!("https://www.bing.com/search?q={q}&format=rss&mkt=en-US&setlang=en"),
        ),
        (
            "bing-json",
            format!("https://www.bing.com/search?q={q}&format=json&mkt=en-US&setlang=en"),
        ),
        (
            "bing-html",
            format!("https://www.bing.com/search?q={q}&mkt=en-US&setlang=en"),
        ),
    ]
}

/// DuckDuckGo's HTML endpoint — the last provider in the chain.
pub(super) fn ddg_url(q: &str) -> String {
    format!("https://html.duckduckgo.com/html/?q={q}")
}

/// Parse one provider body into results, given its name (`bing-rss`/`bing-json`/`bing-html`/
/// `duckduckgo`). Never fails: an unparseable or challenged page yields zero results plus a
/// note explaining what happened.
pub(super) fn parse_serp(provider: &str, body: &str) -> SerpResponse {
    if is_bot_challenge(body) {
        return SerpResponse::blocked("bot challenge");
    }
    let trimmed = body.trim_start();
    match provider {
        "bing-rss" => parse_bing_rss(trimmed),
        "bing-json" if trimmed.starts_with('{') => parse_bing_json(trimmed),
        // a JSON API that answered with markup (an error page) or nothing at all
        "bing-json" => SerpResponse::blocked("no usable payload"),
        _ if trimmed.starts_with('<') => parse_serp_html(provider, body),
        _ => SerpResponse::blocked("no usable payload"),
    }
}

/// Markers of a provider's/site's "prove you are human" interstitial instead of real content. Only
/// unambiguous phrasings belong here: the bare word `captcha` also appears in the markup of ordinary
/// pages (Wikipedia, GitHub), and calling one of those a challenge throws away good text.
const CHALLENGE_MARKERS: &[&str] = &[
    "challenge-form",          // DuckDuckGo's anomaly interstitial
    "anomaly.js",              // …and its script
    "cf-browser-verification", // Cloudflare
    "cf_chl_opt",              // …and its challenge variable
    "checking your browser",   // Cloudflare's waiting page
    "verify you are human",    // Cloudflare/Turnstile prompts
    "anubis_challenge",        // Anubis (self-hosted anti-bot)
    "unusual traffic",         // Google
    "enablejs?sei=",           // Google's JS-required redirect page
];

/// Challenge interstitials are tiny. A body larger than this is a real page that happens to contain
/// one of the markers, so it is never reported as blocked.
const CHALLENGE_MAX_BYTES: usize = 64 * 1024;

/// True when `body` is a bot challenge rather than content.
pub(super) fn is_bot_challenge(body: &str) -> bool {
    if body.len() > CHALLENGE_MAX_BYTES {
        return false;
    }
    let probe = body.to_ascii_lowercase();
    CHALLENGE_MARKERS.iter().any(|m| probe.contains(m))
}

// ---- Bing RSS -----------------------------------------------------------------------

/// Parse Bing's RSS feed. `<item>` blocks carry the real URL in `<link>`, so no redirect
/// decoding is needed; `<description>` holds the snippet (already entity-encoded).
fn parse_bing_rss(xml: &str) -> SerpResponse {
    let mut out = Vec::new();
    for item in tag_blocks(xml, "item") {
        let title = first_tag(item, "title");
        let url = decode_entities(&first_tag(item, "link")).trim().to_string();
        if !is_http_url(&url) || collapse_ws(&title).is_empty() {
            continue;
        }
        out.push(WebResult {
            title: collapse_ws(&strip_tags(&decode_entities(&title))),
            url,
            snippet: truncate_words(
                &collapse_ws(&strip_tags(&decode_entities(&first_tag(
                    item,
                    "description",
                )))),
                SERP_SNIPPET_WORDS,
            ),
        });
    }
    organic(out)
}

// ---- Bing JSON ----------------------------------------------------------------------

/// Parse Bing's JSON API (`format=json`): `webPages.value[]` with `name`, `url`, `snippet`.
fn parse_bing_json(body: &str) -> SerpResponse {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return SerpResponse::blocked("malformed JSON");
    };
    let Some(items) = v
        .pointer("/webPages/value")
        .and_then(Value::as_array)
        .or_else(|| v.pointer("/data").and_then(Value::as_array))
    else {
        return SerpResponse::blocked("no results payload");
    };
    let out = items.iter().filter_map(json_result).collect();
    organic(out)
}

/// One entry of Bing's JSON `webPages.value` array → a result, or `None` when it is not usable.
fn json_result(it: &Value) -> Option<WebResult> {
    let url = it.get("url")?.as_str()?.trim().to_string();
    let title = it.get("name")?.as_str()?;
    if !is_http_url(&url) || collapse_ws(title).is_empty() {
        return None;
    }
    Some(WebResult {
        snippet: truncate_words(
            &collapse_ws(it.get("snippet").and_then(Value::as_str).unwrap_or("")),
            SERP_SNIPPET_WORDS,
        ),
        title: collapse_ws(&strip_tags(title)),
        url,
    })
}

// ---- HTML SERPs (Bing markup + DuckDuckGo markup) -----------------------------------

/// Parse an HTML results page. Bing's shape (`<li class="b_algo">` with the title in `<h2>`)
/// and DuckDuckGo's (`result__a` / `result__snippet` anchors wrapping a redirect URL) are both
/// recognised; whichever matches decides how URLs are resolved.
fn parse_serp_html(provider: &str, html: &str) -> SerpResponse {
    let out = if provider == "duckduckgo" {
        parse_ddg_results(html)
    } else {
        parse_bing_results(html)
    };
    organic(out)
}

/// Organic results are the ones we can trust; anything that is not an http(s) URL (provider-internal
/// links, `javascript:` stubs) or has no title is dropped so it cannot be shown as a hit.
fn organic(results: Vec<WebResult>) -> SerpResponse {
    let kept = results
        .into_iter()
        .filter(|r| is_http_url(&r.url))
        .collect::<Vec<_>>();
    if kept.is_empty() {
        return SerpResponse::blocked("no organic results parsed");
    }
    SerpResponse::ok(kept)
}

/// Parse organic results from Bing's HTML SERP. Each result is a `<li class="b_algo">` block;
/// the title anchor lives in an `<h2>` (the site-name anchor `a.tilk` before it repeats the same
/// URL, so either works), and the snippet is the first `<p>` after the title. Blocks are sliced
/// between consecutive markers so page-level junk outside results cannot leak in.
fn parse_bing_results(html: &str) -> Vec<WebResult> {
    let starts = marker_positions(html, "b_algo");
    let mut out = Vec::new();
    for (idx, s) in starts.iter().enumerate() {
        // cap the block at the next marker; if Bing changed its markup and markers vanished,
        // a 20 KB window still bounds what one result can contribute
        let e = starts
            .get(idx + 1)
            .copied()
            .unwrap_or_else(|| (*s).saturating_add(20_000))
            .min(html.len());
        if let Some(r) = bing_block_result(&html[*s..e]) {
            out.push(r);
        }
    }
    out
}

/// Title/url/snippet of one `<li class="b_algo">` block, or `None` when it holds no result.
fn bing_block_result(block: &str) -> Option<WebResult> {
    let (title_html, href, after_anchor) = h2_anchor(block)?;
    let url = bing_result_url(&href);
    if !is_http_url(&url) || collapse_ws(&strip_tags(title_html)).trim().is_empty() {
        return None;
    }
    // snippet: first <p> after the title anchor — skips scripts/templates that precede it
    let snippet = regex_first(after_anchor, r"(?s)<p\b[^>]*>(.*?)</p>")
        .map(|raw| collapse_ws(&strip_tags(&decode_entities(raw))))
        .filter(|t| !t.is_empty())
        .unwrap_or_default();
    Some(WebResult {
        title: collapse_ws(&strip_tags(title_html)),
        url,
        snippet,
    })
}

/// The `(title markup, href, text after the anchor)` of a Bing block's `<h2><a>` — the result
/// title. Site-name anchors (`a.tilk`) appear earlier in the block and are ignored on purpose;
/// `after` starts just past that anchor so the caller can look for the snippet after it.
fn h2_anchor(block: &str) -> Option<(&str, String, &str)> {
    let (_, open_end) = tag_span(block, "h2")?;
    let a = next_anchor(&block[open_end..])?;
    let href = attr(a.attrs, "href")
        .map(|h| decode_entities(&h))
        .unwrap_or_default();
    Some((a.inner.trim(), href, &block[open_end + a.after..]))
}

/// Parse organic results from DuckDuckGo's HTML endpoint (`html.duckduckgo.com/html/`). Each
/// result has a `result__a` anchor whose href wraps the real URL in the `uddg` query parameter,
/// plus an optional `result__snippet` anchor. If DDG changes its markup this degrades to "no
/// results" rather than garbage output — which is why it sits last in the provider chain.
fn parse_ddg_results(html: &str) -> Vec<WebResult> {
    let titles = ddg_titles(html);
    let snippets = ddg_snippets(html);

    titles
        .iter()
        .enumerate()
        .map(|(i, (pos, url, title))| {
            let next = titles.get(i + 1).map(|t| t.0).unwrap_or(usize::MAX);
            // a snippet belongs to this result only if it sits between its title and the next
            // one — never steal a neighbour's snippet
            let snippet = snippets
                .iter()
                .find(|(p, _)| *p > *pos && *p < next)
                .map(|(_, s)| truncate_words(s, SERP_SNIPPET_WORDS))
                .unwrap_or_default();
            WebResult {
                title: title.clone(),
                url: url.clone(),
                snippet,
            }
        })
        .collect()
}

/// `(byte offset, href, text)` of every `result__a` anchor — the result titles.
fn ddg_titles(html: &str) -> Vec<(usize, String, String)> {
    anchors(html)
        .filter(|a| a.attrs.contains("result__a"))
        .filter_map(|a| {
            let text = collapse_ws(&strip_tags(a.inner));
            if text.trim().is_empty() {
                return None;
            }
            let href = attr(a.attrs, "href").map(|h| ddg_result_url(&decode_entities(&h)))?;
            Some((a.after, href, text))
        })
        .collect()
}

/// `(byte offset, text)` of every `result__snippet` anchor.
fn ddg_snippets(html: &str) -> Vec<(usize, String)> {
    anchors(html)
        .filter(|a| a.attrs.contains("result__snippet"))
        .map(|a| (a.after, collapse_ws(&strip_tags(a.inner))))
        .filter(|(_, text)| !text.trim().is_empty())
        .collect()
}

/// Resolve a Bing result href to the real URL. Redirect links (`bing.com/ck/a`) carry it in
/// `u=a1<base64url>`; anything else is used as-is, with protocol-relative fixed up.
fn bing_result_url(href_raw: &str) -> String {
    let href = decode_entities(href_raw.trim());
    if let Some(qs) = href.split('?').nth(1) {
        for pair in qs.split('&') {
            // the real URL is base64url-encoded in `u=a1…` on redirect links
            let url = pair
                .strip_prefix("u=")
                .and_then(|v| v.strip_prefix("a1"))
                .and_then(b64_url_decode);
            if let Some(url) = url {
                return url;
            }
        }
    }
    absolutize(&href)
}

/// Resolve a DDG result href to the real URL. Redirect links carry it in `uddg=` (percent-encoded).
fn ddg_result_url(href_raw: &str) -> String {
    let href = decode_entities(href_raw.trim());
    if let Some(qs) = href.split('?').nth(1) {
        for pair in qs.split('&') {
            if let Some(v) = pair.strip_prefix("uddg=") {
                return url_decode(v);
            }
        }
    }
    absolutize(&href)
}

/// Protocol-relative URLs (`//host/x`) are common in SERP markup; give them https.
fn absolutize(href: &str) -> String {
    match href.strip_prefix("//") {
        Some(rest) => format!("https://{rest}"),
        None => href.to_string(),
    }
}

/// True for URLs a result may point at — http(s) only, so provider-internal or scripted links
/// never reach the model as if they were search hits.
pub(super) fn is_http_url(url: &str) -> bool {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return false;
    }
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty() && host.contains('.')
}

// ---- small HTML helpers -------------------------------------------------------------

/// Byte offsets of every occurrence of `needle` in `html`.
fn marker_positions(html: &str, needle: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(p) = html[i..].find(needle) {
        out.push(i + p);
        i += p + needle.len();
    }
    out
}

/// Contents of every `<name>…</name>` block, in document order (used for RSS `<item>`).
fn tag_blocks<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(s) = rest.find(&open) {
        let after = &rest[s + open.len()..];
        let Some(e) = after.find(&close) else { break };
        out.push(&after[..e]);
        rest = &after[e + close.len()..];
    }
    out
}

/// Text of the first `<name>…</name>` element (raw, still entity-encoded).
fn first_tag(xml: &str, name: &str) -> String {
    let open = format!("<{name}>");
    let Some(s) = xml.find(&open) else {
        return String::new();
    };
    let after = &xml[s + open.len()..];
    match after.find(&format!("</{name}>")) {
        Some(e) => after[..e].to_string(),
        None => String::new(),
    }
}

/// Every `<a …>…</a>` in document order. Offsets are relative to `html`, so callers can compare
/// the position of two anchors (which snippet belongs to which result).
fn anchors(html: &str) -> impl Iterator<Item = Anchor<'_>> {
    let mut base = 0;
    std::iter::from_fn(move || {
        let rel = next_anchor(&html[base..])?;
        // resume after this anchor so the scan always advances
        let end = base + rel.after + rel.inner.len();
        let a = Anchor {
            attrs: rel.attrs,
            inner: rel.inner,
            after: base + rel.after,
        };
        base = end;
        Some(a)
    })
}

/// First `<a …>…</a>` in `html`: (attribute text, inner markup, offset of the tag). Anchors that
/// never close are skipped rather than swallowing the rest of the page.
fn next_anchor(html: &str) -> Option<Anchor<'_>> {
    let bytes = html.as_bytes();
    let mut i = 0;
    while let Some(rel) = find_byte(bytes, b'<', i) {
        if !html[rel + 1..].starts_with('a') || !is_tag_break(html, rel + 2) {
            i = rel + 1;
            continue;
        }
        let gt_rel = find_byte(bytes, b'>', rel)?;
        let inner_at = gt_rel + 1;
        if let Some(close_rel) = html[inner_at..].find("</a>") {
            return Some(Anchor {
                attrs: &html[rel + 2..gt_rel],
                inner: &html[inner_at..inner_at + close_rel],
                // one past the anchor's `>`, so callers can scan for what follows it
                after: inner_at,
            });
        }
        i = inner_at;
    }
    None
}

/// One `<a>` element found in markup.
struct Anchor<'a> {
    /// Everything between the tag name and its `>`.
    attrs: &'a str,
    /// The anchor's inner markup (may itself contain tags).
    inner: &'a str,
    /// Byte offset just past the opening tag — where following content starts.
    after: usize,
}

/// True when the byte at `at` ends a tag name (`>` or whitespace before the attributes).
fn is_tag_break(s: &str, at: usize) -> bool {
    match s.as_bytes().get(at) {
        None | Some(b'>') => true,
        Some(b) => b.is_ascii_whitespace(),
    }
}

/// First capture group of `re` in `html`. Compiled per call: this runs once per search result,
/// so a cached matcher would cost more than the compile.
fn regex_first<'h>(html: &'h str, re: &str) -> Option<&'h str> {
    let rx = regex::Regex::new(re).ok()?;
    rx.captures(html)?.get(1).map(|m| m.as_str())
}

/// Byte range of the first `<name …>` tag in `s`: (tag start, index just past its `>`). The name
/// must be followed by whitespace or `>`, so `<header>` never matches a search for `<h>`.
fn tag_span(s: &str, name: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while let Some(rel) = find_byte(bytes, b'<', i) {
        let after_name = rel + 1 + name.len();
        if s[rel + 1..]
            .get(..name.len())
            .is_some_and(|t| t.eq_ignore_ascii_case(name))
            && is_tag_break(s, after_name)
            && let Some(gt) = find_byte(bytes, b'>', rel)
        {
            return Some((rel, gt + 1));
        }
        i = rel + 1;
    }
    None
}

fn find_byte(hay: &[u8], needle: u8, from: usize) -> Option<usize> {
    hay[from..]
        .iter()
        .position(|b| *b == needle)
        .map(|p| from + p)
}

/// Value of `key="…"` (single or double quoted) inside a tag's attribute text. The key must start
/// at an attribute boundary, so `data-href` never answers for `href`.
fn attr(attrs: &str, key: &str) -> Option<String> {
    let mut from = 0usize;
    while let Some(at) = attrs[from..].find(key).map(|p| p + from) {
        from = at + key.len();
        if let Some(v) = quoted_value(attrs, at, key) {
            return Some(v);
        }
    }
    None
}

/// The value of `key=` starting at `at`, when it is a real attribute (boundary before the name,
/// `=` after it, quoted value).
fn quoted_value(attrs: &str, at: usize, key: &str) -> Option<String> {
    let after_key = attrs.get(at + key.len()..)?;
    if !after_key.starts_with('=') || !(at == 0 || attrs.as_bytes()[at - 1].is_ascii_whitespace()) {
        return None; // part of a longer name (`data-href`), or no value at all
    }
    let (quote, rest) = match after_key.as_bytes().get(1)? {
        q @ (b'"' | b'\'') => (*q as char, &after_key[2..]),
        _ => return None,
    };
    rest.get(..rest.find(quote)?).map(str::to_string)
}

/// Decode url-safe base64 (padding optional) to a UTF-8 string.
fn b64_url_decode(s: &str) -> Option<String> {
    let mut buf: u32 = 0;
    let mut bits = 0u32;
    let mut out: Vec<u8> = Vec::with_capacity(s.len() * 3 / 4);
    for c in s.chars() {
        let v = match c {
            'A'..='Z' => (c as u32) - ('A' as u32),
            'a'..='z' => (c as u32) - ('a' as u32) + 26,
            '0'..='9' => (c as u32) - ('0' as u32) + 52,
            '+' | '-' => 62,
            '/' | '_' => 63,
            '=' => break, // padding: stop
            _ => return None,
        };
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    String::from_utf8(out).ok()
}

/// Percent-decode a URL-encoded query value (`+` = space, form-encoding convention).
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => match u8::from_str_radix(&s[i + 1..i + 3], 16) {
                Ok(h) => {
                    out.push(h);
                    i += 3;
                }
                Err(_) => {
                    out.push(b'%');
                    i += 1;
                }
            },
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Drop HTML tags (no nesting in SERP anchor text) and decode entities.
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    decode_entities(&out)
}

const SERP_SNIPPET_WORDS: usize = 40;

/// Keep at most `words` whitespace-separated words, marking the cut with an ellipsis. Snippets
/// are truncated on word boundaries so the model never sees half a word as if it were content.
fn truncate_words(s: &str, words: usize) -> String {
    let mut kept = s
        .split_whitespace()
        .take(words)
        .collect::<Vec<_>>()
        .join(" ");
    if s.split_whitespace().count() > words {
        kept.push('…');
    }
    kept
}

#[cfg(test)]
mod tests;
