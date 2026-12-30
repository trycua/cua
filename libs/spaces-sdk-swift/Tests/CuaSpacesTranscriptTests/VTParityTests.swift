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
}
