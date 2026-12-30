//! Recordings are untrusted: a few bytes of terminal output, or a header, must
//! never crash the renderer, exhaust memory or keep it busy forever.

use cua_spaces_transcript::{
    CastPlayer, ClaudeCodeParser, RenderedFrame, TerminalEmulator, render_frame_document,
};
use std::sync::mpsc;
use std::time::Duration;

/// Renders `stream` on another thread, failing when it does not finish.
fn render(columns: usize, rows: usize, stream: String) -> TerminalEmulator {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut emulator = TerminalEmulator::new(columns, rows);
        emulator.feed_str(&stream);
        let _ = sender.send(emulator);
    });
    receiver
        .recv_timeout(Duration::from_secs(20))
        .expect("the stream renders without a crash or a hang")
}

#[test]
fn a_huge_tab_count_does_not_hang() {
    let emulator = render(80, 24, "\x1b[9223372036854775807Ix".into());
    assert_eq!(emulator.screen.line(0), format!("{}x", " ".repeat(79)));
    let emulator = render(80, 24, "abc\x1b[9223372036854775807Zx".into());
    assert_eq!(emulator.screen.line(0), "xbc");
}

#[test]
fn a_huge_erase_count_clears_to_the_end_of_the_line() {
    let emulator = render(10, 2, "abcdef\x1b[3G\x1b[9223372036854775807X".into());
    assert_eq!(emulator.screen.line(0), "ab");
}

#[test]
fn a_wide_character_on_a_one_column_screen_does_not_crash() {
    render(1, 2, "\x1b[?7l\u{4f60}\u{597d}".into());
    render(1, 2, "\u{4f60}\u{597d}".into());
}

#[test]
fn a_long_run_of_combining_marks_takes_linear_time() {
    let marks = 1_000_000;
    let emulator = render(80, 24, format!("e{}", "\u{301}".repeat(marks)));
    assert_eq!(emulator.screen.line(0).chars().count(), marks + 1);
}

#[test]
fn an_oversized_terminal_is_an_error_not_an_allocation() {
    for (width, height) in [
        (i64::MAX, 2),
        (i64::MAX, i64::MAX),
        (1 << 32, 1 << 32),
        (4096, 4096),
        (1, 1 << 20),
    ] {
        let cast = format!("{{\"version\":2,\"width\":{width},\"height\":{height}}}\n");
        let error = CastPlayer::parse(&cast).err().expect("refused").to_string();
        assert!(error.contains("not supported"), "{error}");
        assert!(render_frame_document(&cast, "c", "i", 0).is_err());
    }
    let cast = "{\"version\":2,\"width\":500,\"height\":200}\n";
    assert_eq!(
        CastPlayer::parse(cast).unwrap().final_frame().screen.rows,
        200
    );
}

/// Callers that skip the recording's header get a clamped screen.
#[test]
fn an_oversized_emulator_is_clamped() {
    let emulator = TerminalEmulator::new(usize::MAX, usize::MAX);
    assert!(emulator.screen.columns * emulator.screen.rows <= 1 << 19);
}

/// Scrolling and shifting move cells; what they leave on screen is unchanged.
#[test]
fn scrolling_and_shifting_keep_the_right_cells() {
    let page = "1\r\n2\r\n3\r\n4\r\n5";
    let lines = |suffix: &str| render(8, 5, format!("{page}{suffix}")).screen.lines();
    assert_eq!(lines("\x1b[2S"), ["3", "4", "5", "", ""]);
    assert_eq!(lines("\x1b[2T"), ["", "", "1", "2", "3"]);
    assert_eq!(lines("\x1b[99S"), ["", "", "", "", ""]);
    assert_eq!(lines("\x1b[2;4r\x1b[1S"), ["1", "3", "4", "", "5"]);
    assert_eq!(lines("\x1b[2;4r\x1b[1T"), ["1", "", "2", "3", "5"]);
    assert_eq!(lines("\x1b[2;1H\x1b[2L"), ["1", "", "", "2", "3"]);
    assert_eq!(lines("\x1b[2;1H\x1b[2M"), ["1", "4", "5", "", ""]);
    let row = |suffix: &str| render(6, 1, format!("abcdef{suffix}")).screen.line(0);
    assert_eq!(row("\x1b[3G\x1b[2@"), "ab  cd");
    assert_eq!(row("\x1b[3G\x1b[2P"), "abef");
    assert_eq!(row("\x1b[3G\x1b[99P"), "ab");
}

#[test]
fn leaving_the_alternate_screen_restores_the_primary() {
    let entered = render(8, 2, "main\x1b[?25l\x1b[?1049halt".into());
    assert_eq!(entered.screen.lines(), ["alt", ""]);
    assert!(entered.screen.is_alternate_screen && !entered.screen.cursor_visible);
    let left = render(8, 2, "main\x1b[?1049halt\x1b[?1049l!".into());
    assert_eq!(left.screen.lines(), ["main!", ""]);
    assert!(!left.screen.is_alternate_screen);
}

/// Every working-indicator row is searched for a token count.
#[test]
fn a_screen_full_of_digits_parses_in_linear_time() {
    let row = format!("* {}", "1".repeat(4094));
    let stream = format!("\x1b[?1049h{}", row.repeat(128));
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let frame = RenderedFrame::render_stream(&stream, 4096, 128, None, None);
        let _ = sender.send(ClaudeCodeParser::new().parse(&frame).elements.len());
    });
    let elements = receiver.recv_timeout(Duration::from_secs(5));
    assert_eq!(elements, Ok(128), "still busy, or a row was lost");
}
