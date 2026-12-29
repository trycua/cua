//! Terminal behaviour the Rust and Swift renderers have to agree on. The Swift
//! suite has the same cases (`CuaSpacesTranscriptTests/VTParityTests.swift`);
//! change both together.

use cua_spaces_transcript::{CellAttributes, TerminalColor, TerminalEmulator};

/// More than a 64-bit integer holds.
const HUGE: &str = "99999999999999999999";

fn render(columns: usize, rows: usize, stream: &str) -> TerminalEmulator {
    let mut emulator = TerminalEmulator::new(columns, rows);
    emulator.feed_str(stream);
    emulator
}

fn page(suffix: &str) -> Vec<String> {
    render(8, 5, &format!("1\r\n2\r\n3\r\n4\r\n5{suffix}"))
        .screen
        .lines()
}

/// The attributes of an `x` drawn after `CSI parameters m`.
fn styled(parameters: &str) -> CellAttributes {
    let emulator = render(4, 1, &format!("\x1b[{parameters}mx"));
    emulator.screen.get(0, 0).attributes
}

// MARK: Insert and delete line

#[test]
fn inserting_or_deleting_on_the_bottom_line_clears_it() {
    for command in ["L", "M", "99L", "99M"] {
        let bottom = page(&format!("\x1b[5;1H\x1b[{command}"));
        assert_eq!(bottom, ["1", "2", "3", "4", ""], "{command}");
        let region = page(&format!("\x1b[2;4r\x1b[4;1H\x1b[{command}"));
        assert_eq!(region, ["1", "2", "3", "", "5"], "{command}");
    }
}

#[test]
fn inserting_or_deleting_outside_the_scroll_region_does_nothing() {
    for command in ["L", "M", "99L", "99M"] {
        for row in [1, 5] {
            let lines = page(&format!("\x1b[2;4r\x1b[{row};1H\x1b[{command}"));
            assert_eq!(lines, ["1", "2", "3", "4", "5"], "{command} on {row}");
        }
    }
}

#[test]
fn inserting_or_deleting_a_line_returns_to_the_first_column() {
    assert_eq!(page("\x1b[2;4H\x1b[Lx"), ["1", "x", "2", "3", "4"]);
    assert_eq!(page("\x1b[2;4H\x1b[Mx"), ["1", "x", "4", "5", ""]);
}

#[test]
fn a_one_line_screen_scrolls() {
    assert_eq!(render(8, 1, "ab\r\nc").screen.lines(), ["c"]);
}

// MARK: Combining marks

#[test]
fn a_combining_mark_joins_the_character_before_it() {
    for (columns, stream, lines) in [
        // On the last column, with a wrap pending.
        (4, "abce\u{301}", ["abce\u{301}", ""]),
        (4, "abce\u{301}\u{316}x", ["abce\u{301}\u{316}", "x"]),
        (4, "\x1b[?7labce\u{301}", ["abce\u{301}", ""]),
        // After a wide character, whose second cell holds no text.
        (8, "\u{4f60}\u{301}x", ["\u{4f60}\u{301}x", ""]),
        // Both.
        (4, "ab\u{4f60}\u{301}x", ["ab\u{4f60}\u{301}", "x"]),
        (4, "\x1b[?7lab\u{4f60}\u{301}", ["ab\u{4f60}\u{301}", ""]),
        (1, "\u{4f60}\u{301}", ["", "\u{4f60}\u{301}"]),
        // Elsewhere.
        (8, "e\u{301}x", ["e\u{301}x", ""]),
    ] {
        assert_eq!(
            render(columns, 2, stream).screen.lines(),
            lines,
            "{stream:?}"
        );
    }
}

// MARK: Colours

#[test]
fn a_colon_separated_colour_may_name_a_colour_space() {
    let rgb = Some(TerminalColor::Rgb(10, 20, 30));
    for colour in [
        "2::10:20:30",
        "2:1:10:20:30",
        "2:10:20:30",
        "2::10:20:30::1:0",
        "2;10;20;30",
    ] {
        let expected = CellAttributes {
            foreground: rgb,
            ..CellAttributes::default()
        };
        assert_eq!(
            styled(&format!("38{}{colour}", &colour[1..2])),
            expected,
            "{colour}"
        );
        let expected = CellAttributes {
            background: rgb,
            ..CellAttributes::default()
        };
        assert_eq!(
            styled(&format!("48{}{colour}", &colour[1..2])),
            expected,
            "{colour}"
        );
    }
}

#[test]
fn a_colon_group_does_not_spill_into_the_next_code() {
    let bold = CellAttributes {
        bold: true,
        ..CellAttributes::default()
    };
    // Too short to be a colour.
    assert_eq!(styled("38:2:7;1"), bold);
    assert_eq!(styled("38:5;1"), bold);
    // The underline's colour, which is not recorded.
    assert_eq!(styled("58:2::3:4:9;1"), bold);
    assert_eq!(styled("58;2;3;4;9;1"), bold);
    assert_eq!(styled("58;5;3;1"), bold);
    // The underline's style.
    assert_eq!(styled("1;4;4:0"), bold);
    let underlined = CellAttributes {
        underline: true,
        ..CellAttributes::default()
    };
    assert_eq!(styled("4:3"), underlined);
    let indexed = CellAttributes {
        foreground: Some(TerminalColor::Indexed(81)),
        ..bold
    };
    assert_eq!(styled("38:5:81;1"), indexed);
    assert_eq!(styled("38;5;81;1"), indexed);
}

