//! Remove from a fetched page what a reader of the rendered page would not see, before the
//! text reaches the model: comments, `<head>` and `<template>`, elements marked `hidden` or
//! `aria-hidden="true"`, elements styled inline as `display:none`, `visibility:hidden`,
//! `opacity:0` or `font-size:0`, the content of raw-text elements (`script`, `style`, …) and
//! of `svg`/`math`, and invisible characters (zero-width, bidi controls).
//!
//! Tags are read by html5gum, a WHATWG tokenizer that passes the html5lib tokenizer tests, so
//! where a tag starts and ends and what an attribute holds are decided as a browser decides
//! them. The tokenizer state after a start tag (raw text, script data) is set here, as a
//! browser's tree builder sets it, and never inside `svg`/`math`. What a tokenizer cannot
//! know is the tree builder's repair of misnested markup; there this module closes a hidden
//! element at its first matching end tag. `svg`/`math` content is dropped whole, except that
//! an HTML tag which ends foreign content in a browser (`div`, `p`, `span`, …) ends it here.
//!
//! This narrows one way of planting instructions for the model. It is not a control on its
//! own: text hidden through a stylesheet class, off-screen positioning or a colour that
//! matches the background still comes through, and visible text can carry instructions too.
//! The model is told that tool output is data (exec prompt), and what a page can make it do
//! is bounded elsewhere.

use std::cell::Cell;
use std::rc::Rc;

use html5gum::{DefaultEmitter, Emitter, ForwardingEmitter, State, Token, Tokenizer};

/// Elements whose content never renders as page text.
const NEVER_SHOWN: [&str; 2] = ["head", "template"];
/// Foreign content: dropped, but left by a breakout tag.
const FOREIGN: [&str; 2] = ["svg", "math"];
/// HTML start tags that end foreign content (HTML standard, "parsing main inforeign").
const BREAKOUT: [&str; 44] = [
    "b",
    "big",
    "blockquote",
    "body",
    "br",
    "center",
    "code",
    "dd",
    "div",
    "dl",
    "dt",
    "em",
    "embed",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "hr",
    "i",
    "img",
    "li",
    "listing",
    "menu",
    "meta",
    "nobr",
    "ol",
    "p",
    "pre",
    "ruby",
    "s",
    "small",
    "span",
    "strong",
    "strike",
    "sub",
    "sup",
    "table",
    "tt",
    "u",
    "ul",
    "var",
];
/// Elements without content (a browser ignores `/>` on any other HTML element).
const VOID: [&str; 13] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr",
];

/// The tokenizer state a browser enters after an HTML start tag (scripting enabled), if any.
/// The content of all of these is dropped.
fn raw_state(name: &str) -> Option<State> {
    Some(match name {
        "script" => State::ScriptData,
        "style" | "xmp" | "iframe" | "noembed" | "noframes" | "noscript" => State::RawText,
        "title" | "textarea" => State::RcData,
        "plaintext" => State::PlainText,
        _ => return None,
    })
}

/// Where the filter is: dropping a hidden element, inside raw text, inside foreign content.
#[derive(Default)]
struct Filter {
    out: String,
    /// Hidden element being dropped: name and nesting depth.
    skip: Option<(String, usize)>,
    /// Raw-text element whose end tag is awaited.
    raw: Option<String>,
    /// Foreign element (`svg`/`math`) being dropped: name and nesting depth.
    foreign: Option<(String, usize)>,
}

