//! Reading a fetched page: URL/host vetting and the HTML → text conversion used by `web_fetch`.
//! Pure string handling — no I/O — so it is unit-testable without a network. The curl side lives in
//! [`super::webfetch`]; SERP parsing lives in [`super::webserp`].

use anyhow::Result;

/// Parse `http(s)://host[:port]/...` → (host, port). Rejects other schemes and userinfo.
pub(super) fn split_http_url(url: &str) -> Result<(String, u16), String> {
    let (default_port, rest) = if let Some(r) = url.strip_prefix("https://") {
        (443u16, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (80u16, r)
    } else {
        return Err("only http:// and https:// URLs are supported".into());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err("invalid URL (empty host or userinfo not allowed)".into());
    }
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (h, after) = v6.split_once(']').ok_or("invalid IPv6 host")?;
        (
            h.to_string(),
            after
                .strip_prefix(':')
                .and_then(|p| p.parse().ok())
                .unwrap_or(default_port),
        )
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (
            h.to_string(),
            p.parse().map_err(|_| "invalid port".to_string())?,
        )
    } else {
        (authority.to_string(), default_port)
    };
    Ok((host, port))
}

/// True only for globally routable addresses (no loopback/private/link-local/CGNAT/ULA).
pub(super) fn is_public_ip(ip: &std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            !(v.is_loopback()
                || v.is_private()
                || v.is_link_local()
                || v.is_unspecified()
                || v.is_broadcast()
                || v.is_multicast()
                || (o[0] == 100 && (64..128).contains(&o[1]))
                || o[0] == 0
                || o[0] >= 240 // reserved, and the broadcast address
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // benchmarking
                || (o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2)) // IETF, documentation
                || (o[0] == 198 && o[1] == 51 && o[2] == 100)
                || (o[0] == 203 && o[1] == 0 && o[2] == 113))
        }
        IpAddr::V6(v) => {
            if let Some(m) = v.to_ipv4_mapped() {
                return is_public_ip(&IpAddr::V4(m));
            }
            let s = v.segments();
            // Addresses that carry an IPv4 address a gateway would reach: judged by that address.
            let embedded = |hi: u16, lo: u16| {
                let [a, b] = hi.to_be_bytes();
                let [c, d] = lo.to_be_bytes();
                IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, d))
            };
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return is_public_ip(&embedded(s[6], s[7])); // NAT64
            }
            if s[0] == 0x2002 {
                return is_public_ip(&embedded(s[1], s[2])); // 6to4
            }
            let seg0 = s[0];
            !(v.is_loopback()
                || (s[0] == 0x64 && s[1] == 0xff9b) // local-use NAT64, 64:ff9b:1::/48
                || (s[0] == 0x2001 && s[1] == 0) // Teredo
                || (s[0] == 0x2001 && s[1] == 0xdb8) // documentation
                || s[..6] == [0; 6] // IPv4-compatible, deprecated
                || v.is_unspecified()
                || v.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00
                || (seg0 & 0xffc0) == 0xfe80)
        }
    }
}

/// True when the body starts like an HTML document (after any BOM/whitespace). Used when a server
/// serves HTML without saying so in `Content-Type`.
pub(super) fn looks_like_html(body: &str) -> bool {
    let head = body.trim_start();
    let probe: String = head
        .chars()
        .take(200)
        .flat_map(char::to_lowercase)
        .collect();
    probe.starts_with("<!doctype html") || probe.contains("<html")
}

/// True when the whole trimmed body parses as JSON — how a document API is recognised without a
/// `Content-Type` to trust.
pub(super) fn looks_like_json(body: &str) -> bool {
    let t = body.trim_start();
    (t.starts_with('{') || t.starts_with('['))
        && serde_json::from_str::<serde_json::Value>(t).is_ok()
}

/// Elements removed together with their content: code/markup that is never page prose, plus the UI
/// chrome every page repeats.
const DROPPED_TAGS: &[&str] = &[
    "script", "style", "noscript", "svg", "template", "nav", "aside", "form", "title",
];

/// Elements whose *content* is code rather than markup, so a `<` inside it (in a comparison, a
/// string) would otherwise be mistaken for a tag and desynchronise the whole walk. Their content —
/// closing tag included — is skipped by [`pieces`] instead of being walked element by element.
const RAW_TEXT_TAGS: &[&str] = &["script", "style"];

/// Elements that have no content and no end tag (`<meta …>`, `<br>`, `<img …>`). Pushing them on the
/// element stack would leave a dropped one ("open" forever inside a `<form>` or `<svg>`) swallowing
/// the rest of the page.
const VOID_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

