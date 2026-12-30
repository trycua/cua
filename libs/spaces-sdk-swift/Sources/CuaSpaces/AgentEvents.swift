import Foundation

/// A monotonic position in one run's output.
///
/// Opaque on purpose: today it is a line offset into the transcript the SDK has
/// assembled from successive tails, and it must be free to become a
/// server-issued token without a source break.
public struct OutputCursor: Sendable, Hashable, Comparable, Codable,
                            CustomStringConvertible {
    let line: Int
    init(line: Int) { self.line = line }

    /// Everything this SDK has seen, from the start.
    public static let beginning = OutputCursor(line: Int.min)
    /// "From now on." Nothing already in the window is replayed.
    public static let live = OutputCursor(line: Int.max)

    public static func < (a: OutputCursor, b: OutputCursor) -> Bool { a.line < b.line }
    public var description: String {
        switch self {
        case .live: return "live"
        case .beginning: return "beginning"
        default: return "line \(line)"
        }
    }
}

/// One page of a run's output.
public struct OutputPage: Sendable, Hashable {
    public let events: [AgentEvent]
    /// Pass this back as `from:` to continue.
    public let next: OutputCursor
    /// `true` when output existed before this page and is **gone** — the
    /// harness publishes a fixed-size tail (`output_tail`), so a run that talks
    /// faster than you read loses its earlier lines. Truncation used to be
    /// silent; "this agent said little" is now distinguishable from "I am
    /// seeing the last page".
    public let truncatedBefore: Bool
    public let reachedEnd: Bool

    public init(events: [AgentEvent], next: OutputCursor,
                truncatedBefore: Bool, reachedEnd: Bool) {
        self.events = events
        self.next = next
        self.truncatedBefore = truncatedBefore
        self.reachedEnd = reachedEnd
    }
}

/// Agent output as typed events.
///
/// **The honesty rule, and it is the point of this type.** The Spaces harness
/// publishes one thing about a run's output: `output_tail`, a fixed window of
/// terminal scrollback. From that, the only cases the SDK will ever produce
/// unqualified are `.text`, `.raw` and `.finished`, plus `.stateChanged`, which
/// comes from the harness's own published status. Those carry
/// `isInferred == false`.
///
/// Everything richer — `.toolUse`, `.question`, `.artifact` — is a **guess made
/// by reading scrollback**, and is produced only when the caller has explicitly
/// imported `CuaSpacesTranscript` and installed a classifier. Those carry
/// `isInferred == true`, and a UI may then choose to render a plain bubble
/// rather than a card with buttons.
///
/// The SDK will never mint a `.question` or a `.toolUse` the agent did not
/// offer. One shared guess, opted into, labelled — instead of nine private ones
/// that each look like a fact.
public struct AgentEvent: Sendable, Hashable, Identifiable {
    public let id: UUID
    public let run: RunID
    public let cursor: OutputCursor
    public let turn: Turn.ID?
    public let at: Date?
    public let kind: Kind
    /// `true` when a classifier guessed this event out of terminal scrollback
    /// rather than the harness having published it.
    public let isInferred: Bool

    public enum Kind: Sendable, Hashable {
        /// A line of output. ANSI already stripped, on unicode **scalars** —
        /// `\r\n` is two scalars, not one `Character`.
        case text(String)
        /// A line the SDK could not say anything more about than that it
        /// arrived. Present so the SDK never has to guess to keep going.
        case raw(String)
        /// Published by the harness, never inferred.
        case stateChanged(AgentState, reason: String)
        case finished(exitCode: Int?)
        // --- inferred-only below: never produced without a classifier ---
        case toolUse(name: String, summary: String)
        case artifact(RemoteFile)
        case question(String)
        case turnEnded(Turn.ID)
    }

    public init(id: UUID = UUID(), run: RunID, cursor: OutputCursor, turn: Turn.ID? = nil,
                at: Date? = nil, kind: Kind, isInferred: Bool) {
        self.id = id
        self.run = run
        self.cursor = cursor
        self.turn = turn
        self.at = at
        self.kind = kind
        self.isInferred = isInferred
    }

