//! Readings the Rust and Swift parsers have to agree on. The Swift suite has the
//! same cases (`CuaSpacesTranscriptTests/ParserParityTests.swift`); change both
//! together.

use cua_spaces_transcript::parser::{DiffLineKind, PermissionMode};
use cua_spaces_transcript::{ClaudeCodeParser, Element, RenderedFrame};

fn parse(stream: &str) -> Vec<Element> {
    let stream = format!("\x1b[?1049h{stream}");
    let frame = RenderedFrame::render_stream(&stream, 80, 8, None, None);
    ClaudeCodeParser::new().parse(&frame).elements
}

/// The verb, seconds and tokens of a working row.
fn running(row: &str) -> (Option<String>, Option<i64>, Option<i64>) {
    match &parse(row)[..] {
        [Element::AgentRunning(value)] => (value.verb.clone(), value.elapsed_seconds, value.tokens),
        other => panic!("{row:?} is {other:?}"),
    }
}

#[test]
fn a_glyph_drawn_in_colour_is_the_same_glyph() {
    assert!(matches!(
        &parse("\u{26a0}\u{fe0f} Boom")[..],
        [Element::Error(value)] if value.text == "Boom"
    ));
    assert!(matches!(
        &parse("\u{23fa}\u{fe0f} Hello there")[..],
        [Element::AgentMessage(value)] if value.text == "Hello there"
    ));
    assert!(matches!(
        &parse("\u{23f8}\u{fe0f} plan mode on")[..],
        [Element::ModeIndicator(value)] if value.mode == PermissionMode::Plan
    ));
    let expected = (Some("Baking".to_string()), Some(3), None);
    assert_eq!(running("\u{2733}\u{fe0f} Baking\u{2026} (3s)"), expected);
}

#[test]
fn a_number_too_large_to_hold_is_unknown() {
    let huge = "99999999999999999999";
    assert_eq!(running(&format!("* Baking {huge} tokens")).2, None);
    assert_eq!(running(&format!("* Baking for {huge}s, for 3s")).1, None);
    assert_eq!(running("* Baking for 3s, 1,234 tokens").1, Some(3));
    assert_eq!(running("* Baking for 3s, 1,234 tokens").2, Some(1234));
}

/// U+0130 is longer in lower case.
#[test]
fn a_letter_that_changes_length_does_not_hide_the_numbers() {
    let expected = (Some("\u{130}n".to_string()), Some(3), Some(59));
    assert_eq!(running("* \u{130}n for 3s 59 tokens"), expected);
}

#[test]
fn a_mark_on_a_space_is_not_part_of_the_next_word() {
    let row = running("* \u{200b}Baking \u{301}for 3s");
    assert_eq!(row, (Some("Baking".to_string()), Some(3), None));
    assert!(matches!(
        &parse("\u{276f} \u{200b}Hello")[..],
        [Element::UserMessage(value)] if value.text == "Hello"
    ));
}

#[test]
fn an_option_starts_with_a_digit() {
    let is_question = |rows: &str| matches!(parse(rows)[..], [Element::Question(_)]);
    assert!(is_question("Which one?\r\n1. This"));
    assert!(!is_question("Which one?\r\n\u{4e00}. This"));
}

#[test]
fn the_leftmost_of_two_equal_backgrounds_wins() {
    for added in [22, 28, 29, 35, 65, 151, 194, 2] {
        for removed in [52, 88, 89, 95, 124, 131, 224, 1] {
            for (left, right, kind) in [
                (added, removed, DiffLineKind::Added),
                (removed, added, DiffLineKind::Removed),
            ] {
                let elements = parse(&format!(
                    "\u{23fa} Update(a)\r\n  \u{23bf}  Done\r\n\
                     \x1b[48;5;{left}m     5  \x1b[48;5;{right}mabcdefgh\x1b[m"
                ));
                let [_, Element::Diff(diff)] = &elements[..] else {
                    panic!("{elements:?}");
                };
                assert_eq!(diff.hunk_lines[0].kind, kind, "{left} then {right}");
            }
        }
    }
}

#[test]
fn a_placeholder_may_take_two_rows() {
    let rule = "\u{2500}".repeat(80);
    let elements = parse(&format!(
        "{rule}\u{276f} \x1b[2mAsk\x1b[m\r\n  \x1b[2manything\x1b[m\r\n{rule}"
    ));
    let [Element::Composer(composer)] = &elements[..] else {
        panic!("{elements:?}");
    };
    assert_eq!(composer.content, "");
    assert_eq!(composer.placeholder.as_deref(), Some("Ask\nanything"));
}