/// Tags that end a line of text, so the extracted prose keeps paragraphs and headings apart.
const BLOCK_TAGS: &[&str] = &[
    "p",
    "div",
    "br",
    "li",
    "ul",
    "ol",
    "tr",
    "td",
    "th",
    "table",
    "section",
    "article",
    "header",
    "footer",
    "main",
    "figure",
    "blockquote",
    "pre",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
];

/// HTML → text: keep what a reader would see. Script/style/svg/navigation content is dropped, tags
/// become line breaks at block boundaries, the `<title>` leads (once), repeated and boilerplate
/// lines are removed, and the result is capped so one huge page cannot crowd out the tool result.
pub(super) fn html_to_text(html: &str) -> String {
    let title = extract_title(html);
    let mut lines = Vec::new();
    // Read the page's own region first when it has one: the header, sidebar and footer chrome around
    // it would otherwise crowd out — or push past the cap — the text a reader came for. A region that
    // holds too little to be the content falls back to the whole document.
    if let Some(region) = content_region(html) {
        collect_lines(region, &mut lines);
    }
    if lines.iter().map(|l| l.len()).sum::<usize>() < MIN_CONTENT_CHARS {
        lines.clear();
        collect_lines(html, &mut lines);
    }
    match title.filter(|_| !lines.is_empty()) {
        Some(t) => format!("Title: {t}\n\n{}", lines.join("\n")),
        None => lines.join("\n"),
    }
}

/// Walk the document once, appending readable lines to `out` (stopping at [`WEB_TEXT_MAX_CHARS`]).
fn collect_lines(html: &str, out: &mut Vec<String>) {
    // open elements as (name, dropped?) — while a dropped element is on the stack its text is skipped
    let mut stack: Vec<(&str, bool)> = Vec::new();
    let mut chars = 0usize;
    let mut pending = String::new(); // prose since the last block boundary

    for piece in pieces(html) {
        match piece {
            // Prose is only collected outside a dropped element, so `<nav>`/`<noscript>` content
            // never reaches a line — and a stray `</nav>` cannot release text that was already gone.
            Piece::Text(text) if !in_dropped(&stack) => pending.push_str(&decode_entities(text)),
            Piece::Tag(tag) => {
                let name = tag_name(tag);
                // raw-text elements were skipped whole by the scanner: nothing to track, but the
                // prose before them still ends here rather than running into what follows
                if is_raw_text(name) {
                    chars = flush_lines(&std::mem::take(&mut pending), out, chars);
                    continue;
                }
                if tag.starts_with("</") {
                    close_element(&mut stack, name);
                } else if !is_void(tag, name) {
                    stack.push((name, is_dropped(name)));
                }
                // a block boundary ends the line; text held inside a dropped element is not flushed
                let boundary = is_block_tag(tag) || is_dropped(name);
                if boundary && !in_dropped(&stack) {
                    chars = flush_lines(&std::mem::take(&mut pending), out, chars);
                }
            }
            Piece::Text(_) => {} // inside a dropped element: not prose
        }
    }
    if !in_dropped(&stack) {
        flush_lines(&pending, out, chars); // the tail of the document, after the last tag
    }
}

/// The page's own content container, when it has one: `<main>` or `<article>` marks the text a reader
/// came for, as opposed to the site chrome around it.
const CONTENT_TAGS: &[&str] = &["main", "article"];

/// Fewer characters than this in the chosen region means it was not really the content (a teaser, an
/// error box), so the whole document is read instead.
const MIN_CONTENT_CHARS: usize = 300;

/// The inside of the first `<main>`/`<article>` element that closes properly, or `None`.
fn content_region(html: &str) -> Option<&str> {
    let mut from = 0usize;
    while from < html.len() {
        let open = from + html[from..].find('<')?;
        let tag_end = open + html[open..].find('>')? + 1;
        let tag = &html[open..tag_end];
        let name = tag_name(tag);
        // code inside script/style is never markup, so it cannot open the content region either
        if !tag.starts_with("</") && is_raw_text(name) {
            from = raw_element_end(html, name, tag_end);
            continue;
        }
        if !tag.starts_with("</") && named(CONTENT_TAGS, name) && !is_void(tag, name) {
            return element_inner(html, name, tag_end);
        }
        from = tag_end;
    }
    None
}

/// Text between a start tag ending at `from` and the matching close tag of `name`, nesting counted.
/// `None` when the element never closes — an unbalanced document is read as a whole instead.
fn element_inner<'h>(html: &'h str, name: &str, from: usize) -> Option<&'h str> {
    let mut depth = 1usize;
    let mut i = from;
    while i < html.len() {
        let at = i + html[i..].find('<')?;
        let end = at + html[at..].find('>')? + 1;
        let tag = &html[at..end];
        let inner_name = tag_name(tag);
        i = end;
        // the same skip as in [`pieces`]: a `</main>` written inside code is not a close tag
        if !tag.starts_with("</") && is_raw_text(inner_name) {
            i = raw_element_end(html, inner_name, end);
            continue;
        }
        if !inner_name.eq_ignore_ascii_case(name) {
            continue;
        }
        if tag.starts_with("</") {
            depth -= 1;
            if depth == 0 {
                return Some(&html[from..at]);
            }
        } else if !is_void(tag, inner_name) {
            depth += 1;
        }
    }
    None
}