    /// The plain-text projection of any event, always populated, so a caller
    /// that only wants a boring transcript never switches on `kind`.
    public var text: String {
        switch kind {
        case let .text(s), let .raw(s), let .question(s): return s
        case let .stateChanged(state, reason): return "[\(state.rawValue)] \(reason)"
        case let .finished(code): return code.map { "[exited \($0)]" } ?? "[finished]"
        case let .toolUse(name, summary): return summary.isEmpty ? name : "\(name): \(summary)"
        case let .artifact(file): return file.path
        case .turnEnded: return ""
        }
    }
}

/// One turn of the conversation.
///
/// A turn is bounded by the SDK's own record of the cursor at the moment a
/// message was delivered, so the boundary does not depend on the app having
/// been watching the tail when it happened.
public struct Turn: Sendable, Hashable, Identifiable {
    public struct ID: SpacesIdentifier {
        public let rawValue: String
        public init(_ rawValue: String) { self.rawValue = rawValue }
    }

    public let id: ID
    public let run: RunID
    /// `nil` for the turn the run was started with.
    public let message: String?
    public let startedAt: Date?
    public let began: OutputCursor
    public let ended: OutputCursor?
    public let delivery: Delivery?
    /// `true` when this turn's output has fallen out of the harness's window,
    /// so slicing the transcript at `began` would be a lie.
    public let outputLost: Bool

    public init(id: ID, run: RunID, message: String?, startedAt: Date?,
                began: OutputCursor, ended: OutputCursor?, delivery: Delivery?,
                outputLost: Bool) {
        self.id = id
        self.run = run
        self.message = message
        self.startedAt = startedAt
        self.began = began
        self.ended = ended
        self.delivery = delivery
        self.outputLost = outputLost
    }
}

// MARK: - The classifier seam

/// The seam an opt-in transcript parser plugs into.
///
/// `CuaSpaces` itself ships **no** conforming type. `CuaSpacesTranscript` ships
/// one, and importing it is the act of consent: from then on, richer events
/// appear and every one of them says `isInferred == true`.
public protocol AgentTranscriptClassifying: Sendable {
    /// Return `nil` to leave the line as plain `.text`. A returned kind is
    /// always published with `isInferred == true`.
    func classify(line: String, in run: RunID) -> AgentEvent.Kind?
}

// MARK: - Assembling a transcript from a sliding window

/// Successive `output_tail` windows, assembled into one transcript, with loss
/// detected rather than papered over.
struct TranscriptWindow: Sendable {
    private(set) var lines: [String] = []
    /// The position of `lines[0]`. A longer tail can reach back before the
    /// first line held: those lines get positions below it, so a cursor
    /// already handed out keeps naming the line it named.
    private(set) var startIndex = 0
    /// `true` once a window has slid past something we never saw.
    private(set) var lostBefore = false

    var endIndex: Int { startIndex + lines.count }

    /// The line at a position from `startIndex..<endIndex`.
    subscript(position: Int) -> String { lines[position - startIndex] }

    /// Fold in one tail: any length, and possibly older than the last one.
    mutating func ingest(_ tail: String?) {
        guard let tail, !tail.isEmpty else { return }
        var incoming = TranscriptWindow.split(tail)
        // The end of the last line, not a line of its own.
        if incoming.last == "" { incoming.removeLast() }
        guard !incoming.isEmpty else { return }
        guard !lines.isEmpty else {
            lines = incoming
            return
        }
        // Everything held is in what arrived (the first poll after it, or a
        // longer tail). The last line may have been cut off mid-write.
        for grown in [false, true] {
            if let offset = Self.offset(of: lines, in: incoming, lastMayGrow: grown) {
                lines = incoming
                startIndex -= offset
                if offset > 0 { lostBefore = false }
                return
            }
        }
        // Everything that arrived is held already (a shorter tail, or an
        // answer overtaken by a newer one). One line proves that only at the end.
        if incoming.count > 1 || incoming.last == lines.last,
           Self.offset(of: incoming, in: lines, lastMayGrow: false) != nil { return }
        // The largest suffix of what we have that is a prefix of what arrived.
        for k in stride(from: min(lines.count, incoming.count), through: 1, by: -1)
        where Self.matches(lines.suffix(k), incoming.prefix(k), lastMayGrow: k > 1) {
            lines.replaceSubrange((lines.count - k)..., with: incoming)
            return
        }
        // No overlap at all: the harness window moved past everything we
        // had. Lines were produced that nobody will ever see. Say so.
        lostBefore = true
        lines.append(contentsOf: incoming)
    }