/// `html` reduced to visible text and bare visible tags (`<name>`, `</name>`): no comments,
/// no attributes, no raw-text or foreign content, no hidden elements. Text keeps `&` and `<`
/// escaped, so the text conversion that follows reads no tag out of it and decodes it once.
pub(super) fn strip_hidden(html: &str) -> String {
    let in_foreign = Rc::new(Cell::new(false));
    let emitter = ForeignAware {
        inner: DefaultEmitter::default(),
        in_foreign: in_foreign.clone(),
    };
    let mut tokenizer = Tokenizer::new_with_emitter(html, emitter);
    let mut f = Filter::default();
    while let Some(Ok(token)) = tokenizer.next() {
        match token {
            Token::StartTag(tag) => {
                let name = String::from_utf8_lossy(&tag.name).into_owned();
                // `/>` ends an element only in foreign content (svg and math themselves too).
                let foreign = f.foreign.is_some() || FOREIGN.contains(&name.as_str());
                let ends_itself = VOID.contains(&name.as_str()) || (tag.self_closing && foreign);
                if let Some(state) = f.start_tag(name, ends_itself, &tag.attributes) {
                    tokenizer.set_state(state);
                }
            }
            Token::EndTag(tag) => f.end_tag(&String::from_utf8_lossy(&tag.name)),
            Token::String(text) => f.text(&String::from_utf8_lossy(&text)),
            _ => {} // comments, doctypes, parse errors
        }
        in_foreign.set(f.foreign.is_some());
    }
    f.out
}

/// html5gum's default emitter, told when the filter is inside svg/math: there `<![CDATA[`
/// opens a CDATA section (text up to `]]>`), as in a browser, not a bogus comment.
struct ForeignAware {
    inner: DefaultEmitter,
    in_foreign: Rc<Cell<bool>>,
}

impl ForwardingEmitter for ForeignAware {
    type Token = Token;

    fn inner(&mut self) -> &mut impl Emitter<Token = Self::Token> {
        &mut self.inner
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&mut self) -> bool {
        self.in_foreign.get()
    }
}

impl Filter {
    /// A start tag; returns the tokenizer state to enter, if it changes.
    fn start_tag(&mut self, name: String, ends_itself: bool, attrs: &Attributes) -> Option<State> {
        if self.raw.is_some() {
            return None; // raw text holds no tags (only its own end tag ends it)
        }
        if let Some((open, depth)) = self.foreign.as_mut() {
            if !BREAKOUT.contains(&name.as_str()) {
                *depth += usize::from(*open == name && !ends_itself);
                return None; // inside svg/math the browser does not switch states
            }
            self.foreign = None; // a breakout tag ends foreign content; read it as HTML
        }
        // Foreign content is tracked before anything else, inside a hidden element too: it
        // decides whether later tags switch the tokenizer and whether CDATA is text.
        if FOREIGN.contains(&name.as_str()) {
            if !ends_itself {
                self.foreign = Some((name, 1));
            }
            return None;
        }
        let state = raw_state(&name);
        if let Some((open, depth)) = self.skip.as_mut() {
            *depth += usize::from(*open == name && !ends_itself);
        } else if NEVER_SHOWN.contains(&name.as_str()) || is_hidden(attrs) {
            if !ends_itself {
                self.skip = Some((name.clone(), 1));
            }
        } else if state.is_none() {
            self.out.push_str(&format!("<{name}>"));
        }
        if state.is_some() {
            self.raw = Some(name);
        }
        state
    }

    fn end_tag(&mut self, name: &str) {
        if let Some(open) = &self.raw {
            if open == name {
                self.raw = None;
            }
            return;
        }
        if let Some((open, depth)) = self.foreign.as_mut() {
            if open == name {
                *depth -= 1;
                if *depth == 0 {
                    self.foreign = None;
                }
            } else if name == "p" || name == "br" || self.skip.as_ref().is_some_and(|s| s.0 == name)
            {
                // `</p>` and `</br>` end foreign content, and so does the end tag of an open
                // HTML element (the hidden one is known to be open): read it as HTML.
                self.foreign = None;
                self.end_tag(name);
            }
            return;
        }
        if let Some((open, depth)) = self.skip.as_mut() {
            if open == name {
                *depth -= 1;
                if *depth == 0 {
                    self.skip = None;
                }
            }
            return;
        }
        self.out.push_str(&format!("</{name}>"));
    }

    fn text(&mut self, text: &str) {
        if self.skip.is_some() || self.raw.is_some() || self.foreign.is_some() {
            return;
        }
        for c in text.chars() {
            match c {
                '&' => self.out.push_str("&amp;"),
                '<' => self.out.push_str("&lt;"),
                c => self.out.push(c),
            }
        }
    }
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
    [
        "display:none",
        "visibility:hidden",
        "opacity:0",
        "font-size:0",
    ]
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
