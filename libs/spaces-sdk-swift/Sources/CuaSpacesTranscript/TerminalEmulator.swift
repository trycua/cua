import Foundation

/// A VT100/xterm-class terminal emulator, sized to what a coding CLI actually
/// emits.
///
/// Why this exists at all: Claude Code repaints. It does not append. A single
/// spinner tick is `ESC[?25l ESC[H CR ESC[28B ✻ ESC[34;1H ESC[32;3H ESC[?25h`
/// — home, move down 28, draw one glyph, park the cursor. Concatenating the
/// byte stream produces a wall of glyphs in an order no human ever saw.
/// `FRICTION.md` §19 says every app writes its own parser and they all guess
/// differently; the first and largest guess is "the output is the transcript",
/// and it is wrong.
///
/// Scope, stated so callers know the limits rather than discovering them:
///
/// * Implemented: CUP/HVP, CUU/CUD/CUF/CUB, CHA/VPA, CNL/CPL, ED, EL, ICH,
///   DCH, IL, DL, ECH, SU, SD, DECSTBM scroll regions, DECOM origin mode,
///   DECSC/DECRC, index and reverse index, SGR (1-9, 21-29, 30-37, 39, 40-47,
///   49, 90-97, 100-107 and both 256-colour and truecolour extended forms),
///   DECAWM autowrap with the deferred-wrap rule, DECTCEM cursor visibility,
///   the 1047/1048/1049 alternate screen, tabs with default 8-column stops,
///   and OSC 0/1/2 window titles (captured, since the live turn state is in
///   there).
/// * Parsed and deliberately ignored: DCS, SOS, PM and APC strings, mouse and
///   bracketed-paste mode sets, keyboard options, charset designation,
///   XTVERSION and other query sequences. They change nothing a reader of the
///   frame can see.
/// * Not implemented: double-width/double-height line attributes (DECDWL),
///   sixel, insert mode, soft reset, and the soft character set.
///   `unsupportedSequences` counts every sequence that fell through, so a
///   frame produced from a stream using them can be recognised as
///   lower-confidence rather than quietly trusted.
public struct TerminalEmulator: Sendable {
    public private(set) var screen: ScreenBuffer
    /// The most recent OSC 0/1/2 window title. Claude Code writes the live
    /// spinner glyph and the turn's subject here, which is the one piece of
    /// turn state that survives even when the grid is mid-repaint.
    public private(set) var windowTitle: String = ""
    /// Count of sequences the emulator recognised as escape sequences but did
    /// not act on. Non-zero does not mean the frame is wrong; it means the
    /// frame is not a complete account of the stream.
    public private(set) var unsupportedSequences: Int = 0

    private var attributes = CellAttributes()
    private var savedCursor = SavedCursor()
    private var scrollTop = 0
    private var scrollBottom: Int
    private var autowrap = true
    private var pendingWrap = false
    /// Rows are counted from the top of the scroll region, and stay in it.
    private var originMode = false
    /// Whether each column is a tab stop.
    private var tabStops: [Bool]

    /// What DECSC saves. The default is what DECRC restores when nothing was
    /// saved.
    private struct SavedCursor: Sendable {
        var row = 0
        var column = 0
        var attributes = CellAttributes()
        var pendingWrap = false
        var originMode = false
    }

    /// The primary screen and its saved cursor, while the alternate one shows.
    private var savedPrimary: (screen: ScreenBuffer, cursor: SavedCursor)?

    // Incremental parser state.
    private enum State: Sendable {
        case ground
        case escape
        case csi
        case osc
        case oscEscape
        case dcs
        case dcsEscape
        case escapeIntermediate
    }
    /// Largest value a control sequence parameter takes; anything bigger
    /// means this. It is past every screen edge and safe to add to a position.
    private static let maxParameter = 65535
    /// Longest OSC string or control sequence kept. A longer one is read to
    /// its end and dropped.
    private static let maxString = 1 << 16

    private var state: State = .ground
    private var parameterBytes: [UInt8] = []
    private var intermediateBytes: [UInt8] = []
    private var stringBuffer: [UInt8] = []
    private var utf8Decoder = UTF8Accumulator()

