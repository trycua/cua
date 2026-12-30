import Foundation

/// A single rendered character cell.
///
/// The parser reads text almost exclusively, but attributes are kept because
/// Claude Code uses colour to say things it says nowhere else: a diff's added
/// and removed lines differ only by background colour, and dim is how the
/// composer marks its placeholder. Throwing attributes away at the emulator
/// would make those distinctions unrecoverable downstream.
public struct ScreenCell: Sendable, Hashable {
    /// Everything drawn in this cell: a character and the zero-width marks
    /// that followed it. `" "` for an untouched cell. This is not always one
    /// `Character`: a zero-width space or a direction mark takes no cell of
    /// its own, yet never joins the grapheme before it.
    public internal(set) var text: String
    /// The grapheme drawn in this cell. `" "` for an untouched cell.
    public var character: Character {
        get { text.first ?? " " }
        set { text = String(newValue) }
    }
    public var attributes: CellAttributes
    /// True for the second half of a double-width character. Such a cell
    /// carries no character of its own and is skipped when reading text.
    public var isWideContinuation: Bool

    public init(character: Character = " ",
                attributes: CellAttributes = .default,
                isWideContinuation: Bool = false) {
        self.text = String(character)
        self.attributes = attributes
        self.isWideContinuation = isWideContinuation
    }

    public static let blank = ScreenCell()

    mutating func append(_ mark: Character) {
        var run = text.unicodeScalars.reversed().prefix(String.maxMarkRun).prefix { $0.isReorderedMark }.count
        text.appendStreamSafe(String(mark), markRun: &run)
    }
}

extension Unicode.Scalar {
    /// Whether normalization sorts this scalar among its neighbours.
    var isReorderedMark: Bool { properties.canonicalCombiningClass != .notReordered }
}

extension String {
    static let maxMarkRun = 30

    /// Appends `other` in Unicode's Stream-Safe Text Format (UAX #15): an
    /// invisible U+034F splits any run of more than 30 combining marks.
    /// Comparing or hashing a `Character` sorts each run of marks, in time
    /// quadratic in its length, so without the split a short stream stalls
    /// everything that reads the screen. `markRun` is how many marks this
    /// string ends with.
    mutating func appendStreamSafe(_ other: String, markRun: inout Int) {
        if other.utf8.count == 1 {
            append(other)
            markRun = 0
            return
        }
        for scalar in other.unicodeScalars {
            if !scalar.isReorderedMark {
                markRun = 0
            } else if markRun == Self.maxMarkRun {
                append("\u{34f}")
                markRun = 1
            } else {
                markRun += 1
            }
            append(Character(scalar))
        }
    }
}

/// SGR state, reduced to what can be read back off a frame.
public struct CellAttributes: Sendable, Hashable {
    public var bold: Bool = false
    public var dim: Bool = false
    public var italic: Bool = false
    public var underline: Bool = false
    public var inverse: Bool = false
    public var strikethrough: Bool = false
    /// Foreground colour, or `nil` for the terminal default.
    public var foreground: TerminalColor?
    /// Background colour, or `nil` for the terminal default.
    public var background: TerminalColor?

    public init() {}
    public static let `default` = CellAttributes()

    public var isPlain: Bool { self == .default }
}

/// A colour as the terminal expressed it. Deliberately *not* resolved to RGB
/// when the stream gave an index: a palette index is what was sent, and which
/// pixel that becomes is the display's business, not the parser's.
public enum TerminalColor: Sendable, Hashable {
    /// ANSI 0-7 and their bright variants 8-15, plus the 256-colour cube.
    case indexed(UInt8)
    case rgb(UInt8, UInt8, UInt8)
}

/// A rectangular grid of cells: what a human would have seen at one instant.
///
/// This is the only thing the parser is allowed to look at. Everything the
/// SDK publishes about a Claude Code session is a statement about *this*, so
/// the honesty rule (`FRICTION.md` §93) has a precise meaning: if it is not
/// on the grid, it is not observed.
public struct ScreenBuffer: Sendable, Hashable {
    /// Most columns, and most rows, a screen has.
    public static let maxSide = 4096
    /// Most cells a screen has (a 4K display full of tiny text is about half).
    /// Every cell costs memory, so a recording's header cannot ask for more.
    public static let maxCells = 1 << 19

    /// Whether a screen of this size can be rendered.
    public static func supports(columns: Int, rows: Int) -> Bool {
        columns <= maxSide && rows <= maxSide && max(0, columns) * max(0, rows) <= maxCells
    }

    public let columns: Int
    public let rows: Int
    public private(set) var cells: [ScreenCell]
    /// Cursor position, clamped into the grid. Row and column are zero-based.
    public var cursorRow: Int
    public var cursorColumn: Int
    public var cursorVisible: Bool
    /// True when the application has switched to the alternate screen buffer.
    /// Claude Code's full-screen UI runs on the alternate buffer; a frame
    /// taken while this is false is the shell's scrollback, not the agent UI.
    public var isAlternateScreen: Bool

