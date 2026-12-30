import Foundation
import Testing
@testable import CuaSpacesTranscript

/// Recordings and terminal output are untrusted: a few bytes, or a header, must
/// never crash the renderer, exhaust memory or keep it busy forever. The Rust
/// renderer has the same suite (`cua-spaces-transcript/tests/hostile_input.rs`).
@Suite(.serialized) final class HostileInputTests {

    private final class Box<Value>: @unchecked Sendable { var value: Value? }

    /// Runs `body` on another thread, failing when it does not finish in time.
    private func finishes<Value>(within seconds: Double = 10,
                                 _ body: @escaping @Sendable () -> Value) throws -> Value {
        let box = Box<Value>(), done = DispatchSemaphore(value: 0)
        Thread.detachNewThread { box.value = body(); done.signal() }
        try #require(done.wait(timeout: .now() + seconds) == .success, "still busy after \(seconds) s")
        return try #require(box.value)
    }

    private func render(_ stream: String, columns: Int = 80, rows: Int = 24) throws -> ScreenBuffer {
        try finishes {
            var emulator = TerminalEmulator(columns: columns, rows: rows)
            emulator.feed(stream)
            return emulator.screen
        }
    }

    // MARK: - Counts

    @Test func testAHugeTabCountDoesNotHang() throws {
        let screen = try render("\u{1b}[9223372036854775807Ix")
        #expect(screen.line(0) == String(repeating: " ", count: 79) + "x")
    }

    @Test func testAHugeBackTabCountDoesNotHang() throws {
        #expect(try render("abc\u{1b}[9223372036854775807Zx").line(0) == "xbc")
    }

    @Test func testAHugeEraseCountClearsToTheEndOfTheLine() throws {
        let screen = try render("abcdef\u{1b}[3G\u{1b}[9223372036854775807X", columns: 10, rows: 2)
        #expect(screen.line(0) == "ab")
    }

    @Test func testAHugeCursorDownStopsAtTheLastRow() throws {
        let screen = try render("\u{1b}[2;2H\u{1b}[9223372036854775807Bx", columns: 4, rows: 3)
        #expect(screen.lines == ["", "", " x"])
    }

    @Test func testAHugeCursorForwardStopsAtTheLastColumn() throws {
        let screen = try render("\u{1b}[2;2H\u{1b}[9223372036854775807Cx", columns: 4, rows: 3)
        #expect(screen.lines == ["", "   x", ""])
    }

    @Test func testAHugeNextLineStopsAtTheLastRow() throws {
        let screen = try render("\u{1b}[2;2H\u{1b}[9223372036854775807Ex", columns: 4, rows: 3)
        #expect(screen.lines == ["", "", "x"])
    }

    // MARK: - Scrolling

    private func page(_ suffix: String) throws -> [String] {
        try render("1\r\n2\r\n3\r\n4\r\n5" + suffix, columns: 8, rows: 5).lines
    }

    @Test func testScrollingUpByTheWholeScreenClearsIt() throws {
        #expect(try page("\u{1b}[99S") == ["", "", "", "", ""])
    }

    @Test func testDeletingEveryLineClearsTheScreen() throws {
        #expect(try page("\u{1b}[H\u{1b}[5M") == ["", "", "", "", ""])
    }

    @Test func testScrollingKeepsTheRightLines() throws {
        #expect(try page("\u{1b}[2S") == ["3", "4", "5", "", ""])
        #expect(try page("\u{1b}[2T") == ["", "", "1", "2", "3"])
        #expect(try page("\u{1b}[99T") == ["", "", "", "", ""])
        #expect(try page("\u{1b}[2;4r\u{1b}[1S") == ["1", "3", "4", "", "5"])
        #expect(try page("\u{1b}[2;4r\u{1b}[1T") == ["1", "", "2", "3", "5"])
        #expect(try page("\u{1b}[2;1H\u{1b}[2L") == ["1", "", "", "2", "3"])
        #expect(try page("\u{1b}[2;1H\u{1b}[2M") == ["1", "4", "5", "", ""])
    }