    public init(columns: Int, rows: Int) {
        self.screen = ScreenBuffer(columns: columns, rows: rows)
        self.scrollBottom = screen.rows - 1
        self.tabStops = (0..<screen.columns).map { $0 > 0 && $0 % 8 == 0 }
    }

    private var blankCell: ScreenCell {
        // Erasing uses the *current background* but never the current
        // foreground or text attributes: that is what xterm does, and getting
        // it wrong makes whole erased regions inherit a colour and turns a
        // diff-colour heuristic into nonsense.
        var blank = CellAttributes()
        blank.background = attributes.background
        return ScreenCell(character: " ", attributes: blank)
    }

    // MARK: - Feeding

    public mutating func feed(_ text: String) {
        feed(Array(text.utf8))
    }

    public mutating func feed(_ bytes: [UInt8]) {
        for byte in bytes { consume(byte) }
    }

    private mutating func consume(_ byte: UInt8) {
        if state != .ground {
            switch byte {
            case 0x18, 0x1a: // CAN and SUB abandon any sequence
                unsupportedSequences += 1
                state = .ground
                return
            case 0x1b:
                // ESC abandons a sequence and starts another, except that in
                // a string it may be the first half of the terminator.
                switch state {
                case .osc: state = .oscEscape
                case .dcs: state = .dcsEscape
                default:
                    unsupportedSequences += 1
                    beginEscape()
                }
                return
            case 0x00...0x1f, 0x7f:
                // Other control characters act without ending the sequence.
                if state == .escape || state == .csi || state == .escapeIntermediate {
                    control(byte)
                    return
                }
            default:
                break
            }
        }
        switch state {
        case .ground:
            ground(byte)
        case .escape:
            escape(byte)
        case .csi:
            csi(byte)
        case .osc:
            if byte == 0x07 { finishOSC(); state = .ground }
            // One byte over the limit marks the string as too long.
            else if stringBuffer.count <= Self.maxString { stringBuffer.append(byte) }
        case .oscEscape where byte == 0x5c:
            finishOSC()
            state = .ground
        case .dcs:
            break
        case .dcsEscape where byte == 0x5c:
            unsupportedSequences += 1
            state = .ground
        case .oscEscape, .dcsEscape:
            // The string never ended: its ESC began this sequence.
            unsupportedSequences += 1
            beginEscape()
            consume(byte)
        case .escapeIntermediate:
            if !(0x20...0x2f).contains(byte) { state = .ground }
        }
    }

    private mutating func beginEscape() {
        utf8Decoder.reset()
        state = .escape
        parameterBytes.removeAll(keepingCapacity: true)
        intermediateBytes.removeAll(keepingCapacity: true)
    }

    private mutating func ground(_ byte: UInt8) {
        switch byte {
        case 0x1b:
            beginEscape()
        case 0x00...0x1f, 0x7f:
            utf8Decoder.reset()
            control(byte)
        default:
            if let scalar = utf8Decoder.push(byte) { put(scalar) }
        }
    }

    /// A control character. Those that move nothing draw nothing either.
    private mutating func control(_ byte: UInt8) {
        switch byte {
        case 0x08:
            pendingWrap = false
            screen.cursorColumn = max(0, screen.cursorColumn - 1)
        case 0x09:
            tab()
        case 0x0a, 0x0b, 0x0c:
            lineFeed()
        case 0x0d:
            pendingWrap = false
            screen.cursorColumn = 0
        default:
            break
        }
    }

    private mutating func escape(_ byte: UInt8) {
        switch byte {
        case 0x5b: // [
            state = .csi
        case 0x5d: // ]
            stringBuffer.removeAll(keepingCapacity: true)
            state = .osc
        case 0x50, 0x58, 0x5e, 0x5f: // P X ^ _ — DCS, SOS, PM and APC strings
            state = .dcs
        case 0x20...0x2f:
            // Designating a character set (`ESC ( B`) shows nothing.
            if !(0x28...0x2b).contains(byte) { unsupportedSequences += 1 }
            state = .escapeIntermediate
        case 0x37: // 7 — DECSC
            saveCursor(); state = .ground
        case 0x38: // 8 — DECRC
            restoreCursor(); state = .ground
        case 0x44: // D — IND
            lineFeed(); state = .ground
        case 0x45: // E — NEL
            screen.cursorColumn = 0; lineFeed(); state = .ground
        case 0x4d: // M — RI
            reverseIndex(); state = .ground
        case 0x63: // c — RIS
            reset(); state = .ground
        case 0x3d, 0x3e: // = > keypad modes
            state = .ground
        default:
            unsupportedSequences += 1
            state = .ground
        }
    }

