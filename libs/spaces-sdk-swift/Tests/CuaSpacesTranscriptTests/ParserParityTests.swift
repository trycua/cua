import Testing
@testable import CuaSpacesTranscript

/// Readings the Rust and Swift parsers have to agree on. The Rust suite has the
/// same cases (`cua-spaces-transcript/tests/parser_parity.rs`); change both
/// together.
@Suite struct ParserParityTests {

    private func parse(_ stream: String) -> [TranscriptElement] {
        ClaudeCodeParser().parse(frame: .render(stream: "\u{1b}[?1049h" + stream, columns: 80, rows: 8)).elements
    }

    private func running(_ row: String) throws -> AgentRunning {
        let elements = parse(row)
        guard elements.count == 1, case .agentRunning(let value) = elements[0] else {
            throw TranscriptError.malformedCast("\(row.debugDescription) is \(elements)")
        }
        return value
    }

    @Test func testAGlyphDrawnInColourIsTheSameGlyph() throws {
        var texts: [String] = []
        for row in ["\u{26a0}\u{fe0f} Boom", "\u{23fa}\u{fe0f} Hello there", "\u{23f8}\u{fe0f} plan mode on"] {
            switch parse(row).first {
            case .error(let value): texts.append("error: " + value.text)
            case .agentMessage(let value): texts.append("message: " + value.text)
            case .modeIndicator(let value): texts.append("mode: " + value.mode.rawValue)
            default: texts.append("other")
            }
        }
        #expect(texts == ["error: Boom", "message: Hello there", "mode: plan"])
        let baking = try running("\u{2733}\u{fe0f} Baking\u{2026} (3s)")
        #expect(baking.verb == "Baking" && baking.elapsedSeconds == 3 && baking.tokens == nil)
    }

    @Test func testANumberTooLargeToHoldIsUnknown() throws {
        let huge = "99999999999999999999"
        #expect(try running("* Baking \(huge) tokens").tokens == nil)
        #expect(try running("* Baking for \(huge)s, for 3s").elapsedSeconds == nil)
        #expect(try running("* Baking for 3s, 1,234 tokens").elapsedSeconds == 3)
        #expect(try running("* Baking for 3s, 1,234 tokens").tokens == 1234)
    }

    /// U+0130 is longer in lower case.
    @Test func testALetterThatChangesLengthDoesNotHideTheNumbers() throws {
        let row = try running("* \u{130}n for 3s 59 tokens")
        #expect(row.verb == "\u{130}n" && row.elapsedSeconds == 3 && row.tokens == 59)
    }

    @Test func testAMarkOnASpaceIsNotPartOfTheNextWord() throws {
        let row = try running("* \u{200b}Baking \u{301}for 3s")
        #expect(row.verb == "Baking" && row.elapsedSeconds == 3)
        guard case .userMessage(let message) = parse("\u{276f} \u{200b}Hello").first else {
            Issue.record("not a user message")
            return
        }
        #expect(message.text == "Hello")
    }

    @Test func testAnOptionStartsWithADigit() {
        func isQuestion(_ rows: String) -> Bool {
            if case .question = parse(rows).first { return true }
            return false
        }
        #expect(isQuestion("Which one?\r\n1. This"))
        #expect(!isQuestion("Which one?\r\n\u{4e00}. This"))
    }

    @Test func testTheLeftmostOfTwoEqualBackgroundsWins() {
        for added in ClaudeCodeParser.addedBackgrounds {
            for removed in ClaudeCodeParser.removedBackgrounds {
                for (left, right, kind) in [(added, removed, Diff.Line.Kind.added), (removed, added, .removed)] {
                    let elements = parse("\u{23fa} Update(a)\r\n  \u{23bf}  Done\r\n"
                        + "\u{1b}[48;5;\(left)m     5  \u{1b}[48;5;\(right)mabcdefgh\u{1b}[m")
                    guard case .diff(let diff) = elements.last else {
                        Issue.record("\(elements)")
                        continue
                    }
                    #expect(diff.hunkLines[0].kind == kind, "\(left) then \(right)")
                }
            }
        }
    }

    @Test func testAPlaceholderMayTakeTwoRows() {
        let rule = String(repeating: "\u{2500}", count: 80)
        let elements = parse(rule + "\u{276f} \u{1b}[2mAsk\u{1b}[m\r\n  \u{1b}[2manything\u{1b}[m\r\n" + rule)
        guard elements.count == 1, case .composer(let composer) = elements[0] else {
            Issue.record("\(elements)")
            return
        }
        #expect(composer.content == "")
        #expect(composer.placeholder == "Ask\nanything")
    }
}
