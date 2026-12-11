//! Remove from a fetched page what a reader of the rendered page would not see, before the
//! text reaches the model: comments, `<head>` and `<template>`, elements marked `hidden` or
//! `aria-hidden="true"`, elements styled inline as `display:none`, `visibility:hidden`,
//! `opacity:0` or `font-size:0`, and invisible characters (zero-width, bidi controls).
//!
//! This narrows one way of planting instructions for the model. It is not a control on its
//! own: text hidden through a stylesheet class, off-screen positioning or a colour that
//! matches the background still comes through, and visible text can carry instructions too.
//! The model is told that tool output is data (exec prompt), and what a page can make it do
//! is bounded elsewhere.

/// Elements whose content never renders as page text.
const NEVER_SHOWN: [&str; 2] = ["head", "template"];
/// Elements without content; a hidden one is dropped by itself.
const VOID: [&str; 8] = ["img", "input", "br", "hr", "meta", "link", "source", "wbr"];

/// `html` without comments and without hidden elements (tag and content).
pub(super) fn strip_hidden(html: &str) -> String {
    let lower = html.to_ascii_lowercase(); // same byte offsets as `html`
    let mut out = String::with_capacity(html.len());
    let mut i = 0;
    while i < html.len() {
        if lower[i..].starts_with("<!--") {
            i = lower[i + 4..]
                .find("-->")
                .map_or(html.len(), |e| i + 4 + e + 3);
            continue;
        }
        if let Some((name, end)) = open_tag(&lower, i) {
            let tag = &lower[i..end];
            if NEVER_SHOWN.contains(&name) || is_hidden(tag) {
                let self_closing = VOID.contains(&name) || tag.ends_with("/>");
                i = if self_closing {
                    end
                } else {
                    skip_element(&lower, end, name)
                };
                continue;
            }
        }
        let c = html[i..].chars().next().unwrap_or(' ');
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// At `i`, an opening tag `<name ...>`: its lowercase name and the offset after its `>`.
fn open_tag(lower: &str, i: usize) -> Option<(&str, usize)> {
    let rest = lower[i..].strip_prefix('<')?;
    let len = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    if len == 0 {
        return None;
    }
    // The tag ends before the next '<'; searching further would rescan the page from every
    // '<' (quadratic on a page of `<a<a<a…`).
    let stop = rest.find('<').unwrap_or(rest.len());
    let end = i + 1 + rest[..stop].find('>')? + 1;
    Some((&rest[..len], end))
}

/// Offset after the element named `name` whose content starts at `from`, counting nested
/// elements of the same name. An element that never closes hides the rest of the page.
fn skip_element(lower: &str, from: usize, name: &str) -> usize {
    let (open, close) = (format!("<{name}"), format!("</{name}"));
    // Both positions are found once and searched again only after `i` passes them, so the
    // scan stays linear however deeply the element nests.
    let mut depth = 1;
    let mut i = from;
    let mut next_open = find_tag(lower, i, &open);
    let mut next_close = lower[i..].find(&close).map(|n| i + n);
    while depth > 0 {
        let Some(c) = next_close else {
            return lower.len();
        };
        match next_open.filter(|o| *o < c) {
            Some(o) => {
                depth += 1;
                i = o + open.len();
                next_open = find_tag(lower, i, &open);
            }
            None => {
                depth -= 1;
                i = lower[c..].find('>').map_or(lower.len(), |g| c + g + 1);
                next_close = lower[i..].find(&close).map(|n| i + n);
            }
        }
    }
    i
}

/// The next `<name` at or after `from` that is a whole tag name (`<div` but not `<divider`).
fn find_tag(lower: &str, from: usize, open: &str) -> Option<usize> {
    let mut i = from;
    while let Some(n) = lower[i..].find(open) {
        let at = i + n;
        let after = lower[at + open.len()..].chars().next();
        if after.is_none_or(|c| !c.is_ascii_alphanumeric()) {
            return Some(at);
        }
        i = at + open.len();
    }
    None
}

/// The tag hides its element: a `hidden` attribute, `aria-hidden="true"`, or an inline style
/// that hides it. Attribute values elsewhere in the tag can match too, which hides more.
fn is_hidden(tag: &str) -> bool {
    let attrs = tag
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim_end_matches('/');
    let hidden_attr = attrs
        .split_whitespace()
        .skip(1)
        .any(|a| a == "hidden" || a.starts_with("hidden="));
    let compact: String = attrs.chars().filter(|c| !c.is_whitespace()).collect();
    let aria = [
        "aria-hidden=\"true\"",
        "aria-hidden='true'",
        "aria-hidden=true",
    ]
    .iter()
    .any(|p| compact.contains(p));
    let style = [
        "display:none",
        "visibility:hidden",
        "opacity:0",
        "font-size:0",
    ]
    .iter()
    .any(|p| style_sets_zero(&compact, p));
    hidden_attr || aria || style
}

/// `compact` contains `decl` as a whole value: `opacity:0` and `font-size:0px` (a unit may
/// follow), but not `opacity:0.5` or `font-size:05`.
fn style_sets_zero(compact: &str, decl: &str) -> bool {
    compact.match_indices(decl).any(|(at, _)| {
        let next = compact[at + decl.len()..].chars().next();
        next.is_none_or(|c| !(c.is_ascii_digit() || c == '.'))
    })
}

/// Characters that render as nothing but still reach the model: zero-width characters, bidi
/// controls, the word joiner family, the byte-order mark and soft hyphens.
pub(super) fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

#[cfg(test)]
#[path = "hidden_tests.rs"]
mod tests;