    private mutating func csi(_ byte: UInt8) {
        switch byte {
        // One byte over the limit marks the sequence as too long.
        case 0x30...0x3f: // parameter bytes, including ? < > and ;
            if parameterBytes.count <= Self.maxString { parameterBytes.append(byte) }
        case 0x20...0x2f: // intermediate
            if intermediateBytes.count <= Self.maxString { intermediateBytes.append(byte) }
        case 0x40...0x7e: // final
            if max(parameterBytes.count, intermediateBytes.count) > Self.maxString {
                unsupportedSequences += 1
            } else {
                dispatchCSI(final: byte)
            }
            state = .ground
        default:
            unsupportedSequences += 1
            state = .ground
        }
    }

    // MARK: - CSI dispatch

    private var parameters: [Int] {
        parameterBytes.isEmpty ? [] : Self.parameterGroups(parameterBytes).map { $0[0] }
    }

    /// Parameter bytes as `;` separated groups of `:` separated numbers. There
    /// is always a group, and a group always has a number.
    private static func parameterGroups(_ bytes: [UInt8]) -> [[Int]] {
        bytes.split(separator: UInt8(ascii: ";"), omittingEmptySubsequences: false).map {
            $0.split(separator: UInt8(ascii: ":"), omittingEmptySubsequences: false).map(number)
        }
    }

    /// A missing or malformed number is 0; one past `maxParameter` is that.
    private static func number(_ digits: ArraySlice<UInt8>) -> Int {
        guard digits.allSatisfy({ (0x30...0x39).contains($0) }) else { return 0 }
        return digits.reduce(0) { min($0 * 10 + Int($1 - 0x30), maxParameter) }
    }

    /// A count or a one-based position.
    private func parameter(_ index: Int, default value: Int) -> Int {
        let list = parameters
        guard index < list.count, list[index] != 0 else { return value }
        return list[index]
    }

