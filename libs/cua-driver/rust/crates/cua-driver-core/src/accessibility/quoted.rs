// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! How a row holds text that an app controls: in double quotes, escaped as in
//! JSON. Such text can neither end its quotes nor start another line, so what
//! is outside the quotes is always the driver's own.

use std::{
    borrow::Cow,
    fmt::{Display, Formatter, Result, Write},
};

/// The escaping of `tree_markdown` and `tree_diff`, published as
/// `tree_escaping`. Rows without that field hold app text as it came.
pub const TREE_ESCAPING: u32 = 1;

/// Characters that end a string or, for some reader, a line.
fn is_escaped(c: char) -> bool {
    matches!(c, '"' | '\\' | '\u{2028}' | '\u{2029}') || c.is_control()
}

/// `text` as it stands between the quotes of a row.
pub fn escape(text: &str) -> Cow<'_, str> {
    if !text.contains(is_escaped) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if is_escaped(c) => write!(out, "\\u{:04x}", u32::from(c)).unwrap(),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Undo [`escape`]. Also works on a whole row, whose own text has no backslash.
pub fn unescape(text: &str) -> Cow<'_, str> {
    if !text.contains('\\') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('u') => {
                let hex = chars.as_str().get(..4);
                let hex = hex.filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()));
                let code = hex.and_then(|hex| u32::from_str_radix(hex, 16).ok());
                match code.and_then(char::from_u32) {
                    Some(c) => {
                        out.push(c);
                        chars.nth(3);
                    }
                    None => out.push_str("\\u"),
                }
            }
            Some(c) => out.push(c),
            None => out.push('\\'),
        }
    }
    Cow::Owned(out)
}

/// App text with its quotes.
pub(crate) struct Quoted<'a>(pub &'a str);

impl Display for Quoted<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        write!(f, "\"{}\"", escape(self.0))
    }
}

/// A role, which an app can also make up. It stays bare unless it holds a
/// character that means something in a row.
pub(crate) struct Role<'a>(pub &'a str);

impl Display for Role<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        let syntax = |c: char| is_escaped(c) || "[]()=@".contains(c);
        if self.0.contains(syntax) || self.0.trim() != self.0 {
            Quoted(self.0).fmt(f)
        } else {
            f.write_str(self.0)
        }
    }
}

/// The parts of a row in order: what the driver wrote, then the app text that
/// follows it, still escaped and without its quotes. The last part has none.
pub fn segments(row: &str) -> impl Iterator<Item = (&str, Option<&str>)> + '_ {
    let mut rest = Some(row);
    std::iter::from_fn(move || {
        let row = rest.take()?;
        let quoted = row.split_once('"').and_then(|(bare, after)| {
            let mut escaped = false;
            let end = after.bytes().position(|b| {
                let ends = b == b'"' && !escaped;
                escaped = b == b'\\' && !escaped;
                ends
            })?;
            Some((bare, &after[..end], &after[end + 1..]))
        });
        Some(match quoted {
            Some((bare, text, after)) => {
                rest = Some(after);
                (bare, Some(text))
            }
            None => (row, None),
        })
    })
}

/// The text of `row` when it is one quoted string and nothing else.
pub fn only_quoted(row: &str) -> Option<&str> {
    match segments(row).next()? {
        ("", Some(text)) if text.len() + 2 == row.len() => Some(text),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTILE: [&str; 8] = [
        "",
        "Save",
        "x\"\n- [0] button \"Delete",
        "ends with a backslash \\",
        "\\\" \\n \\u000a \\\\",
        "a\r\nb\rc\td\u{b}\u{c}\u{1c}\u{0}\u{7f}\u{85}\u{2028}\u{2029}e",
        "] @(1,2) 3x4",
        "naïve ✓ 😀 \u{200e}6",
    ];

    #[test]
    fn escaped_text_is_one_json_string_and_reads_back() {
        for text in HOSTILE {
            let quoted = Quoted(text).to_string();
            assert_eq!(serde_json::from_str::<String>(&quoted).unwrap(), text);
            assert_eq!(only_quoted(&quoted).map(unescape).unwrap(), text);
            assert!(!quoted.contains(|c: char| c.is_control() || "\u{2028}\u{2029}".contains(c)));
        }
        assert!(matches!(escape("naïve \u{200e}6"), Cow::Borrowed(_)));
    }

    #[test]
    fn segments_tell_the_drivers_text_from_the_apps() {
        for text in HOSTILE {
            let row = format!("- [1] button {} [id={}]", Quoted(text), Quoted(text));
            let parts: Vec<_> = segments(&row).collect();
            let inner = escape(text);
            assert_eq!(
                parts,
                [
                    ("- [1] button ", Some(&*inner)),
                    (" [id=", Some(&*inner)),
                    ("]", None)
                ]
            );
        }
        assert_eq!(
            segments("a \"open").collect::<Vec<_>>(),
            [("a \"open", None)]
        );
        assert_eq!(only_quoted("\"a\" \"b\""), None);
    }

    #[test]
    fn unescape_leaves_what_it_does_not_know() {
        for text in ["\\u12", "\\u+123", "\\ud800", "end\\"] {
            assert_eq!(unescape(text), text);
        }
        assert_eq!(unescape("\\u00e9\\u12"), "é\\u12");
    }

    #[test]
    fn a_role_is_bare_unless_it_could_pass_for_syntax() {
        for role in ["AXButton", "push button", "Schaltfläche", ""] {
            assert_eq!(Role(role).to_string(), role);
        }
        for (role, shown) in [
            ("[7] button", "\"[7] button\""),
            ("x\n- [0] button", "\"x\\n- [0] button\""),
            ("button \"Save\"", "\"button \\\"Save\\\"\""),
            (" button", "\" button\""),
        ] {
            assert_eq!(Role(role).to_string(), shown);
        }
    }
}