    @Test func testTabStopsAreEveryEightColumnsUntilCleared() throws {
        #expect(try render("\tx\ty", columns: 20, rows: 1).line(0) == "        x       y")
        #expect(try render("\u{1b}[2Ix\u{1b}[2Zy", columns: 20, rows: 1).line(0) == "        y       x")
        #expect(try render("\u{1b}[9G\u{1b}[g\r\tx", columns: 20, rows: 1).line(0)
                == String(repeating: " ", count: 16) + "x")
        #expect(try render("\u{1b}[3g\tx", columns: 20, rows: 1).line(0)
                == String(repeating: " ", count: 19) + "x")
    }

    // MARK: - Wide and zero-width characters

    @Test func testAWideCharacterOnAOneColumnScreenIsKept() throws {
        #expect(try render("\u{1b}[?7l\u{4f60}\u{597d}", columns: 1, rows: 2).lines == ["\u{597d}", ""])
        #expect(try render("\u{4f60}\u{597d}", columns: 1, rows: 2).text.contains("\u{597d}"))
    }

    /// U+200B, U+200E and U+200F take no cell but never join a grapheme, so a
    /// cell holding one is not a single `Character`.
    @Test func testAZeroWidthFormatCharacterDoesNotCrash() throws {
        let screen = try render("a\u{200b}b\u{200e}c\u{200f}d")
        #expect(Array(screen.line(0).unicodeScalars) == Array("a\u{200b}b\u{200e}c\u{200f}d".unicodeScalars))
        #expect(screen[0, 0].character == "a")
    }

    @Test func testACombiningMarkOnAControlCharacterDoesNotCrash() throws {
        #expect(try render("\u{7f}\u{301}x").line(0) == "x", "a control character has no cell")
    }

    @Test func testALongRunOfCombiningMarksTakesLinearTime() throws {
        let marks = 300_000
        let line = try render("e" + String(repeating: "\u{301}", count: marks) + "x").line(0)
        #expect(line.unicodeScalars.filter { $0 == "\u{301}" }.count == marks)
        #expect(line.hasSuffix("x"))
    }

    @Test func testAnOrdinaryStackOfMarksIsUnchanged() throws {
        let text = "e\u{301}\u{316}\u{323}\u{308}o\u{302}"
        #expect(Array(try render(text).line(0).unicodeScalars) == Array(text.unicodeScalars))
    }

    /// Comparing a `Character` sorts its marks, and every row is compared.
    @Test func testParsingALongRunOfMixedMarksTakesLinearTime() throws {
        try parses("e" + String(repeating: "\u{301}\u{316}", count: 100_000), columns: 80, rows: 24)
    }

    /// Marks with nothing before them, and marks of different classes.
    @Test func testParsingMarksOfManyClassesTakesLinearTime() throws {
        try parses(String(repeating: "\u{650}\u{64d}", count: 4096 * 64 / 2), columns: 4096, rows: 64)
        let cell = "\u{650}" + String(repeating: "\u{301}\u{316}", count: 15)
        try parses(String(repeating: cell, count: 4096), columns: 4096, rows: 2)
    }

    private func parses(_ stream: String, columns: Int, rows: Int) throws {
        let elements = try finishes {
            ClaudeCodeParser().parse(frame: .render(stream: "\u{1b}[?1049h" + stream,
                                                    columns: columns, rows: rows)).elements
        }
        #expect(!elements.isEmpty)
    }

    // MARK: - Recordings

    @Test func testAHeaderThatIsNotJSONIsAMalformedCast() {
        #expect(throws: TranscriptError.self) { try CastRecording(text: "not a cast\n") }
    }

    @Test func testAnOversizedTerminalIsAnErrorNotAnAllocation() throws {
        for (width, height) in [(Int.max, 2), (Int.max, Int.max), (1 << 32, 1 << 32), (4096, 4096), (1, 1 << 20)] {
            let cast = "{\"version\":2,\"width\":\(width),\"height\":\(height)}\n"
            let error = #expect(throws: TranscriptError.self) { try CastRecording(text: cast) }
            #expect(error.map { "\($0)".contains("not supported") } == true)
        }
        let recording = try CastRecording(text: "{\"version\":2,\"width\":500,\"height\":200}\n")
        #expect(CastPlayer(recording: recording).finalFrame().screen.rows == 200)
    }

    /// Callers with no recording (`RenderedFrame.render`) get a clamped screen.
    @Test func testAnOversizedEmulatorIsClamped() throws {
        let screen = try render("\u{1b}[9999;9999Hx\n", columns: .max, rows: .max)
        #expect(screen.columns == 4096 && screen.rows == 128)
        #expect(screen.lines[126].hasSuffix("x"), "the last row scrolls")
    }

    @Test func testAHugeEventTimeStillEncodes() throws {
        let cast = "{\"version\":2,\"width\":8,\"height\":2}\n[1e308,\"o\",\"hi\"]\n"
        let frame = CastPlayer(recording: try CastRecording(text: cast)).finalFrame()
        let json = try ClaudeCodeParser().parse(frame: frame).jsonUIDocument().jsonData()
        let source = try #require((JSONSerialization.jsonObject(with: json) as? [String: Any])?["source"] as? [String: Any])
        #expect(source["frameTime"] as? Double == 1e308)
    }

    @Test func testARecordingWithWindowsLineEndingsIsRead() throws {
        let cast = "{\"version\":2,\"width\":8,\"height\":2}\r\n[1,\"o\",\"hi\"]\r\n[2,\"o\",\"!\"]\r\n"
        #expect(CastPlayer(recording: try CastRecording(text: cast)).finalFrame().lines == ["hi!", ""])
    }

    /// Every working-indicator row is searched for a token count.
    @Test func testAScreenFullOfDigitsParsesInLinearTime() throws {
        let row = "* " + String(repeating: "1", count: 4094)
        let stream = "\u{1b}[?1049h" + String(repeating: row, count: 128)
        let running = try finishes {
            ClaudeCodeParser().parse(frame: .render(stream: stream, columns: 4096, rows: 128)).elements.count
        }
        #expect(running == 128)
    }

    @Test func testScrollingALargeScreenIsCheap() throws {
        let screen = try render(String(repeating: "\n", count: 1000) + "x", columns: 4096, rows: 128)
        #expect(screen.line(127) == "x")
    }

    /// Nodes are public and hold pairs, so a key can be there twice.
    @Test func testNodesWithARepeatedKeyCompareAsTheyEncode() {
        let twice = JSONUINode.object([("a", .int(1)), ("a", .int(2))])
        #expect(twice == twice)
        #expect(twice == .object([("a", .int(2))]))
        #expect(twice != .object([("a", .int(1))]))
    }
}