    private mutating func dispatchCSI(final: UInt8) {
        // A private marker (`<`, `=`, `>` or `?`) or an intermediate byte makes
        // another command of the same final byte: `CSI > 4;2 m` sets a
        // keyboard option, not a style.
        let markers: ClosedRange<UInt8> = 0x3c...0x3f
        let marker = parameterBytes.first.flatMap { markers.contains($0) ? $0 : nil }
        if marker != nil { parameterBytes.removeFirst() }
        guard !parameterBytes.contains(where: markers.contains) else {
            unsupportedSequences += 1
            return
        }
        guard intermediateBytes.isEmpty else {
            // Cursor shapes and mode queries (final q and p) show nothing.
            let isQuery = final == 0x70 && intermediateBytes != [UInt8(ascii: "!")]
            if final != 0x71, !isQuery { unsupportedSequences += 1 }
            return
        }
        switch (marker, final) {
        case (nil, _):
            break
        case (0x3f, 0x68): // ? h — DECSET
            return setModes(true)
        case (0x3f, 0x6c): // ? l — DECRST
            return setModes(false)
        case (0x3f, 0x4a), (0x3f, 0x4b):
            break // ? J, ? K: erasing all but protected characters; none are
        case (_, 0x53), (_, 0x54), (_, 0x63), (_, 0x68), (_, 0x6c), (_, 0x6d),
             (_, 0x6e), (_, 0x70), (_, 0x71), (_, 0x74), (_, 0x75):
            return // S T c h l m n p q t u: queries, reports, keyboard and title options
        default:
            unsupportedSequences += 1
            return
        }
        // Moving, erasing and shifting give up a pending wrap. Styles, modes,
        // tabs and scrolling keep it.
        switch final {
        case 0x40...0x48, 0x4a...0x4d, 0x50, 0x58, 0x5a, 0x60, 0x64, 0x66:
            pendingWrap = false
        default:
            break
        }
        switch final {
        case 0x41: // A — CUU
            cursorUp(parameter(0, default: 1))
        case 0x42: // B — CUD
            cursorDown(parameter(0, default: 1))
        case 0x43: // C — CUF
            screen.cursorColumn = min(screen.columns - 1, screen.cursorColumn + parameter(0, default: 1))
        case 0x44: // D — CUB
            screen.cursorColumn = max(0, screen.cursorColumn - parameter(0, default: 1))
        case 0x45: // E — CNL
            cursorDown(parameter(0, default: 1))
            screen.cursorColumn = 0
        case 0x46: // F — CPL
            cursorUp(parameter(0, default: 1))
            screen.cursorColumn = 0
        case 0x47, 0x60: // G, ` — CHA / HPA
            screen.cursorColumn = clampColumn(parameter(0, default: 1) - 1)
        case 0x48, 0x66: // H, f — CUP / HVP
            moveToRow(parameter(0, default: 1) - 1)
            screen.cursorColumn = clampColumn(parameter(1, default: 1) - 1)
        case 0x49: // I — CHT
            tab(parameter(0, default: 1))
        case 0x4a: // J — ED
            eraseInDisplay(parameters.first ?? 0)
        case 0x4b: // K — EL
            eraseInLine(parameters.first ?? 0)
        case 0x4c: // L — IL
            guard cursorIsInScrollRegion else { break }
            screen.scrollDown(top: screen.cursorRow, bottom: scrollBottom,
                              count: parameter(0, default: 1), blank: blankCell)
            screen.cursorColumn = 0
        case 0x4d: // M — DL
            guard cursorIsInScrollRegion else { break }
            screen.scrollUp(top: screen.cursorRow, bottom: scrollBottom,
                            count: parameter(0, default: 1), blank: blankCell)
            screen.cursorColumn = 0
        case 0x50: // P — DCH
            deleteCharacters(parameter(0, default: 1))
        case 0x53: // S — SU
            screen.scrollUp(top: scrollTop, bottom: scrollBottom,
                            count: parameter(0, default: 1), blank: blankCell)
        case 0x54: // T — SD
            screen.scrollDown(top: scrollTop, bottom: scrollBottom,
                              count: parameter(0, default: 1), blank: blankCell)
        case 0x58: // X — ECH
            let count = parameter(0, default: 1)
            screen.clearRow(screen.cursorRow, from: screen.cursorColumn,
                            through: screen.cursorColumn + count - 1, blank: blankCell)
        case 0x5a: // Z — CBT
            backTab(parameter(0, default: 1))
        case 0x40: // @ — ICH
            insertCharacters(parameter(0, default: 1))
        case 0x64: // d — VPA
            moveToRow(parameter(0, default: 1) - 1)
        case 0x67: // g — TBC
            switch parameters.first ?? 0 {
            case 0: tabStops[screen.cursorColumn] = false
            case 3: tabStops = Array(repeating: false, count: screen.columns)
            default: break
            }
        case 0x68: // h — SM: insert and new-line modes, which are not implemented
            unsupportedSequences += 1
        case 0x6c: // l — RM: they are never on
            break
        case 0x6d: // m — SGR
            applySGR()
        case 0x72: // r — DECSTBM
            let top = clampRow(parameter(0, default: 1) - 1)
            let bottom = clampRow(parameters.count > 1 && parameters[1] != 0
                                  ? parameters[1] - 1 : screen.rows - 1)
            if top < bottom { scrollTop = top; scrollBottom = bottom; home() }
        case 0x73: // s — save cursor
            saveCursor()
        case 0x75: // u — restore cursor
            restoreCursor()
        case 0x63, 0x6e, 0x70, 0x71, 0x74: // c n p q t — queries and reports
            break
        default:
            unsupportedSequences += 1
        }
    }

    private mutating func saveCursor() {
        savedCursor = SavedCursor(row: screen.cursorRow, column: screen.cursorColumn,
                                  attributes: attributes, pendingWrap: pendingWrap,
                                  originMode: originMode)
    }

    private mutating func restoreCursor() {
        screen.cursorRow = savedCursor.row
        screen.cursorColumn = savedCursor.column
        attributes = savedCursor.attributes
        pendingWrap = savedCursor.pendingWrap
        originMode = savedCursor.originMode
    }

