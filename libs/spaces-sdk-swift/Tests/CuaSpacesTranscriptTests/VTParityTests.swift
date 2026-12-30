import Foundation
import Testing
@testable import CuaSpacesTranscript

/// Terminal behaviour the Rust and Swift renderers have to agree on. The Rust
/// suite has the same cases (`cua-spaces-transcript/tests/vt_parity.rs`);
/// change both together.
@Suite(.serialized) final class VTParityTests {

    /// More than a 64-bit integer holds.
    private let huge = "99999999999999999999"

    private func render(_ columns: Int, _ rows: Int, _ stream: String) -> TerminalEmulator {
        var emulator = TerminalEmulator(columns: columns, rows: rows)
        emulator.feed(stream)
        return emulator
    }

    private func page(_ suffix: String) -> [String] {
        render(8, 5, "1\r\n2\r\n3\r\n4\r\n5" + suffix).screen.lines
    }

    /// The attributes of an `x` drawn after `CSI parameters m`.
    private func styled(_ parameters: String) -> CellAttributes {
        render(4, 1, "\u{1b}[\(parameters)mx").screen[0, 0].attributes
    }

    private func attributes(_ change: (inout CellAttributes) -> Void) -> CellAttributes {
        var attributes = CellAttributes()
        change(&attributes)
        return attributes
    }

    /// `String` equality ignores how marks are composed; this does not.
    private func scalars(_ lines: [String]) -> [[Unicode.Scalar]] { lines.map { Array($0.unicodeScalars) } }