// MARK: Strings

#[test]
fn an_unterminated_string_does_not_swallow_what_follows() {
    for (stream, title, unsupported) in [
        ("\x1b]0;lost\x18ok", "", 1),
        ("\x1b]0;lost\x1aok", "", 1),
        ("\x1b]0;lost\x1b\x18ok", "", 1),
        ("\x1b]0;lost\x1b[1mok", "", 1),
        ("\x1b]0;lost\x1b\x1b[1mok", "", 1),
        ("\x1b]0;lost\x1b]0;kept\x07ok", "kept", 1),
        ("\x1bPlost\x18ok", "", 1),
        ("\x1bPlost\x1aok", "", 1),
        ("\x1bPlost\x1b[1mok", "", 1),
        ("\x1bPlost\x1b]0;kept\x07ok", "kept", 1),
        ("\x1b[12\x18ok", "", 1),
        ("\x1b[12\x1b[1mok", "", 1),
        // Strings that do end. BEL ends an OSC and is data in a DCS.
        ("\x1b]0;\u{2733} kept\x1b\\ok", "\u{2733} kept", 0),
        ("\x1b]0;\u{301}kept\x07ok", "\u{301}kept", 0),
        ("\x1bPa\x07b\x1b\\ok", "", 1),
        // The end of the stream.
        ("ok\x1b]0;lost", "", 0),
        ("ok\x1b]0;lost\x1b", "", 0),
        ("ok\x1bPlost", "", 0),
        // Nothing to abandon.
        ("\x18\x1aok", "", 0),
    ] {
        let emulator = render(20, 1, stream);
        assert_eq!(emulator.screen.line(0), "ok", "{stream:?}");
        assert_eq!(emulator.window_title, title, "{stream:?}");
        assert_eq!(emulator.unsupported_sequences, unsupported, "{stream:?}");
    }
}

#[test]
fn a_string_is_kept_up_to_a_limit() {
    let title = "a".repeat((1 << 16) - 2);
    let emulator = render(20, 1, &format!("\x1b]0;{title}\x07ok"));
    assert_eq!(emulator.window_title, title);
    let emulator = render(20, 1, &format!("\x1b]0;{title}a\x07ok\x1b]0;next\x07"));
    assert_eq!(emulator.screen.line(0), "ok");
    assert_eq!(emulator.window_title, "next");
    assert_eq!(emulator.unsupported_sequences, 1);
}

// MARK: Numbers

#[test]
fn a_number_too_large_to_hold_is_a_large_number() {
    for n in ["65536", "9223372036854775807", "9223372036854775808", HUGE] {
        let at = |stream: String| render(4, 3, &stream).screen.lines();
        assert_eq!(at(format!("\x1b[{n}Bx")), ["", "", "x"], "{n}");
        assert_eq!(at(format!("\x1b[{n}Ex")), ["", "", "x"], "{n}");
        assert_eq!(at(format!("\x1b[{n}Cx")), ["   x", "", ""], "{n}");
        assert_eq!(at(format!("\x1b[{n};{n}Hx")), ["", "", "   x"], "{n}");
        assert_eq!(at(format!("\x1b[3;4H\x1b[{n}Ax")), ["   x", "", ""], "{n}");
        assert_eq!(at(format!("abc\x1b[{n}Dx")), ["xbc", "", ""], "{n}");
        assert_eq!(at(format!("abc\x1b[2G\x1b[{n}P")), ["a", "", ""], "{n}");
        assert_eq!(at(format!("abc\x1b[2G\x1b[{n}X")), ["a", "", ""], "{n}");
        assert_eq!(at(format!("abc\x1b[2G\x1b[{n}@")), ["a", "", ""], "{n}");
        assert_eq!(page(&format!("\x1b[{n}S")), ["", "", "", "", ""], "{n}");
        assert_eq!(page(&format!("\x1b[{n}T")), ["", "", "", "", ""], "{n}");
        assert_eq!(
            page(&format!("\x1b[2H\x1b[{n}L")),
            ["1", "", "", "", ""],
            "{n}"
        );
        assert_eq!(
            page(&format!("\x1b[2H\x1b[{n}M")),
            ["1", "", "", "", ""],
            "{n}"
        );
        assert_eq!(
            page(&format!("\x1b[2;{n}r\x1b[S")),
            ["1", "3", "4", "5", ""],
            "{n}"
        );
        assert!(styled(&format!("1m\x1b[{n}")).bold, "{n} is not a reset");
        assert_eq!(
            styled(&format!("38;5;{n}")).foreground,
            Some(TerminalColor::Indexed(255)),
            "{n}"
        );
        assert_eq!(
            styled(&format!("48;2;{n};0;{n}")).background,
            Some(TerminalColor::Rgb(255, 0, 255)),
            "{n}"
        );
    }
}

#[test]
fn an_empty_first_colon_part_is_a_missing_number() {
    assert_eq!(render(4, 4, "\x1b[:3Bx").screen.lines(), ["", "x", "", ""]);
}