    private mutating func setModes(_ on: Bool) {
        for mode in parameters {
            switch mode {
            case 6: originMode = on; home()
            case 7: autowrap = on
            case 25: screen.cursorVisible = on
            case 1047, 1049: switchAlternateScreen(on)
            case 1048: if on { saveCursor() } else { restoreCursor() }
            default:
                break // mouse reporting, bracketed paste, focus events: invisible
            }
        }
    }

    /// Each screen has a saved cursor of its own.
    private mutating func switchAlternateScreen(_ on: Bool) {
        if on {
            guard savedPrimary == nil else { return }
            saveCursor()
            savedPrimary = (screen, savedCursor)
            savedCursor = SavedCursor()
            screen.fillAll(blankCell)
            screen.cursorRow = 0
            screen.cursorColumn = 0
            screen.isAlternateScreen = true
            pendingWrap = false
        } else {
            guard var primary = savedPrimary else { return }
            primary.screen.cursorVisible = screen.cursorVisible
            screen = primary.screen
            savedCursor = primary.cursor
            savedPrimary = nil
            restoreCursor()
        }
    }

    // MARK: - SGR

    private mutating func applySGR() {
        // `38:2::r:g:b` is one group and `38;2;r;g;b` is five. Both forms
        // appear in the wild, and only the first may name a colour space.
        let groups = Self.parameterGroups(parameterBytes)
        var index = 0
        while index < groups.count {
            let group = groups[index]
            let code = group[0]
            switch code {
            case 0: attributes = CellAttributes()
            case 1: attributes.bold = true
            case 2: attributes.dim = true
            case 3: attributes.italic = true
            // `4:3` is a curly underline and `4:0` is none.
            case 4: attributes.underline = group.count < 2 || group[1] != 0
            case 7: attributes.inverse = true
            case 9: attributes.strikethrough = true
            case 21: attributes.underline = true // a double underline
            case 22: attributes.bold = false; attributes.dim = false
            case 23: attributes.italic = false
            case 24: attributes.underline = false
            case 27: attributes.inverse = false
            case 29: attributes.strikethrough = false
            case 30...37: attributes.foreground = .indexed(UInt8(code - 30))
            case 39: attributes.foreground = nil
            case 40...47: attributes.background = .indexed(UInt8(code - 40))
            case 49: attributes.background = nil
            case 90...97: attributes.foreground = .indexed(UInt8(code - 90 + 8))
            case 100...107: attributes.background = .indexed(UInt8(code - 100 + 8))
            case 38, 48, 58:
                let colour: TerminalColor?
                if group.count > 1 {
                    colour = Self.extendedColour(Array(group.dropFirst()), colons: true)
                } else {
                    let rest = groups[(index + 1)...].prefix(4).map { $0[0] }
                    switch rest.first {
                    case 5: index += 2
                    case 2: index += 4
                    default: index = groups.count // the rest cannot be read
                    }
                    colour = Self.extendedColour(rest, colons: false)
                }
                // 58 colours the underline, which a frame leaves out.
                if let colour, code == 38 { attributes.foreground = colour }
                if let colour, code == 48 { attributes.background = colour }
            default:
                break
            }
            index += 1
        }
    }

    /// The colour named by what follows a 38, 48 or 58. ITU T.416 puts a
    /// colour space, usually empty, before the red of the colon form; many
    /// programs leave it out, which only the number of values reveals.
    private static func extendedColour(_ values: [Int], colons: Bool) -> TerminalColor? {
        if values.first == 5, values.count > 1 { return .indexed(UInt8(clamping: values[1])) }
        guard values.first == 2, values.count > 3 else { return nil }
        let rgb = values.dropFirst(colons && values.count > 4 ? 2 : 1).map { UInt8(clamping: $0) }
        return .rgb(rgb[0], rgb[1], rgb[2])
    }

    // MARK: - OSC

    private mutating func finishOSC() {
        guard stringBuffer.count <= Self.maxString else {
            unsupportedSequences += 1
            return
        }
        // Split the bytes: in a `String`, a title that starts with a combining
        // mark joins the separator and hides it.
        guard let separator = stringBuffer.firstIndex(of: UInt8(ascii: ";")) else { return }
        let code = String(decoding: stringBuffer[..<separator], as: UTF8.self)
        let value = String(decoding: stringBuffer[(separator + 1)...], as: UTF8.self)
        stringBuffer.removeAll(keepingCapacity: true)
        if code == "0" || code == "1" || code == "2" {
            windowTitle = value
        }
    }