    /// A blank screen. A size outside the supported range is clamped to it.
    public init(columns: Int, rows: Int) {
        self.columns = min(max(1, columns), Self.maxSide)
        self.rows = min(max(1, rows), Self.maxSide, Self.maxCells / self.columns)
        self.cells = Array(repeating: .blank, count: self.columns * self.rows)
        self.cursorRow = 0
        self.cursorColumn = 0
        self.cursorVisible = true
        self.isAlternateScreen = false
    }

    public subscript(row: Int, column: Int) -> ScreenCell {
        get {
            guard row >= 0, row < rows, column >= 0, column < columns else { return .blank }
            return cells[row * columns + column]
        }
        set {
            guard row >= 0, row < rows, column >= 0, column < columns else { return }
            cells[row * columns + column] = newValue
        }
    }

    /// One row as text, with trailing blanks removed.
    public func line(_ row: Int) -> String {
        guard row >= 0, row < rows else { return "" }
        var out = "", markRun = 0
        for cell in cells[row * columns..<(row + 1) * columns] where !cell.isWideContinuation {
            out.appendStreamSafe(cell.text, markRun: &markRun)
        }
        while out.hasSuffix(" ") { out.removeLast() }
        return out
    }

    /// Every row as text. Trailing blank rows are kept, because "the bottom
    /// three rows are empty" is a fact a layout parser uses.
    public var lines: [String] { (0..<rows).map { line($0) } }

    /// The whole frame as one newline-joined string.
    public var text: String { lines.joined(separator: "\n") }

    /// The attributes in effect across a run of a row, for callers that need
    /// to tell an added diff line from a removed one.
    public func attributes(row: Int) -> [CellAttributes] {
        (0..<columns).map { self[row, $0].attributes }
    }

    // MARK: - Mutation used by the emulator

    mutating func clearRow(_ row: Int, from: Int, through: Int, blank: ScreenCell) {
        let first = max(0, from), last = min(columns - 1, through)
        guard row >= 0, row < rows, first <= last else { return }
        splitWide(row, first)
        splitWide(row, last + 1)
        for column in first...last { cells[row * columns + column] = blank }
    }

    /// Adds a zero-width mark to a cell in place. Copying the cell instead
    /// makes a run of marks quadratic. The second half of a wide character
    /// holds no text, so a mark on it belongs to the first half.
    mutating func append(_ mark: Character, row: Int, column: Int) {
        guard row >= 0, row < rows, column >= 0, column < columns else { return }
        cells[row * columns + characterColumn(row, column)].append(mark)
    }

    /// Where the character that covers a cell starts.
    func characterColumn(_ row: Int, _ column: Int) -> Int {
        column > 0 && self[row, column].isWideContinuation ? column - 1 : column
    }

    /// Whether the character that starts in a cell covers the next one too.
    func isWide(_ row: Int, _ column: Int) -> Bool { self[row, column + 1].isWideContinuation }

    /// Removes what a cell holds, leaving a blank with the same attributes.
    mutating func take(_ row: Int, _ column: Int) -> ScreenCell {
        let cell = self[row, column]
        self[row, column] = ScreenCell(attributes: cell.attributes)
        return cell
    }

    /// Blanks a wide character that lies across the left edge of `column`.
    /// Changing only one of its halves would leave the other on screen.
    mutating func splitWide(_ row: Int, _ column: Int) {
        guard column > 0, self[row, column].isWideContinuation else { return }
        _ = take(row, column - 1)
        _ = take(row, column)
    }

    mutating func scrollUp(top: Int, bottom: Int, count: Int, blank: ScreenCell) {
        guard count > 0, top <= bottom else { return }
        let n = min(count, bottom - top + 1)
        cells.removeSubrange(top * columns..<(top + n) * columns)
        cells.insert(contentsOf: repeatElement(blank, count: n * columns),
                     at: (bottom + 1 - n) * columns)
    }

    mutating func scrollDown(top: Int, bottom: Int, count: Int, blank: ScreenCell) {
        guard count > 0, top <= bottom else { return }
        let n = min(count, bottom - top + 1)
        cells.removeSubrange((bottom + 1 - n) * columns..<(bottom + 1) * columns)
        cells.insert(contentsOf: repeatElement(blank, count: n * columns), at: top * columns)
    }

    /// Moves the cells of `row` from `column` on `count` places right, blanking
    /// the gap. Cells pushed past the edge are lost.
    mutating func insertCells(row: Int, column: Int, count: Int, blank: ScreenCell) {
        splitWide(row, column)
        splitWide(row, columns - count)
        let end = (row + 1) * columns
        cells.replaceSubrange(row * columns + column..<end,
                              with: repeatElement(blank, count: count) + cells[row * columns + column..<end - count])
    }

    /// Removes `count` cells of `row` at `column`, moving the rest left.
    mutating func deleteCells(row: Int, column: Int, count: Int, blank: ScreenCell) {
        splitWide(row, column)
        splitWide(row, column + count)
        let end = (row + 1) * columns
        cells.replaceSubrange(row * columns + column..<end,
                              with: cells[row * columns + column + count..<end] + repeatElement(blank, count: count))
    }

    mutating func fillAll(_ blank: ScreenCell) {
        cells = Array(repeating: blank, count: columns * rows)
    }
}
