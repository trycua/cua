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

/// Checks the lines each stream leaves on a screen of so many columns and rows.
fn draws(cases: &[(usize, usize, &str, &[&str])]) {
    for (columns, rows, stream, lines) in cases {
        let screen = render(*columns, *rows, stream).screen;
        assert_eq!(screen.lines(), *lines, "{stream:?}");
    }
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

// MARK: Pending wrap

#[test]
fn a_style_or_mode_change_keeps_a_pending_wrap() {
    draws(&[
        (4, 2, "abcd\x1b[31me", &["abcd", "e"]),
        (4, 2, "abcd\x1b[0m\x1b[1me", &["abcd", "e"]),
        (4, 2, "abcd\x1b[?25le", &["abcd", "e"]),
        (4, 2, "abcd\x1b[>4;2me", &["abcd", "e"]),
        (4, 2, "abcd\x1b[2 qe", &["abcd", "e"]),
        // Two columns wide.
        (4, 2, "ab\u{4f60}\x1b[me", &["ab\u{4f60}", "e"]),
        // Moving and erasing give it up.
        (4, 2, "abcd\x1b[4Ge", &["abce", ""]),
        (4, 2, "abcd\x1b[Ke", &["abce", ""]),
    ]);
}

#[test]
fn changing_lines_gives_up_a_pending_wrap() {
    draws(&[
        (4, 3, "abcd\nx", &["abcd", "   x", ""]),
        (4, 3, "abcd\x1bDx", &["abcd", "   x", ""]),
        (4, 3, "abcd\x1bEx", &["abcd", "x", ""]),
        (4, 3, "\r\nabcd\x1bMx", &["   x", "abcd", ""]),
    ]);
}

#[test]
fn a_saved_cursor_has_its_own_pending_wrap() {
    draws(&[
        (4, 2, "\x1b7abcd\x1b8x", &["xbcd", ""]),
        (4, 2, "abcd\x1b7\r\x1b8x", &["abcd", "x"]),
        (4, 2, "\x1b[sabcd\x1b[ux", &["xbcd", ""]),
        // Nothing was saved.
        (4, 2, "ab\r\ncd\x1b8x", &["xb", "cd"]),
    ]);
}

#[test]
fn each_screen_has_its_own_saved_cursor() {
    draws(&[
        (
            8,
            2,
            "main\x1b[?1049h\x1b[2;3H\x1b7\x1b[?1049l!",
            &["main!", ""],
        ),
        (8, 2, "\x1b7main\x1b[?1049h\x1b8x", &["x", ""]),
    ]);
}

// MARK: Private and intermediate bytes

#[test]
fn a_private_or_intermediate_byte_makes_another_command() {
    draws(&[
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[>2Tx",
            &["1", "2", "3", "4", "5x"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[?1;1;0Sx",
            &["1", "2", "3", "4", "5x"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[=5ux",
            &["1", "2", "3", "4", "5x"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[?1;3rx",
            &["1", "2", "3", "4", "5x"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[?2Ax",
            &["1", "2", "3", "4", "5x"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2 Ax",
            &["1", "2", "3", "4", "5x"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2 @x",
            &["1", "2", "3", "4", "5x"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[1;1;2;2;1$rx",
            &["1", "2", "3", "4", "5x"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[1?2Hx",
            &["1", "2", "3", "4", "5x"],
        ),
    ]);
}

// MARK: Scroll region

#[test]
fn the_cursor_stops_at_the_edge_of_the_scroll_region_it_is_in() {
    draws(&[
        // Setting a region goes to the corner of the screen.
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2;4rx",
            &["x", "2", "3", "4", "5"],
        ),
        // A region without two lines is not one.
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[4;2rx",
            &["1", "2", "3", "4", "5x"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b[3;3r\x1b[4;1H\nx",
            &["1", "3", "4", "x", "5"],
        ),
        // Inside.
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b[3H\x1b[9Ax",
            &["1", "x", "3", "4", "5"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b[3H\x1b[9Bx",
            &["1", "2", "3", "x", "5"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b[3H\x1b[9Ex",
            &["1", "2", "3", "x", "5"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b[3H\x1b[9Fx",
            &["1", "x", "3", "4", "5"],
        ),
        // Above and below.
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[3;4r\x1b[2H\x1b[Ax",
            &["x", "2", "3", "4", "5"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[1;3r\x1b[4H\x1b[9Bx",
            &["1", "2", "3", "4", "x"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[1;3r\x1b[5H\x1b[9Ax",
            &["x", "2", "3", "4", "5"],
        ),
    ]);
}

#[test]
fn origin_mode_counts_rows_from_the_scroll_region() {
    draws(&[
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b[?6hx",
            &["1", "x", "3", "4", "5"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b[?6h\x1b[2;1Hx",
            &["1", "2", "x", "4", "5"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b[?6h\x1b[9;1Hx",
            &["1", "2", "3", "x", "5"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b[?6h\x1b[2dx",
            &["1", "2", "x", "4", "5"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b[?6h\x1b[3;5rx",
            &["1", "2", "x", "4", "5"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b[?6h\x1b[?6lx",
            &["x", "2", "3", "4", "5"],
        ),
        // It is saved with the cursor.
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b7\x1b[?6h\x1b8\x1b[Hx",
            &["x", "2", "3", "4", "5"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[2;4r\x1b[?6h\x1b7\x1b[?6l\x1b8\x1b[Hx",
            &["1", "x", "3", "4", "5"],
        ),
    ]);
}

// MARK: Wide characters

#[test]
fn changing_half_of_a_wide_character_blanks_the_other_half() {
    draws(&[
        // Drawing.
        (6, 1, "\u{4f60}\u{597d}\x1b[1Gx", &["x \u{597d}"]),
        (6, 1, "\u{4f60}\u{597d}\x1b[2Gx", &[" x\u{597d}"]),
        (6, 1, "a\u{4f60}b\x1b[1G\u{597d}", &["\u{597d} b"]),
        // Erasing.
        (6, 1, "\u{4f60}\u{597d}\x1b[1G\x1b[X", &["  \u{597d}"]),
        (6, 1, "\u{4f60}\u{597d}\x1b[2G\x1b[X", &["  \u{597d}"]),
        (6, 1, "\u{4f60}\u{597d}\x1b[2G\x1b[K", &[""]),
        (6, 1, "\u{4f60}\u{597d}x\x1b[3G\x1b[1K", &["    x"]),
        // Shifting.
        (6, 1, "\u{4f60}\u{597d}\x1b[2G\x1b[P", &[" \u{597d}"]),
        (6, 1, "\u{4f60}\u{597d}\x1b[1G\x1b[P", &[" \u{597d}"]),
        (6, 1, "\u{4f60}\u{597d}\x1b[2G\x1b[@", &["   \u{597d}"]),
        (4, 1, "ab\u{4f60}\x1b[1G\x1b[@", &[" ab"]),
        // One that moves whole stays whole.
        (4, 1, "ab\u{4f60}\x1b[1G\x1b[P", &["b\u{4f60}"]),
        (5, 1, "ab\u{4f60}\x1b[1G\x1b[@", &[" ab\u{4f60}"]),
    ]);
}

#[test]
fn an_emoji_that_does_not_fit_wraps_whole() {
    draws(&[
        (4, 2, "abc\u{1f680}d", &["abc", "\u{1f680}d"]),
        (3, 2, "ab\u{2764}\u{fe0f}c", &["ab", "\u{2764}\u{fe0f}c"]),
        (4, 2, "ab\u{2764}\u{fe0f}c", &["ab\u{2764}\u{fe0f}", "c"]),
        (4, 1, "\u{2764}\u{fe0f}a\x1b[1Gx", &["x a"]),
        // No room, and no wrap.
        (
            3,
            2,
            "\x1b[?7lab\u{2764}\u{fe0f}",
            &["ab\u{2764}\u{fe0f}", ""],
        ),
        (1, 1, "\u{2764}\u{fe0f}", &["\u{2764}\u{fe0f}"]),
    ]);
}

// MARK: Control characters

#[test]
fn control_characters_draw_nothing() {
    draws(&[
        (8, 1, "a\x00b\x7fc\u{85}d", &["abcd"]),
        // They act inside a sequence without ending it.
        (8, 1, "ab\x1b[\r2Cx", &["abx"]),
        (8, 1, "ab\x1b[\x003\x7f1mx", &["abx"]),
        (8, 1, "ab\x1b\r[2Cx", &["abx"]),
    ]);
}

#[test]
fn an_escape_sequence_is_read_to_its_end() {
    draws(&[
        (8, 1, "\x1b#8ok", &["ok"]),
        (8, 1, "\x1b%Gok", &["ok"]),
        (8, 1, "\x1b Fok", &["ok"]),
        (8, 1, "\x1b(Bok", &["ok"]),
        (8, 1, "\x1b($Bok", &["ok"]),
        (8, 1, "\x1b-Aok", &["ok"]),
        // Strings the screen does not show.
        (8, 1, "\x1b_Ga=T;AAAA\x1b\\ok", &["ok"]),
        (8, 1, "\x1b^note\x1b\\ok", &["ok"]),
        (8, 1, "\x1bXnote\x1b\\ok", &["ok"]),
    ]);
}

// MARK: Erasing

#[test]
fn only_a_known_erase_erases() {
    draws(&[
        // The scrollback, which is not kept.
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[3Jx",
            &["1", "2", "3", "4", "5x"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[9Jx",
            &["1", "2", "3", "4", "5x"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[9Kx",
            &["1", "2", "3", "4", "5x"],
        ),
        (
            8,
            5,
            "1\r\n2\r\n3\r\n4\r\n5\x1b[?2Jx",
            &["", "", "", "", " x"],
        ),
        // Nor does an unknown request clear a tab stop.
        (12, 1, "\x1b[9G\x1b[1g\r\x09x", &["        x"]),
    ]);
}

#[test]
fn a_character_takes_the_columns_a_terminal_gives_it() {
    for (text, columns) in [
        ("\u{1f680}", 2),
        ("\u{2705}", 2),
        ("\u{2b50}", 2),
        ("\u{231a}", 2),
        ("\u{2764}", 1),
        ("\u{23fa}", 1),
        ("\u{1f321}", 1),
        ("\u{2764}\u{fe0f}", 2),
        ("1\u{fe0f}\u{20e3}", 2),
        ("\u{1f44d}\u{1f3fd}", 2),
        ("\u{270c}\u{1f3fd}", 2),
        ("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}", 2),
        ("\u{1f3c3}\u{200d}\u{2642}\u{fe0f}", 2),
        ("\u{2764}\u{fe0f}\u{200d}\u{1f525}", 2),
        ("\u{1f1eb}\u{1f1f7}", 2),
        ("\u{304b}\u{3099}", 2),
        ("\u{1112}\u{1161}\u{11ab}", 2),
        ("\u{5d0}\u{5b0}", 1),
        ("\u{e01}\u{e34}", 1),
        ("\u{ad}", 1),
        ("a\u{fe0f}", 1),
    ] {
        let screen = render(8, 1, text).screen;
        assert_eq!(screen.cursor_column, columns, "{text:?}");
        assert_eq!(screen.line(0), text, "{text:?}");
    }
}

#[test]
fn a_control_character_ends_a_partial_character() {
    let mut emulator = TerminalEmulator::new(8, 1);
    emulator.feed(b"\xe4\xbd\r\xa0x");
    assert_eq!(emulator.screen.line(0), "x");
}

// MARK: Styles

#[test]
fn a_private_sequence_is_not_a_style() {
    for parameters in [">4;2", ">4", "?4", "=1", "<1", "1?2"] {
        assert_eq!(
            styled(parameters),
            CellAttributes::default(),
            "{parameters}"
        );
    }
    // Nor does it end one.
    assert!(styled("1m\x1b[>4").bold);
}

#[test]
fn style_21_is_a_double_underline() {
    let expected = CellAttributes {
        bold: true,
        underline: true,
        ..CellAttributes::default()
    };
    assert_eq!(styled("1;21"), expected);
}

// MARK: Accounting

#[test]
fn only_what_shows_nothing_goes_uncounted() {
    for (stream, unsupported) in [
        (
            "\x1b[>4;2m\x1b[>5u\x1b[<u\x1b[=5u\x1b[?u\x1b[>0q\x1b[?6n\x1b[>c",
            0,
        ),
        ("\x1b[2 q\x1b[?2026$p\x1b[?1;1;0S\x1b[>2T\x1b[4l\x1b(B", 0),
        // Insert mode, soft reset, shift left, restore modes, malformed.
        ("\x1b[4h", 1),
        ("\x1b[!p", 1),
        ("\x1b[2 @", 1),
        ("\x1b[?7r", 1),
        ("\x1b[1?2H", 1),
        ("\x1b[9J\x1b[9K", 2),
        ("\x1b#8", 1),
    ] {
        let emulator = render(8, 2, stream);
        assert_eq!(emulator.unsupported_sequences, unsupported, "{stream:?}");
    }
}