    // MARK: - Primitives

    /// Inserting and deleting lines does nothing outside the scroll region.
    private var cursorIsInScrollRegion: Bool {
        screen.cursorRow >= scrollTop && screen.cursorRow <= scrollBottom
    }

    private func clampRow(_ row: Int) -> Int { min(max(0, row), screen.rows - 1) }
    private func clampColumn(_ column: Int) -> Int { min(max(0, column), screen.columns - 1) }

    /// The top-left corner, or that of the scroll region in origin mode.
    private mutating func home() {
        moveToRow(0)
        screen.cursorColumn = 0
        pendingWrap = false
    }

    private mutating func moveToRow(_ row: Int) {
        screen.cursorRow = originMode ? min(clampRow(row + scrollTop), scrollBottom) : clampRow(row)
    }

    /// Stops at the top of the scroll region, unless it starts above it.
    private mutating func cursorUp(_ count: Int) {
        let first = screen.cursorRow >= scrollTop ? scrollTop : 0
        screen.cursorRow = max(first, screen.cursorRow - count)
    }

    /// Stops at the bottom of the scroll region, unless it starts below it.
    private mutating func cursorDown(_ count: Int) {
        let last = screen.cursorRow <= scrollBottom ? scrollBottom : screen.rows - 1
        screen.cursorRow = min(last, screen.cursorRow + count)
    }

    private mutating func put(_ scalar: Unicode.Scalar) {
        // C1 controls draw nothing.
        if (0x80...0x9f).contains(scalar.value) { return }
        let width = scalar.cellWidth
        // The character that was just written. It is under the cursor while a
        // wrap is pending.
        let back = pendingWrap ? 0 : 1
        let row = screen.cursorRow
        let column = screen.characterColumn(row, max(0, screen.cursorColumn - back))
        if screen.cursorColumn >= back, scalar.continuesEmoji(in: screen[row, column].text) {
            let hasRoom = screen.columns > 1 && (column + 1 < screen.columns || autowrap)
            if screen.isWide(row, column) || !hasRoom {
                screen.append(Character(scalar), row: row, column: column)
            } else {
                // Drawn narrow so far: draw it again, wide.
                var cell = screen.take(row, column)
                cell.append(Character(scalar))
                screen.cursorColumn = column
                pendingWrap = false
                draw(cell, width: 2)
            }
        } else if width == 0 {
            screen.append(Character(scalar), row: row, column: column)
        } else {
            draw(ScreenCell(character: Character(scalar), attributes: attributes), width: width)
        }
    }

    private mutating func draw(_ cell: ScreenCell, width: Int) {
        if pendingWrap && autowrap {
            screen.cursorColumn = 0
            lineFeed()
        }
        if screen.cursorColumn + width > screen.columns {
            if autowrap {
                screen.cursorColumn = 0
                lineFeed()
            } else {
                // A one-column screen has no room for a wide character.
                screen.cursorColumn = max(0, screen.columns - width)
            }
        }
        let row = screen.cursorRow, column = screen.cursorColumn
        screen.splitWide(row, column)
        screen.splitWide(row, column + width)
        screen[row, column] = cell
        if width == 2 {
            screen[row, column + 1] =
                ScreenCell(character: " ", attributes: cell.attributes, isWideContinuation: true)
        }
        screen.cursorColumn += width
        if screen.cursorColumn >= screen.columns {
            // xterm's deferred wrap: the cursor sits on the last column and
            // only wraps when the *next* printable arrives. Wrapping eagerly
            // inserts a blank line every time a line exactly fills the width,
            // which for a box-drawn UI is every single frame.
            screen.cursorColumn = screen.columns - 1
            pendingWrap = true
        }
    }

    private mutating func lineFeed() {
        pendingWrap = false
        if screen.cursorRow == scrollBottom {
            screen.scrollUp(top: scrollTop, bottom: scrollBottom, count: 1, blank: blankCell)
        } else if screen.cursorRow < screen.rows - 1 {
            screen.cursorRow += 1
        }
    }