/// Elements still open that are marked as dropped.
fn in_dropped(stack: &[(&str, bool)]) -> bool {
    stack.iter().any(|(_, dropped)| *dropped)
}

/// Close the innermost element of this name; a stray close tag changes nothing. Names are compared
/// without case, so `</DIV>` closes `<div>`.
fn close_element(stack: &mut Vec<(&str, bool)>, name: &str) {
    if let Some(pos) = stack
        .iter()
        .rposition(|(n, _)| n.eq_ignore_ascii_case(name))
    {
        stack.remove(pos);
    }
}

/// Split collected prose into lines, appending the readable ones to `out`; returns the characters
/// consumed so far so the caller can stop at [`WEB_TEXT_MAX_CHARS`].
fn flush_lines(text: &str, out: &mut Vec<String>, mut chars: usize) -> usize {
    for raw in text.split('\n') {
        let line = collapse_ws(raw); // trims too, so edge breaks never become empty lines
        if line.is_empty() || is_boilerplate_line(&line) || out.last().is_some_and(|l| *l == line) {
            continue; // chrome ("Skip to main content") and markup-stutter repeats
        }
        chars += line.chars().count();
        if chars > WEB_TEXT_MAX_CHARS {
            return chars; // stop at the cap instead of scanning (and copying) the whole page
        }
        out.push(line);
    }
    chars
}

/// One piece of a document as the walk sees it.
enum Piece<'a> {
    /// Text outside markup — what a reader sees (still entity-encoded).
    Text(&'a str),
    /// One `<…>` tag, as it appears in the source.
    Tag(&'a str),
}

/// Every piece of `html` in document order: prose between tags and the tags themselves. Comments and
/// [`RAW_TEXT_TAGS`] elements are skipped whole — their content is neither markup to walk nor prose to
/// keep, and a `<` inside it would otherwise be read as a tag.
fn pieces(html: &str) -> impl Iterator<Item = Piece<'_>> {
    let mut from = 0usize;
    std::iter::from_fn(move || {
        while from < html.len() {
            let Some(rel) = html[from..].find('<') else {
                // no markup left: the rest of the document is prose
                let tail = &html[from..];
                from = html.len();
                return Some(Piece::Text(tail));
            };
            let open = from + rel;
            if open > from {
                let text = &html[from..open];
                from = open;
                return Some(Piece::Text(text));
            }
            match markup_at(html, open)? {
                Markup::Whole(end) => from = end,
                Markup::Tag(tag, end) => {
                    from = end;
                    return Some(Piece::Tag(tag));
                }
            }
        }
        None
    })
}

/// What the markup starting at `open` contributes to the walk.
enum Markup<'a> {
    /// This tag, and where scanning resumes after it.
    Tag(&'a str, usize),
    /// Nothing: a comment or raw-text element whose whole span (content included) is skipped.
    Whole(usize),
}

/// Classify the markup at `open`. A `<` that never opens a tag ends the scan rather than swallowing
/// the rest of the page.
fn markup_at(html: &str, open: usize) -> Option<Markup<'_>> {
    // A comment is handled first and by its own terminator: the first `>` inside it is not where it
    // ends, so searching for `-->` from there would skip past the next comment and eat real markup.
    if let Some(rest) = html[open..].strip_prefix("<!--") {
        let end = rest
            .find("-->")
            .map(|c| open + 4 + c + 3)
            .unwrap_or(html.len());
        return Some(Markup::Whole(end));
    }
    let end = open + html[open..].find('>')? + 1;
    let tag = &html[open..end];
    let name = tag_name(tag);
    if !tag.starts_with("</") && is_raw_text(name) {
        return Some(Markup::Whole(raw_element_end(html, name, end)));
    }
    Some(Markup::Tag(tag, end))
}

/// One past `</name…>` of a raw-text element, or the end of the document when it never closes (an
/// unterminated `<script>` must not leak its remainder as prose).
fn raw_element_end(html: &str, name: &str, from: usize) -> usize {
    let mut i = from;
    while let Some(rel) = html[i..].find('<') {
        let at = i + rel;
        if closes_raw_tag(&html[at..], name) {
            return html[at..]
                .find('>')
                .map(|gt| at + gt + 1)
                .unwrap_or(html.len());
        }
        i = at + 1;
    }
    html.len()
}