    /// Where all of `part` first appears in `whole`.
    private static func offset(of part: [String], in whole: [String], lastMayGrow: Bool) -> Int? {
        guard part.count <= whole.count else { return nil }
        // One unfinished line is too little to go by except at the front.
        let last = lastMayGrow && part.count == 1 ? 0 : whole.count - part.count
        return (0...last).first {
            matches(part[...], whole[$0..<($0 + part.count)], lastMayGrow: lastMayGrow)
        }
    }

    /// Line for line; `lastMayGrow`: the newer last line may continue the
    /// older one.
    private static func matches(_ older: ArraySlice<String>, _ newer: ArraySlice<String>,
                                lastMayGrow: Bool) -> Bool {
        guard lastMayGrow, let old = older.last, let new = newer.last, !old.isEmpty else {
            return older.elementsEqual(newer)
        }
        return older.dropLast().elementsEqual(newer.dropLast()) && new.hasPrefix(old)
    }

    static func split(_ text: String) -> [String] {
        stripANSI(text).split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
    }

    /// Terminal escape sequences and carriage returns removed, on unicode
    /// **scalars**. Doing it on `Character` merges `\r\n` into one grapheme
    /// and eats a line boundary.
    ///
    /// The sequences are ECMA-48's: `ESC [` to its final byte, a string
    /// (`ESC ]`, `P`, `X`, `^`, `_`) to its terminator, and otherwise any
    /// intermediate bytes and one final byte (`ESC ( B`, which `tput sgr0`
    /// writes after every styled word).
    static func stripANSI(_ text: String) -> String {
        var out = String.UnicodeScalarView()
        let scalars = Array(text.unicodeScalars)
        var i = 0
        func skip(_ range: ClosedRange<UInt32>) {
            while i < scalars.count, range.contains(scalars[i].value) { i += 1 }
        }
        func skipOne(_ range: ClosedRange<UInt32>) {
            if i < scalars.count, range.contains(scalars[i].value) { i += 1 }
        }
        while i < scalars.count {
            let s = scalars[i]
            i += 1
            // A bare carriage return is a terminal redraw, not a line.
            if s == "\r" { continue }
            guard s == "\u{1B}" else {
                out.append(s)
                continue
            }
            guard i < scalars.count else { break }
            switch scalars[i] {
            case "[":
                i += 1
                skip(0x20...0x3F)
                skipOne(0x40...0x7E)
            case "]", "P", "X", "^", "_":
                let isOSC = scalars[i] == "]"
                i += 1
                while i < scalars.count, scalars[i] != "\u{1B}" {
                    i += 1
                    if isOSC, scalars[i - 1] == "\u{07}" { break }
                }
                // ESC \ ends it. Any other ESC cuts it short and starts the
                // next sequence.
                if i + 1 < scalars.count, scalars[i] == "\u{1B}", scalars[i + 1] == "\\" { i += 2 }
            default:
                skip(0x20...0x2F)
                skipOne(0x30...0x7E)
            }
        }
        return String(out)
    }
}

// MARK: - AgentRun's event surface

extension AgentRun {