    private mutating func reverseIndex() {
        pendingWrap = false
        if screen.cursorRow == scrollTop {
            screen.scrollDown(top: scrollTop, bottom: scrollBottom, count: 1, blank: blankCell)
        } else if screen.cursorRow > 0 {
            screen.cursorRow -= 1
        }
    }

    /// Moves right past `count` tab stops, or to the last column.
    private mutating func tab(_ count: Int = 1) {
        var left = count
        while left > 0, screen.cursorColumn < screen.columns - 1 {
            screen.cursorColumn += 1
            if tabStops[screen.cursorColumn] { left -= 1 }
        }
    }

    /// Moves left past `count` tab stops, or to the first column.
    private mutating func backTab(_ count: Int) {
        var left = count
        while left > 0, screen.cursorColumn > 0 {
            screen.cursorColumn -= 1
            if tabStops[screen.cursorColumn] { left -= 1 }
        }
    }

    private mutating func eraseInDisplay(_ mode: Int) {
        switch mode {
        case 0:
            screen.clearRow(screen.cursorRow, from: screen.cursorColumn,
                            through: screen.columns - 1, blank: blankCell)
            if screen.cursorRow + 1 <= screen.rows - 1 {
                for row in (screen.cursorRow + 1)...(screen.rows - 1) {
                    screen.clearRow(row, from: 0, through: screen.columns - 1, blank: blankCell)
                }
            }
        case 1:
            screen.clearRow(screen.cursorRow, from: 0, through: screen.cursorColumn, blank: blankCell)
            if screen.cursorRow > 0 {
                for row in 0...(screen.cursorRow - 1) {
                    screen.clearRow(row, from: 0, through: screen.columns - 1, blank: blankCell)
                }
            }
        case 2:
            screen.fillAll(blankCell)
        case 3:
            break // the scrollback, which is not kept
        default:
            unsupportedSequences += 1
        }
    }

    private mutating func eraseInLine(_ mode: Int) {
        switch mode {
        case 0:
            screen.clearRow(screen.cursorRow, from: screen.cursorColumn,
                            through: screen.columns - 1, blank: blankCell)
        case 1:
            screen.clearRow(screen.cursorRow, from: 0, through: screen.cursorColumn, blank: blankCell)
        case 2:
            screen.clearRow(screen.cursorRow, from: 0, through: screen.columns - 1, blank: blankCell)
        default:
            unsupportedSequences += 1
        }
    }

    private mutating func insertCharacters(_ count: Int) {
        screen.insertCells(row: screen.cursorRow, column: screen.cursorColumn,
                           count: min(count, screen.columns - screen.cursorColumn), blank: blankCell)
    }

    private mutating func deleteCharacters(_ count: Int) {
        screen.deleteCells(row: screen.cursorRow, column: screen.cursorColumn,
                           count: min(count, screen.columns - screen.cursorColumn), blank: blankCell)
    }

    private mutating func reset() {
        let columns = screen.columns, rows = screen.rows
        self = TerminalEmulator(columns: columns, rows: rows)
    }
}

// MARK: - UTF-8 accumulation

/// Decodes UTF-8 one byte at a time. The emulator is fed chunks that split
/// wherever the recording split them, so a decoder that requires whole
/// sequences would lose every character that straddles a boundary.
struct UTF8Accumulator: Sendable {
    private var buffer: [UInt8] = []
    private var expected = 0

    mutating func reset() { buffer.removeAll(keepingCapacity: true); expected = 0 }

    mutating func push(_ byte: UInt8) -> Unicode.Scalar? {
        if expected == 0 {
            switch byte {
            case 0x00...0x7f:
                return Unicode.Scalar(byte)
            case 0xc2...0xdf: expected = 1
            case 0xe0...0xef: expected = 2
            case 0xf0...0xf4: expected = 3
            default:
                return nil // stray continuation or invalid lead: drop it
            }
            buffer = [byte]
            return nil
        }
        guard byte & 0xc0 == 0x80 else {
            // Not a continuation. Abandon the partial sequence and
            // reinterpret this byte as a fresh lead.
            reset()
            return push(byte)
        }
        buffer.append(byte)
        expected -= 1
        guard expected == 0 else { return nil }
        let decoded = String(decoding: buffer, as: UTF8.self)
        buffer.removeAll(keepingCapacity: true)
        return decoded.unicodeScalars.first
    }
}