/// True when `s` starts with the closing tag of the raw-text element `name` (`</script`, any case).
fn closes_raw_tag(s: &str, name: &str) -> bool {
    let Some(rest) = s.strip_prefix('<').and_then(|r| r.strip_prefix('/')) else {
        return false;
    };
    let mut bytes = rest.as_bytes();
    for want in name.bytes() {
        match bytes.first() {
            Some(&b) if b.eq_ignore_ascii_case(&want) => bytes = &bytes[1..],
            _ => return false,
        }
    }
    true
}

/// Roughly 20k characters of page text — enough for an article, bounded so the global output cap
/// still leaves room for whatever else is in the tool result.
const WEB_TEXT_MAX_CHARS: usize = 20_000;

/// Text of the document's `<title>`, if it has one.
fn extract_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let at = lower.find("<title")?;
    let gt = lower[at..].find('>')? + at + 1;
    let end = lower[gt..].find("</title")? + gt;
    let title = collapse_ws(&decode_entities(&html[gt..end]));
    (!title.is_empty()).then_some(title)
}

/// True when this element's content is dropped along with it.
fn is_dropped(name: &str) -> bool {
    named(DROPPED_TAGS, name)
}

/// True for [`RAW_TEXT_TAGS`] elements, whose content the scanner skips whole.
fn is_raw_text(name: &str) -> bool {
    named(RAW_TEXT_TAGS, name)
}

/// True when a start tag opens nothing that can be closed: an HTML void element (`<br>`, `<meta>`) or
/// any self-closing tag (`<path … />` from inline SVG).
fn is_void(tag: &str, name: &str) -> bool {
    tag.ends_with("/>") || named(VOID_TAGS, name)
}

/// Membership test that ignores case (markup mixes `<DIV>` and `</div>`).
fn named(names: &[&str], name: &str) -> bool {
    names.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// Tag name of `<name …>`, without the leading `/` of a closing tag, as it appears in the source.
fn tag_name(tag: &str) -> &str {
    let body = tag.trim_start_matches(['<', '/']);
    let end = body
        .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
        .unwrap_or(body.len());
    &body[..end]
}

/// True for tags that should break the line (`<p>`, `</div>`, `<br/>`, …).
fn is_block_tag(tag: &str) -> bool {
    named(BLOCK_TAGS, tag_name(tag))
}

/// Navigation and UI chrome that every page repeats and no reader wants: short lines ending in the
/// usual affordances ("Skip to main content", "Sign in", "Menu").
fn is_boilerplate_line(line: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        "skip to main content",
        "skip to content",
        "toggle navigation",
        "toggle menu",
        "open menu",
        "sign in",
        "log in",
        "login",
        "subscribe",
        "cookie settings",
        "manage cookies",
        "enable javascript",
        "javascript is required",
        "we use cookies",
    ];
    let lower = line.to_lowercase();
    lower.chars().count() <= 40 && SUFFIXES.iter().any(|s| lower.ends_with(s))
}

/// Readable text for a fetched body, or `None` when it is not something we can read. HTML keeps its
/// structure as line breaks; plain text and JSON pass through; everything else (images, archives,
/// binaries) is refused rather than dumped as mojibake.
pub(super) fn page_text(content_type: &str, body: &str) -> Option<String> {
    let ctype = content_type.to_ascii_lowercase();
    if ctype.contains("html") || looks_like_html(body) {
        return Some(html_to_text(body));
    }
    if ctype.contains("json") || looks_like_json(body) {
        return Some(body.to_string());
    }
    let plain = ["text/", "xml", "markdown", "javascript", "csv", "yaml"];
    (plain.iter().any(|p| ctype.contains(p))).then(|| body.to_string())
}

/// Decode the HTML entities that appear in SERP markup: named basics + numeric refs.
pub(super) fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(a) = rest.find('&') {
        out.push_str(&rest[..a]);
        let tail = &rest[a + 1..];
        if let Some(semi) = tail.find(';') {
            if let Some(decoded) = decode_entity(&tail[..semi]) {
                out.push_str(&decoded);
                rest = &tail[semi + 1..];
                continue;
            }
        }
        // not an entity — keep the '&' literally and move on
        out.push('&');
        rest = tail;
    }
    out.push_str(rest);
    out
}

fn decode_entity(ent: &str) -> Option<String> {
    if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
        return u32::from_str_radix(hex, 16)
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string());
    }
    if let Some(dec) = ent.strip_prefix('#') {
        return dec
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string());
    }
    Some(match ent {
        "amp" => "&".into(),
        "lt" => "<".into(),
        "gt" => ">".into(),
        "quot" => "\"".into(),
        "apos" => "'".into(),
        "nbsp" => " ".into(),
        _ => return None,
    })
}

/// Collapse runs of whitespace (newlines/indentation from the HTML source).
pub(super) fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests;
