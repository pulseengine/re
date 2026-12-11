//! Remove from a fetched page what a reader of the rendered page would not see, before the
//! text reaches the model: comments, `<head>` and `<template>`, elements marked `hidden` or
//! `aria-hidden="true"`, elements styled inline as `display:none`, `visibility:hidden`,
//! `opacity:0` or `font-size:0`, and invisible characters (zero-width, bidi controls).
//!
//! Tags are read by html5gum, a WHATWG tokenizer that passes the html5lib tokenizer tests, so
//! where a tag starts and ends, what an attribute holds and where a script ends are decided as
//! a browser decides them. What a tokenizer cannot know is the tree builder's repair of
//! misnested markup (an end tag a browser ignores, an element it closes implicitly); there
//! this module closes a hidden element at its first matching end tag.
//!
//! This narrows one way of planting instructions for the model. It is not a control on its
//! own: text hidden through a stylesheet class, off-screen positioning or a colour that
//! matches the background still comes through, and visible text can carry instructions too.
//! The model is told that tool output is data (exec prompt), and what a page can make it do
//! is bounded elsewhere.

use html5gum::{DefaultEmitter, Token, Tokenizer};

/// Elements whose content never renders as page text.
const NEVER_SHOWN: [&str; 2] = ["head", "template"];
/// Elements whose content is not page text; html5gum reads it as raw text, which is dropped.
const RAW_TEXT: [&str; 10] = [
    "script", "style", "noscript", "title", "textarea", "iframe", "xmp", "noembed", "noframes",
    "plaintext",
];
/// Elements without content (a browser ignores `/>` on any other HTML element).
const VOID: [&str; 13] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr",
];

/// `html` reduced to visible text and bare visible tags (`<name>`, `</name>`): no comments,
/// no attributes, no raw-text content, no hidden elements. Text keeps `&` and `<` escaped, so
/// the text conversion that follows reads no tag out of it and decodes it once.
pub(super) fn strip_hidden(html: &str) -> String {
    let mut emitter = DefaultEmitter::default();
    emitter.naively_switch_states(true);
    let mut out = String::with_capacity(html.len());
    let mut skip: Option<(String, usize)> = None; // hidden element's name, nesting depth
    let mut raw: Option<String> = None; // inside a raw-text element
    for token in Tokenizer::new_with_emitter(html, emitter).flatten() {
        match token {
            Token::StartTag(tag) => {
                let name = String::from_utf8_lossy(&tag.name).into_owned();
                let ends_itself = VOID.contains(&name.as_str());
                if let Some((open, depth)) = skip.as_mut() {
                    *depth += usize::from(*open == name && !ends_itself);
                } else if NEVER_SHOWN.contains(&name.as_str()) || is_hidden(&tag.attributes) {
                    if !ends_itself {
                        skip = Some((name, 1));
                    }
                } else if RAW_TEXT.contains(&name.as_str()) {
                    raw = Some(name);
                } else {
                    out.push_str(&format!("<{name}>"));
                }
            }
            Token::EndTag(tag) => {
                let name = String::from_utf8_lossy(&tag.name).into_owned();
                if let Some((open, depth)) = skip.as_mut() {
                    if *open == name {
                        *depth -= 1;
                        if *depth == 0 {
                            skip = None;
                        }
                    }
                } else if raw.as_deref() == Some(name.as_str()) {
                    raw = None;
                } else {
                    out.push_str(&format!("</{name}>"));
                }
            }
            Token::String(text) if skip.is_none() && raw.is_none() => {
                for c in String::from_utf8_lossy(&text).chars() {
                    match c {
                        '&' => out.push_str("&amp;"),
                        '<' => out.push_str("&lt;"),
                        c => out.push(c),
                    }
                }
            }
            _ => {} // comments, doctypes, parse errors, hidden or raw text
        }
    }
    out
}

/// Attribute value by (lowercase) name.
fn attr(attrs: &Attributes, name: &str) -> Option<String> {
    attrs
        .get(name.as_bytes())
        .map(|v| String::from_utf8_lossy(&v.value).to_ascii_lowercase())
}

type Attributes =
    std::collections::BTreeMap<html5gum::HtmlString, html5gum::Spanned<html5gum::HtmlString, ()>>;

/// The element is hidden: a `hidden` attribute, `aria-hidden="true"`, or an inline style that
/// hides it.
fn is_hidden(attrs: &Attributes) -> bool {
    if attrs.contains_key(b"hidden".as_slice()) {
        return true;
    }
    if attr(attrs, "aria-hidden").is_some_and(|v| v.trim() == "true") {
        return true;
    }
    let style: String = attr(attrs, "style")
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    ["display:none", "visibility:hidden", "opacity:0", "font-size:0"]
        .iter()
        .any(|d| style_sets_zero(&style, d))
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