    /// This run's output as typed, cursor-ordered events.
    ///
    /// The transport cannot push, so the SDK still polls — but the SDK is the
    /// only thing that does, and a consumer writes `for await`. The sequence
    /// finishes when the run does.
    ///
    /// Pass `classifier:` (from `CuaSpacesTranscript`, or your own) to get
    /// richer kinds; every event it produces says `isInferred == true`.
    /// Without one, you get `.text`, `.stateChanged` and `.finished`, all of
    /// which the harness actually published.
    public func events(since cursor: OutputCursor = .beginning,
                       pollingEvery interval: Duration = .seconds(1),
                       tail: Int = 400,
                       classifier: AgentTranscriptClassifying? = nil) -> AsyncStream<AgentEvent> {
        AsyncStream { continuation in
            let task = Task {
                var lastState: AgentState?
                // The next position to publish, once the first answer says
                // where the transcript starts and ends, and the line before
                // it as published.
                var next: Int?
                var published: String?
                while !Task.isCancelled {
                    guard let snapshot = try? await status(tail: tail) else {
                        try? await Task.sleep(for: interval)
                        continue
                    }
                    let window = await space.connection.ingest(snapshot.outputTail, for: id)
                    // ".live" means nothing already in the window replays.
                    var from = max(next ?? min(cursor.line, window.endIndex), window.startIndex)
                    // A line published while it was still being written comes
                    // again, whole, at the position it had.
                    if let published, from > window.startIndex, window[from - 1] != published { from -= 1 }
                    let turn = await space.connection.currentTurn(of: id)
                    for index in from..<max(from, window.endIndex) {
                        let line = window[index]
                        guard !line.isEmpty else { continue }
                        let guessed = classifier?.classify(line: line, in: id)
                        continuation.yield(AgentEvent(
                            run: id, cursor: OutputCursor(line: index), turn: turn,
                            kind: guessed ?? .text(line), isInferred: guessed != nil))
                    }
                    next = window.endIndex
                    published = window.lines.last
                    if snapshot.state != lastState {
                        lastState = snapshot.state
                        continuation.yield(AgentEvent(
                            run: id, cursor: OutputCursor(line: window.endIndex),
                            turn: await space.connection.currentTurn(of: id),
                            kind: .stateChanged(snapshot.state, reason: snapshot.reason),
                            isInferred: false))
                    }
                    if snapshot.state.hasEnded {
                        continuation.yield(AgentEvent(
                            run: id, cursor: OutputCursor(line: window.endIndex),
                            turn: nil, kind: .finished(exitCode: snapshot.exitCode),
                            isInferred: false))
                        break
                    }
                    try? await Task.sleep(for: interval)
                }
                continuation.finish()
            }
            continuation.onTermination = { _ in task.cancel() }
        }
    }

    /// One page of history, oldest first.
    ///
    /// `page.truncatedBefore` is `true` when the harness's window has already
    /// dropped everything earlier. The harness publishes a fixed tail, so this
    /// is a real and frequent condition, not a theoretical one.
    public func output(from cursor: OutputCursor = .beginning,
                       limit: Int = 4_000,
                       tail: Int = 4_000) async throws -> OutputPage {
        let snapshot = try await status(tail: tail)
        let window = await space.connection.ingest(snapshot.outputTail, for: id)

        let start = min(max(cursor.line, window.startIndex), window.endIndex)
        let end = start + min(max(limit, 0), window.endIndex - start)
        let turn = await space.connection.currentTurn(of: id)
        let events = (start..<end).compactMap { index -> AgentEvent? in
            let line = window[index]
            guard !line.isEmpty else { return nil }
            return AgentEvent(run: id, cursor: OutputCursor(line: index), turn: turn,
                              kind: .text(line), isInferred: false)
        }
        return OutputPage(events: events,
                          next: OutputCursor(line: end),
                          truncatedBefore: window.lostBefore && start == window.startIndex,
                          reachedEnd: end == window.endIndex)
    }

    /// The thread, as turns.
    public func turns() async throws -> [Turn] {
        await space.connection.turns(of: id)
    }

    /// Whether a human decision at an approval seam can actually stop this
    /// agent.
    ///
    /// **It cannot**, in any shipping backend: `agent_start` runs
    /// auto-approved and the Space *is* the sandbox. Published as a constant so
    /// a product renders "not enforced in this build" from the SDK rather than
    /// hard-coding the claim, and so the day it flips every card starts telling
    /// the truth without an app release.
    public static let approvalsAreEnforced = false

    /// Present so call sites exist before the primitive does. Throws while
    /// `approvalsAreEnforced` is `false`.
    public func approve(_ decision: ApprovalDecision) async throws {
        guard AgentRun.approvalsAreEnforced else {
            throw SpacesError.notImplementedYet(
                "approvals are not enforced by any shipping Spaces backend; "
                + "AgentRun.approvalsAreEnforced is false")
        }
    }
}
