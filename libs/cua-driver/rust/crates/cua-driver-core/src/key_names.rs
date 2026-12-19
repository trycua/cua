// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Key names shared by every platform's `press_key` and `hotkey`.

/// The character a symbol key name stands for: `asterisk`, `star` and `*` all
/// mean `*`. Names for characters that are keys in their own right (`minus`,
/// `period`, `slash`) are included, so they resolve as the plain key.
pub fn symbol_for_key_name(key: &str) -> Option<char> {
    let mut chars = key.trim().chars();
    if let (Some(only), None) = (chars.next(), chars.next()) {
        return only.is_ascii_punctuation().then_some(only);
    }
    let lower = key.trim().to_lowercase();
    let compact: String = lower
        .chars()
        .filter(|c| !matches!(c, ' ' | '_' | '-'))
        .collect();
    Some(match compact.as_str() {
        "asterisk" | "star" => '*',
        "at" | "atsign" => '@',
        "hash" | "pound" | "numbersign" | "octothorpe" => '#',
        "dollar" | "dollarsign" => '$',
        "percent" | "percentsign" => '%',
        "caret" | "circumflex" => '^',
        "ampersand" => '&',
        "parenleft" | "leftparen" | "lparen" | "openparen" | "leftparenthesis" => '(',
        "parenright" | "rightparen" | "rparen" | "closeparen" | "rightparenthesis" => ')',
        "underscore" => '_',
        "plus" => '+',
        "braceleft" | "leftbrace" | "openbrace" => '{',
        "braceright" | "rightbrace" | "closebrace" => '}',
        "bar" | "pipe" | "verticalbar" => '|',
        "colon" => ':',
        "quotedbl" | "doublequote" => '"',
        "less" | "lessthan" => '<',
        "greater" | "greaterthan" => '>',
        "question" | "questionmark" => '?',
        "tilde" => '~',
        "exclam" | "exclamation" | "exclamationmark" | "bang" => '!',
        "minus" | "dash" | "hyphen" => '-',
        "equal" | "equals" => '=',
        "bracketleft" | "leftbracket" | "openbracket" => '[',
        "bracketright" | "rightbracket" | "closebracket" => ']',
        "backslash" => '\\',
        "semicolon" => ';',
        "apostrophe" | "quote" | "singlequote" => '\'',
        "comma" => ',',
        "period" | "dot" | "fullstop" => '.',
        "slash" | "forwardslash" => '/',
        "grave" | "backtick" | "backquote" => '`',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::symbol_for_key_name;

    #[test]
    fn a_symbol_is_named_in_words_or_written() {
        for (name, ch) in [
            ("asterisk", '*'),
            ("Star", '*'),
            ("*", '*'),
            ("at_sign", '@'),
            ("Hash", '#'),
            ("dollar", '$'),
            ("left paren", '('),
            ("Right-Paren", ')'),
            ("underscore", '_'),
            ("minus", '-'),
            ("period", '.'),
            ("slash", '/'),
            ("backtick", '`'),
        ] {
            assert_eq!(symbol_for_key_name(name), Some(ch), "{name}");
        }
    }

    #[test]
    fn a_key_that_is_not_a_symbol_has_no_character() {
        for name in ["return", "a", "7", "f5", "shift", "", "nonsense", "é"] {
            assert_eq!(symbol_for_key_name(name), None, "{name:?}");
        }
    }
}