    /// Checks the lines each stream leaves on a screen of so many columns and rows.
    private func draws(_ cases: [(columns: Int, rows: Int, stream: String, lines: [String])]) {
        for (columns, rows, stream, lines) in cases {
            #expect(scalars(render(columns, rows, stream).screen.lines) == scalars(lines),
                    "\(stream.debugDescription)")
        }
    }

    // MARK: - Insert and delete line

    @Test func testInsertingOrDeletingOnTheBottomLineClearsIt() {
        for command in ["L", "M", "99L", "99M"] {
            #expect(page("\u{1b}[5;1H\u{1b}[\(command)") == ["1", "2", "3", "4", ""], "\(command)")
            #expect(page("\u{1b}[2;4r\u{1b}[4;1H\u{1b}[\(command)") == ["1", "2", "3", "", "5"], "\(command)")
        }
    }

    @Test func testInsertingOrDeletingOutsideTheScrollRegionDoesNothing() {
        for command in ["L", "M", "99L", "99M"] {
            for row in [1, 5] {
                #expect(page("\u{1b}[2;4r\u{1b}[\(row);1H\u{1b}[\(command)") == ["1", "2", "3", "4", "5"],
                        "\(command) on \(row)")
            }
        }
    }

    @Test func testInsertingOrDeletingALineReturnsToTheFirstColumn() {
        #expect(page("\u{1b}[2;4H\u{1b}[Lx") == ["1", "x", "2", "3", "4"])
        #expect(page("\u{1b}[2;4H\u{1b}[Mx") == ["1", "x", "4", "5", ""])
    }

    @Test func testAOneLineScreenScrolls() {
        #expect(render(8, 1, "ab\r\nc").screen.lines == ["c"])
    }

    // MARK: - Combining marks

    @Test func testACombiningMarkJoinsTheCharacterBeforeIt() {
        let cases: [(columns: Int, stream: String, lines: [String])] = [
            // On the last column, with a wrap pending.
            (4, "abce\u{301}", ["abce\u{301}", ""]),
            (4, "abce\u{301}\u{316}x", ["abce\u{301}\u{316}", "x"]),
            (4, "\u{1b}[?7labce\u{301}", ["abce\u{301}", ""]),
            // After a wide character, whose second cell holds no text.
            (8, "\u{4f60}\u{301}x", ["\u{4f60}\u{301}x", ""]),
            // Both.
            (4, "ab\u{4f60}\u{301}x", ["ab\u{4f60}\u{301}", "x"]),
            (4, "\u{1b}[?7lab\u{4f60}\u{301}", ["ab\u{4f60}\u{301}", ""]),
            (1, "\u{4f60}\u{301}", ["", "\u{4f60}\u{301}"]),
            // Elsewhere.
            (8, "e\u{301}x", ["e\u{301}x", ""]),
        ]
        for (columns, stream, lines) in cases {
            #expect(scalars(render(columns, 2, stream).screen.lines) == scalars(lines), "\(stream.debugDescription)")
        }
    }

    // MARK: - Colours

    @Test func testAColonSeparatedColourMayNameAColourSpace() {
        let foreground = attributes { $0.foreground = .rgb(10, 20, 30) }
        let background = attributes { $0.background = .rgb(10, 20, 30) }
        for colour in [":2::10:20:30", ":2:1:10:20:30", ":2:10:20:30", ":2::10:20:30::1:0", ";2;10;20;30"] {
            #expect(styled("38" + colour) == foreground, "\(colour)")
            #expect(styled("48" + colour) == background, "\(colour)")
        }
    }

    @Test func testAColonGroupDoesNotSpillIntoTheNextCode() {
        let bold = attributes { $0.bold = true }
        // Too short to be a colour.
        #expect(styled("38:2:7;1") == bold)
        #expect(styled("38:5;1") == bold)
        // The underline's colour, which is not recorded.
        #expect(styled("58:2::3:4:9;1") == bold)
        #expect(styled("58;2;3;4;9;1") == bold)
        #expect(styled("58;5;3;1") == bold)
        // The underline's style.
        #expect(styled("1;4;4:0") == bold)
        #expect(styled("4:3") == attributes { $0.underline = true })
        let indexed = attributes { $0.bold = true; $0.foreground = .indexed(81) }
        #expect(styled("38:5:81;1") == indexed)
        #expect(styled("38;5;81;1") == indexed)
    }

    // MARK: - Strings

    @Test func testAnUnterminatedStringDoesNotSwallowWhatFollows() {
        let cases: [(stream: String, title: String, unsupported: Int)] = [
            ("\u{1b}]0;lost\u{18}ok", "", 1),
            ("\u{1b}]0;lost\u{1a}ok", "", 1),
            ("\u{1b}]0;lost\u{1b}\u{18}ok", "", 1),
            ("\u{1b}]0;lost\u{1b}[1mok", "", 1),
            ("\u{1b}]0;lost\u{1b}\u{1b}[1mok", "", 1),
            ("\u{1b}]0;lost\u{1b}]0;kept\u{07}ok", "kept", 1),
            ("\u{1b}Plost\u{18}ok", "", 1),
            ("\u{1b}Plost\u{1a}ok", "", 1),
            ("\u{1b}Plost\u{1b}[1mok", "", 1),
            ("\u{1b}Plost\u{1b}]0;kept\u{07}ok", "kept", 1),
            ("\u{1b}[12\u{18}ok", "", 1),
            ("\u{1b}[12\u{1b}[1mok", "", 1),
            // Strings that do end. BEL ends an OSC and is data in a DCS.
            ("\u{1b}]0;\u{2733} kept\u{1b}\\ok", "\u{2733} kept", 0),
            ("\u{1b}]0;\u{301}kept\u{07}ok", "\u{301}kept", 0),
            ("\u{1b}Pa\u{07}b\u{1b}\\ok", "", 1),
            // The end of the stream.
            ("ok\u{1b}]0;lost", "", 0),
            ("ok\u{1b}]0;lost\u{1b}", "", 0),
            ("ok\u{1b}Plost", "", 0),
            // Nothing to abandon.
            ("\u{18}\u{1a}ok", "", 0),
        ]
        for (stream, title, unsupported) in cases {
            let emulator = render(20, 1, stream)
            #expect(emulator.screen.line(0) == "ok", "\(stream.debugDescription)")
            #expect(emulator.windowTitle == title, "\(stream.debugDescription)")
            #expect(emulator.unsupportedSequences == unsupported, "\(stream.debugDescription)")
        }
    }

    @Test func testAStringIsKeptUpToALimit() {
        let title = String(repeating: "a", count: (1 << 16) - 2)
        #expect(render(20, 1, "\u{1b}]0;\(title)\u{07}ok").windowTitle == title)
        let emulator = render(20, 1, "\u{1b}]0;\(title)a\u{07}ok\u{1b}]0;next\u{07}")
        #expect(emulator.screen.line(0) == "ok")
        #expect(emulator.windowTitle == "next")
        #expect(emulator.unsupportedSequences == 1)
    }

    @Test func testAnEndlessControlSequenceIsNotKept() {
        for byte in ["1", " "] {
            let emulator = render(10, 2, "\u{1b}[" + String(repeating: byte, count: 4 << 16) + "Cok")
            // Read to its end, dropped, and the text after it renders.
            #expect(emulator.unsupportedSequences == 1)
            #expect(emulator.screen.line(0) == "ok")
        }
    }

    // MARK: - Numbers

    @Test func testANumberTooLargeToHoldIsALargeNumber() {
        func at(_ stream: String) -> [String] { render(4, 3, stream).screen.lines }
        for n in ["65536", "9223372036854775807", "9223372036854775808", huge] {
            #expect(at("\u{1b}[\(n)Bx") == ["", "", "x"], "\(n)")
            #expect(at("\u{1b}[\(n)Ex") == ["", "", "x"], "\(n)")
            #expect(at("\u{1b}[\(n)Cx") == ["   x", "", ""], "\(n)")
            #expect(at("\u{1b}[\(n);\(n)Hx") == ["", "", "   x"], "\(n)")
            #expect(at("\u{1b}[3;4H\u{1b}[\(n)Ax") == ["   x", "", ""], "\(n)")
            #expect(at("abc\u{1b}[\(n)Dx") == ["xbc", "", ""], "\(n)")
            #expect(at("abc\u{1b}[2G\u{1b}[\(n)P") == ["a", "", ""], "\(n)")
            #expect(at("abc\u{1b}[2G\u{1b}[\(n)X") == ["a", "", ""], "\(n)")
            #expect(at("abc\u{1b}[2G\u{1b}[\(n)@") == ["a", "", ""], "\(n)")
            #expect(page("\u{1b}[\(n)S") == ["", "", "", "", ""], "\(n)")
            #expect(page("\u{1b}[\(n)T") == ["", "", "", "", ""], "\(n)")
            #expect(page("\u{1b}[2H\u{1b}[\(n)L") == ["1", "", "", "", ""], "\(n)")
            #expect(page("\u{1b}[2H\u{1b}[\(n)M") == ["1", "", "", "", ""], "\(n)")
            #expect(page("\u{1b}[2;\(n)r\u{1b}[S") == ["1", "3", "4", "5", ""], "\(n)")
            #expect(styled("1m\u{1b}[\(n)").bold, "\(n) is not a reset")
            #expect(styled("38;5;\(n)").foreground == .indexed(255), "\(n)")
            #expect(styled("48;2;\(n);0;\(n)").background == .rgb(255, 0, 255), "\(n)")
        }
    }

    @Test func testAnEmptyFirstColonPartIsAMissingNumber() {
        #expect(render(4, 4, "\u{1b}[:3Bx").screen.lines == ["", "x", "", ""])
    }

    // MARK: - Pending wrap

    @Test func testAStyleOrModeChangeKeepsAPendingWrap() {
        draws([
            (4, 2, "abcd\u{1b}[31me", ["abcd", "e"]),
            (4, 2, "abcd\u{1b}[0m\u{1b}[1me", ["abcd", "e"]),
            (4, 2, "abcd\u{1b}[?25le", ["abcd", "e"]),
            (4, 2, "abcd\u{1b}[>4;2me", ["abcd", "e"]),
            (4, 2, "abcd\u{1b}[2 qe", ["abcd", "e"]),
            // Two columns wide.
            (4, 2, "ab\u{4f60}\u{1b}[me", ["ab\u{4f60}", "e"]),
            // Moving and erasing give it up.
            (4, 2, "abcd\u{1b}[4Ge", ["abce", ""]),
            (4, 2, "abcd\u{1b}[Ke", ["abce", ""]),
        ])
    }

    @Test func testChangingLinesGivesUpAPendingWrap() {
        draws([
            (4, 3, "abcd\nx", ["abcd", "   x", ""]),
            (4, 3, "abcd\u{1b}Dx", ["abcd", "   x", ""]),
            (4, 3, "abcd\u{1b}Ex", ["abcd", "x", ""]),
            (4, 3, "\r\nabcd\u{1b}Mx", ["   x", "abcd", ""]),
        ])
    }

    @Test func testASavedCursorHasItsOwnPendingWrap() {
        draws([
            (4, 2, "\u{1b}7abcd\u{1b}8x", ["xbcd", ""]),
            (4, 2, "abcd\u{1b}7\r\u{1b}8x", ["abcd", "x"]),
            (4, 2, "\u{1b}[sabcd\u{1b}[ux", ["xbcd", ""]),
            // Nothing was saved.
            (4, 2, "ab\r\ncd\u{1b}8x", ["xb", "cd"]),
        ])
    }

    @Test func testEachScreenHasItsOwnSavedCursor() {
        draws([
            (8, 2, "main\u{1b}[?1049h\u{1b}[2;3H\u{1b}7\u{1b}[?1049l!", ["main!", ""]),
            (8, 2, "\u{1b}7main\u{1b}[?1049h\u{1b}8x", ["x", ""]),
        ])
    }

    // MARK: - Private and intermediate bytes

    @Test func testAPrivateOrIntermediateByteMakesAnotherCommand() {
        draws([
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[>2Tx", ["1", "2", "3", "4", "5x"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[?1;1;0Sx", ["1", "2", "3", "4", "5x"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[=5ux", ["1", "2", "3", "4", "5x"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[?1;3rx", ["1", "2", "3", "4", "5x"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[?2Ax", ["1", "2", "3", "4", "5x"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2 Ax", ["1", "2", "3", "4", "5x"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2 @x", ["1", "2", "3", "4", "5x"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[1;1;2;2;1$rx", ["1", "2", "3", "4", "5x"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[1?2Hx", ["1", "2", "3", "4", "5x"]),
        ])
    }

    // MARK: - Scroll region

    @Test func testTheCursorStopsAtTheEdgeOfTheScrollRegionItIsIn() {
        draws([
            // Setting a region goes to the corner of the screen.
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2;4rx", ["x", "2", "3", "4", "5"]),
            // A region without two lines is not one.
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[4;2rx", ["1", "2", "3", "4", "5x"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2;4r\u{1b}[3;3r\u{1b}[4;1H\nx", ["1", "3", "4", "x", "5"]),
            // Inside.
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2;4r\u{1b}[3H\u{1b}[9Ax", ["1", "x", "3", "4", "5"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2;4r\u{1b}[3H\u{1b}[9Bx", ["1", "2", "3", "x", "5"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2;4r\u{1b}[3H\u{1b}[9Ex", ["1", "2", "3", "x", "5"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2;4r\u{1b}[3H\u{1b}[9Fx", ["1", "x", "3", "4", "5"]),
            // Above and below.
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[3;4r\u{1b}[2H\u{1b}[Ax", ["x", "2", "3", "4", "5"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[1;3r\u{1b}[4H\u{1b}[9Bx", ["1", "2", "3", "4", "x"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[1;3r\u{1b}[5H\u{1b}[9Ax", ["x", "2", "3", "4", "5"]),
        ])
    }

    @Test func testOriginModeCountsRowsFromTheScrollRegion() {
        draws([
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2;4r\u{1b}[?6hx", ["1", "x", "3", "4", "5"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2;4r\u{1b}[?6h\u{1b}[2;1Hx", ["1", "2", "x", "4", "5"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2;4r\u{1b}[?6h\u{1b}[9;1Hx", ["1", "2", "3", "x", "5"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2;4r\u{1b}[?6h\u{1b}[2dx", ["1", "2", "x", "4", "5"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2;4r\u{1b}[?6h\u{1b}[3;5rx", ["1", "2", "x", "4", "5"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2;4r\u{1b}[?6h\u{1b}[?6lx", ["x", "2", "3", "4", "5"]),
            // It is saved with the cursor.
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2;4r\u{1b}7\u{1b}[?6h\u{1b}8\u{1b}[Hx", ["x", "2", "3", "4", "5"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[2;4r\u{1b}[?6h\u{1b}7\u{1b}[?6l\u{1b}8\u{1b}[Hx", ["1", "x", "3", "4", "5"]),
        ])
    }

    // MARK: - Wide characters

    @Test func testChangingHalfOfAWideCharacterBlanksTheOtherHalf() {
        draws([
            // Drawing.
            (6, 1, "\u{4f60}\u{597d}\u{1b}[1Gx", ["x \u{597d}"]),
            (6, 1, "\u{4f60}\u{597d}\u{1b}[2Gx", [" x\u{597d}"]),
            (6, 1, "a\u{4f60}b\u{1b}[1G\u{597d}", ["\u{597d} b"]),
            // Erasing.
            (6, 1, "\u{4f60}\u{597d}\u{1b}[1G\u{1b}[X", ["  \u{597d}"]),
            (6, 1, "\u{4f60}\u{597d}\u{1b}[2G\u{1b}[X", ["  \u{597d}"]),
            (6, 1, "\u{4f60}\u{597d}\u{1b}[2G\u{1b}[K", [""]),
            (6, 1, "\u{4f60}\u{597d}x\u{1b}[3G\u{1b}[1K", ["    x"]),
            // Shifting.
            (6, 1, "\u{4f60}\u{597d}\u{1b}[2G\u{1b}[P", [" \u{597d}"]),
            (6, 1, "\u{4f60}\u{597d}\u{1b}[1G\u{1b}[P", [" \u{597d}"]),
            (6, 1, "\u{4f60}\u{597d}\u{1b}[2G\u{1b}[@", ["   \u{597d}"]),
            (4, 1, "ab\u{4f60}\u{1b}[1G\u{1b}[@", [" ab"]),
            // One that moves whole stays whole.
            (4, 1, "ab\u{4f60}\u{1b}[1G\u{1b}[P", ["b\u{4f60}"]),
            (5, 1, "ab\u{4f60}\u{1b}[1G\u{1b}[@", [" ab\u{4f60}"]),
        ])
    }

    @Test func testAnEmojiThatDoesNotFitWrapsWhole() {
        draws([
            (4, 2, "abc\u{1f680}d", ["abc", "\u{1f680}d"]),
            (3, 2, "ab\u{2764}\u{fe0f}c", ["ab", "\u{2764}\u{fe0f}c"]),
            (4, 2, "ab\u{2764}\u{fe0f}c", ["ab\u{2764}\u{fe0f}", "c"]),
            (4, 1, "\u{2764}\u{fe0f}a\u{1b}[1Gx", ["x a"]),
            // No room, and no wrap.
            (3, 2, "\u{1b}[?7lab\u{2764}\u{fe0f}", ["ab\u{2764}\u{fe0f}", ""]),
            (1, 1, "\u{2764}\u{fe0f}", ["\u{2764}\u{fe0f}"]),
        ])
    }

    // MARK: - Control characters

    @Test func testControlCharactersDrawNothing() {
        draws([
            (8, 1, "a\u{00}b\u{7f}c\u{85}d", ["abcd"]),
            // They act inside a sequence without ending it.
            (8, 1, "ab\u{1b}[\r2Cx", ["abx"]),
            (8, 1, "ab\u{1b}[\u{00}3\u{7f}1mx", ["abx"]),
            (8, 1, "ab\u{1b}\r[2Cx", ["abx"]),
        ])
    }

    @Test func testAnEscapeSequenceIsReadToItsEnd() {
        draws([
            (8, 1, "\u{1b}#8ok", ["ok"]),
            (8, 1, "\u{1b}%Gok", ["ok"]),
            (8, 1, "\u{1b} Fok", ["ok"]),
            (8, 1, "\u{1b}(Bok", ["ok"]),
            (8, 1, "\u{1b}($Bok", ["ok"]),
            (8, 1, "\u{1b}-Aok", ["ok"]),
            // Strings the screen does not show.
            (8, 1, "\u{1b}_Ga=T;AAAA\u{1b}\\ok", ["ok"]),
            (8, 1, "\u{1b}^note\u{1b}\\ok", ["ok"]),
            (8, 1, "\u{1b}Xnote\u{1b}\\ok", ["ok"]),
        ])
    }

    // MARK: - Erasing

    @Test func testOnlyAKnownEraseErases() {
        draws([
            // The scrollback, which is not kept.
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[3Jx", ["1", "2", "3", "4", "5x"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[9Jx", ["1", "2", "3", "4", "5x"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[9Kx", ["1", "2", "3", "4", "5x"]),
            (8, 5, "1\r\n2\r\n3\r\n4\r\n5\u{1b}[?2Jx", ["", "", "", "", " x"]),
            // Nor does an unknown request clear a tab stop.
            (12, 1, "\u{1b}[9G\u{1b}[1g\r\u{09}x", ["        x"]),
        ])
    }

    @Test func testACharacterTakesTheColumnsATerminalGivesIt() {
        let cases: [(text: String, columns: Int)] = [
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
        ]
        for (text, columns) in cases {
            let screen = render(8, 1, text).screen
            #expect(screen.cursorColumn == columns, "\(text.debugDescription)")
            #expect(scalars([screen.line(0)]) == scalars([text]), "\(text.debugDescription)")
        }
    }

    @Test func testAControlCharacterEndsAPartialCharacter() {
        var emulator = TerminalEmulator(columns: 8, rows: 1)
        emulator.feed([0xe4, 0xbd, 0x0d, 0xa0, 0x78])
        #expect(emulator.screen.line(0) == "x")
    }

    // MARK: - Styles

    @Test func testAPrivateSequenceIsNotAStyle() {
        for parameters in [">4;2", ">4", "?4", "=1", "<1", "1?2"] {
            #expect(styled(parameters) == CellAttributes(), "\(parameters)")
        }
        // Nor does it end one.
        #expect(styled("1m\u{1b}[>4").bold)
    }

    @Test func testStyle21IsADoubleUnderline() {
        #expect(styled("1;21") == attributes { $0.bold = true; $0.underline = true })
    }

    // MARK: - Accounting

    @Test func testOnlyWhatShowsNothingGoesUncounted() {
        let cases: [(stream: String, unsupported: Int)] = [
            ("\u{1b}[>4;2m\u{1b}[>5u\u{1b}[<u\u{1b}[=5u\u{1b}[?u\u{1b}[>0q\u{1b}[?6n\u{1b}[>c", 0),
            ("\u{1b}[2 q\u{1b}[?2026$p\u{1b}[?1;1;0S\u{1b}[>2T\u{1b}[4l\u{1b}(B", 0),
            // Insert mode, soft reset, shift left, restore modes, malformed.
            ("\u{1b}[4h", 1),
            ("\u{1b}[!p", 1),
            ("\u{1b}[2 @", 1),
            ("\u{1b}[?7r", 1),
            ("\u{1b}[1?2H", 1),
            ("\u{1b}[9J\u{1b}[9K", 2),
            ("\u{1b}#8", 1),
        ]
        for (stream, unsupported) in cases {
            #expect(render(8, 2, stream).unsupportedSequences == unsupported, "\(stream.debugDescription)")
        }
    }
}
