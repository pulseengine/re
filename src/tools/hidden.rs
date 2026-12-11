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
/// Elements whose content is raw text, not markup: skipped to their closing tag without
/// reading tags inside (`if (a<b)` in a script is not a tag). None of them is page text.
const RAW_TEXT: [&str; 5] = ["script", "style", "noscript", "title", "textarea"];
/// Elements without content; a hidden one is dropped by itself.
const VOID: [&str; 8] = ["img", "input", "br", "hr", "meta", "link", "source", "wbr"];

/// One token at a `<`, with the offset after it.
enum Tag<'a> {
    Open {
        name: &'a str,
        end: usize,
        self_closing: bool,
    },
    Close {
        name: &'a str,
        end: usize,
    },
    Comment {
        end: usize,
    },
    /// An opening tag that never ends (an unclosed quote): a browser renders nothing after it.
    Unclosed,
}

/// `html` without comments, raw-text blocks and hidden elements. Visible tags are passed on
/// as bare `<name>` / `</name>`, so attribute text never reaches the text conversion, and
/// both stages agree where every tag ends. Each token is consumed once: linear time.
pub(super) fn strip_hidden(html: &str) -> String {
    let lower = html.to_ascii_lowercase(); // same byte offsets as `html`
    let mut out = String::with_capacity(html.len());
    let mut i = 0;
    while i < html.len() {
        match tag_at(&lower, i) {
            Some(Tag::Comment { end }) => i = end,
            Some(Tag::Unclosed) => break,
            Some(Tag::Close { name, end }) => {
                out.push_str(&format!("</{name}>"));
                i = end;
            }
            Some(Tag::Open {
                name,
                end,
                self_closing,
            }) => {
                i = if NEVER_SHOWN.contains(&name) || is_hidden(&lower[i..end]) {
                    if self_closing {
                        end
                    } else {
                        skip_element(&lower, end, name)
                    }
                } else if RAW_TEXT.contains(&name) {
                    raw_text_end(&lower, end, name)
                } else {
                    out.push_str(&format!("<{name}>"));
                    end
                };
            }
            None => {
                let c = html[i..].chars().next().unwrap_or(' ');
                out.push(c);
                i += c.len_utf8();
            }
        }
    }
    out
}

/// The token starting at `i`, if `i` is a `<` that starts one.
fn tag_at(lower: &str, i: usize) -> Option<Tag<'_>> {
    let rest = lower[i..].strip_prefix('<')?;
    if let Some(body) = rest.strip_prefix("!--") {
        let end = body.find("-->").map_or(lower.len(), |e| i + 4 + e + 3);
        return Some(Tag::Comment { end });
    }
    // Bogus comments, as the HTML tokenizer reads them: `<!x…>`, `<?…>` and `</` followed by
    // a non-letter run to the next `>` (`<?</div>` never closes a div).
    let bogus = rest.starts_with(['!', '?'])
        || rest.strip_prefix('/').is_some_and(|r| {
            r.as_bytes()
                .first()
                .is_some_and(|b| !b.is_ascii_alphabetic())
        });
    if bogus {
        let end = rest.find('>').map_or(lower.len(), |g| i + 1 + g + 1);
        return Some(Tag::Comment { end });
    }
    let (closing, rest) = match rest.strip_prefix('/') {
        Some(r) => (true, r),
        None => (false, rest),
    };
    let len = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    if len == 0 || !rest.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    let name = &rest[..len];
    let after_name = i + 1 + usize::from(closing) + len;
    let Some(end) = tag_end(lower, after_name) else {
        return Some(Tag::Unclosed);
    };
    if closing {
        return Some(Tag::Close { name, end });
    }
    let self_closing = VOID.contains(&name) || lower[..end].ends_with("/>");
    Some(Tag::Open {
        name,
        end,
        self_closing,
    })
}

/// The offset after the `>` that ends a tag whose attributes start at `from`. A quote opens a
/// value only after `=`, as in a browser; `<` and `>` inside a quoted value do not end the tag.
fn tag_end(lower: &str, from: usize) -> Option<usize> {
    // The HTML attribute states that decide where a tag ends: a quote opens a value only as
    // the first character after `=` (spaces allowed); inside an unquoted value it is literal.
    #[derive(Clone, Copy)]
    enum At {
        Attrs,
        BeforeValue,
        Unquoted,
        Quoted(u8),
    }
    let mut state = At::Attrs;
    for (k, &b) in lower.as_bytes()[from..].iter().enumerate() {
        state = match (state, b) {
            (At::Quoted(q), _) if b == q => At::Attrs,
            (At::Quoted(q), _) => At::Quoted(q),
            (_, b'>') => return Some(from + k + 1),
            (At::Attrs, b'=') => At::BeforeValue,
            (At::BeforeValue, b'"' | b'\'') => At::Quoted(b),
            (At::BeforeValue | At::Unquoted, _) if b.is_ascii_whitespace() => match state {
                At::BeforeValue => At::BeforeValue,
                _ => At::Attrs,
            },
            (At::BeforeValue | At::Unquoted, _) => At::Unquoted,
            (At::Attrs, _) => At::Attrs,
        };
    }
    None
}

/// Offset after the closing tag of raw-text element `name` whose content starts at `from`.
/// An unclosed one runs to the end of the page, as in a browser.
fn raw_text_end(lower: &str, from: usize, name: &str) -> usize {
    // `</script` ends a script only as a whole name: followed by space, `/`, `>` or the end.
    let close = format!("</{name}");
    let mut i = from;
    while let Some(c) = lower[i..].find(&close) {
        let at = i + c;
        let after = lower.as_bytes().get(at + close.len()).copied();
        if after.is_none_or(|b| b.is_ascii_whitespace() || b == b'/' || b == b'>') {
            return lower[at..].find('>').map_or(lower.len(), |g| at + g + 1);
        }
        i = at + close.len();
    }
    lower.len()
}

/// Offset after the element named `name` whose content starts at `from`, counting nested
/// elements of the same name with the same tokens as `strip_hidden`. An element that never
/// closes hides the rest of the page.
fn skip_element(lower: &str, from: usize, name: &str) -> usize {
    let mut depth = 1;
    let mut i = from;
    while i < lower.len() {
        i = match tag_at(lower, i) {
            Some(Tag::Comment { end }) => end,
            Some(Tag::Unclosed) => return lower.len(),
            Some(Tag::Open {
                name: n,
                end,
                self_closing,
            }) => {
                if RAW_TEXT.contains(&n) {
                    raw_text_end(lower, end, n)
                } else {
                    depth += usize::from(n == name && !self_closing);
                    end
                }
            }
            Some(Tag::Close { name: n, end }) => {
                depth -= usize::from(n == name);
                if depth == 0 {
                    return end;
                }
                end
            }
            // Byte search: `i` may start a multibyte character, and `<` is ASCII, so the
            // found offset is always a character boundary.
            None => lower.as_bytes()[i + 1..]
                .iter()
                .position(|&b| b == b'<')
                .map_or(lower.len(), |n| i + 1 + n),
        };
    }
    lower.len()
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
