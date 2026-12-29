import Combine
import Foundation

/// A **routine**: a recurring task one Bot runs on a schedule.
///
/// A routine belongs to exactly one Bot, because a Bot is a persistent coworker
/// with one long-lived thread; a routine firing is that Bot being given another
/// turn, not a new conversation. The same model as
/// `@trycua/cua/spaces/routines` and `cua_spaces::routines`, and the same
/// saved JSON.
public struct Routine: Identifiable, Codable, Hashable, Sendable {
    public var id: String = UUID().uuidString
    /// The Bot that runs it. Routines never span Bots; a group chat does that.
    public var botID: String
    /// What the user calls it in the list.
    public var title: String
    /// The text handed to the Bot when the routine fires. This is the whole
    /// behaviour: a routine is a saved prompt plus a clock.
    public var prompt: String
    public var schedule: RoutineSchedule
    public var isEnabled: Bool = true
    public var createdAt: Date = Date()
    /// Seconds the runner gets to start the Bot's turn; nil or 0 is the
    /// store's `fireTimeout`.
    public var timeoutSeconds: Int? = nil

    // MARK: Firing history, persisted so a restart does not re-fire the past.

    /// When the scheduler last actually started a run for this routine.
    public var lastFiredAt: Date? = nil
    /// Names the last firing: unique, and saved before the runner is called.
    /// A runner can use it to recognise a firing it already has.
    public var lastClaimID: String? = nil
    /// The agent run the last firing produced, so the UI can point at it.
    public var lastRunID: String? = nil
    /// The scheduler's own words about the last firing: starting, started,
    /// refused, failed.
    public var lastOutcome: String? = nil

    public init(id: String = UUID().uuidString, botID: String, title: String, prompt: String,
                schedule: RoutineSchedule, isEnabled: Bool = true, createdAt: Date = Date(),
                timeoutSeconds: Int? = nil) {
        self.id = id
        self.botID = botID
        self.title = title
        self.prompt = prompt
        self.schedule = schedule
        self.isEnabled = isEnabled
        self.createdAt = createdAt
        self.timeoutSeconds = timeoutSeconds
    }

    /// Every key of a saved routine this version reads and writes.
    enum CodingKeys: String, CodingKey, CaseIterable {
        case id, botID, title, prompt, schedule, isEnabled, createdAt, timeoutSeconds
        case lastFiredAt, lastClaimID, lastRunID, lastOutcome
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        botID = try c.decode(String.self, forKey: .botID)
        title = try c.decode(String.self, forKey: .title)
        prompt = try c.decode(String.self, forKey: .prompt)
        schedule = try c.decode(RoutineSchedule.self, forKey: .schedule)
        isEnabled = try c.decodeIfPresent(Bool.self, forKey: .isEnabled) ?? true
        createdAt = try c.decode(Date.self, forKey: .createdAt)
        timeoutSeconds = try c.decodeIfPresent(Int.self, forKey: .timeoutSeconds)
        lastFiredAt = try c.decodeIfPresent(Date.self, forKey: .lastFiredAt)
        lastClaimID = try c.decodeIfPresent(String.self, forKey: .lastClaimID)
        lastRunID = try c.decodeIfPresent(String.self, forKey: .lastRunID)
        lastOutcome = try c.decodeIfPresent(String.self, forKey: .lastOutcome)
    }

    /// Marks a routine-originated turn in the transcript.
    public static let prefix = "[routine]"

    /// The text a runner hands the Bot: `[routine] <title>: <prompt>`.
    public var turnText: String { "\(Self.prefix) \(title): \(prompt)" }

    /// When this routine should next fire, given when it last did.
    ///
    /// `reference` is deliberately a parameter rather than `Date()`: the whole
    /// scheduler is testable only if "now" can be supplied.
    public func nextFireDate(after reference: Date, calendar: Calendar = .current) -> Date? {
        guard isEnabled else { return nil }
        return schedule.nextFireDate(after: max(reference, lastFiredAt ?? .distantPast),
                                     calendar: calendar)
    }

    /// Whether the scheduler should fire this routine at `now`.
    ///
    /// The comparison is against the *last firing*, not against the tick, so a
    /// scheduler that was asleep (app closed, machine suspended) fires once on
    /// waking rather than once per missed interval.
    public func isDue(at now: Date, calendar: Calendar = .current) -> Bool {
        guard isEnabled else { return false }
        guard let last = lastFiredAt else {
            // Never fired: due once its first slot after creation has passed.
            guard let first = schedule.nextFireDate(after: createdAt, calendar: calendar)
            else { return false }
            return first <= now
        }
        guard let next = schedule.nextFireDate(after: last, calendar: calendar) else { return false }
        return next <= now
    }
}

/// The three recurrence shapes. Not a cron string: these cover every routine
/// a person asks for, and `everyMinutes` makes a routine demonstrable inside a
/// test run.
public enum RoutineSchedule: Codable, Hashable, Sendable {
    case everyMinutes(Int)
    case dailyAt(hour: Int, minute: Int)
    case weeklyOn(weekday: Int, hour: Int, minute: Int)   // weekday: 1 = Sunday

    public func nextFireDate(after reference: Date, calendar: Calendar = .current) -> Date? {
        switch self {
        case .everyMinutes(let m):
            guard m > 0 else { return nil }
            return reference.addingTimeInterval(TimeInterval(m) * 60)

        case .dailyAt(let h, let min):
            var c = DateComponents()
            c.hour = h
            c.minute = min
            c.second = 0
            return calendar.nextDate(after: reference, matching: c,
                                     matchingPolicy: .nextTime)

        case .weeklyOn(let wd, let h, let min):
            var c = DateComponents()
            c.weekday = wd
            c.hour = h
            c.minute = min
            c.second = 0
            return calendar.nextDate(after: reference, matching: c,
                                     matchingPolicy: .nextTime)
        }
    }

    /// The one-line description shown under a routine's title.
    public var label: String {
        switch self {
        case .everyMinutes(let m):
            if m == 1 { return "Every minute" }
            if m % 60 == 0 {
                let h = m / 60
                return h == 1 ? "Every hour" : "Every \(h) hours"
            }
            return "Every \(m) minutes"
        case .dailyAt(let h, let m):
            return "Every day at \(Self.clock(h, m))"
        case .weeklyOn(let wd, let h, let m):
            return "Every \(Self.weekdayName(wd)) at \(Self.clock(h, m))"
        }
    }

    public static func clock(_ hour: Int, _ minute: Int) -> String {
        let suffix = hour < 12 ? "AM" : "PM"
        var h = hour % 12
        if h == 0 { h = 12 }
        return String(format: "%d:%02d %@", h, minute, suffix)
    }

    public static func weekdayName(_ weekday: Int) -> String {
        let names = ["Sunday", "Monday", "Tuesday", "Wednesday",
                     "Thursday", "Friday", "Saturday"]
        let i = (weekday - 1) % 7
        return names[i < 0 ? 0 : i]
    }

    // MARK: Codable
    //
    // A flat tagged object (`{"kind": "dailyAt", "hour": 8, "minute": 0}`),
    // not the synthesised nested form: the file is read back by later builds
    // and by the TypeScript and Rust SDKs.

    private enum CodingKeys: String, CodingKey { case kind, minutes, hour, minute, weekday }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .everyMinutes(let m):
            try c.encode("everyMinutes", forKey: .kind)
            try c.encode(m, forKey: .minutes)
        case .dailyAt(let h, let min):
            try c.encode("dailyAt", forKey: .kind)
            try c.encode(h, forKey: .hour)
            try c.encode(min, forKey: .minute)
        case .weeklyOn(let wd, let h, let min):
            try c.encode("weeklyOn", forKey: .kind)
            try c.encode(wd, forKey: .weekday)
            try c.encode(h, forKey: .hour)
            try c.encode(min, forKey: .minute)
        }
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        switch try c.decode(String.self, forKey: .kind) {
        case "everyMinutes":
            self = .everyMinutes(try c.decode(Int.self, forKey: .minutes))
        case "dailyAt":
            self = .dailyAt(hour: try c.decode(Int.self, forKey: .hour),
                            minute: try c.decode(Int.self, forKey: .minute))
        case "weeklyOn":
            self = .weeklyOn(weekday: try c.decode(Int.self, forKey: .weekday),
                             hour: try c.decode(Int.self, forKey: .hour),
                             minute: try c.decode(Int.self, forKey: .minute))
        case let other:
            throw DecodingError.dataCorruptedError(
                forKey: .kind, in: c, debugDescription: "unknown schedule kind: \(other)")
        }
    }
}

/// What happened when the scheduler fired a routine.
///
/// A refusal is its own case, not a failure: a Bot mid-turn refusing another
/// turn is correct behaviour, and a routine that quietly swallowed it would
/// leave the user believing work happened.
public enum RoutineFiring: Equatable, Sendable {
    case started(runID: String)
    case refused(reason: String)
    case failed(reason: String)

    public var summary: String {
        switch self {
        case .started(let r):  return "started run \(r)"
        case .refused(let r):  return "refused: \(r)"
        case .failed(let r):   return "failed: \(r)"
        }
    }

    public var runID: String? { if case .started(let r) = self { return r }; return nil }
}

/// The seam between the scheduler and whatever actually runs a Bot.
///
/// The scheduler is pure clock logic and has no idea what a Space is; an
/// app's live runner turns a firing into a real agent turn.
///
/// The task `fire` runs in is cancelled when the routine's time limit passes.
/// A runner that ignores that keeps running, and its routine does not fire
/// again until it ends.
@MainActor
public protocol RoutineRunner: AnyObject {
    func fire(_ routine: Routine) async -> RoutineFiring
}

/// A change to the routines that did not happen.
public enum RoutineStoreError: Error, LocalizedError, Equatable, Sendable {
    /// The saved list exists but cannot be read. It was left as it is.
    case unreadable(reason: String)
    /// The list could not be written. The change was not made.
    case save(reason: String)

    public var errorDescription: String? {
        switch self {
        case .unreadable(let r):
            return "the saved routines could not be read and were left as they are (\(r))"
        case .save(let r):
            return "could not save the routines (\(r))"
        }
    }
}

/// The saved list, read entry by entry.
///
/// It works on the source text, so what this version does not know is written
/// back unchanged: whole entries it cannot read, other fields of the ones it
/// can, and integers no Swift type holds.
struct SavedRoutines {
    struct Entry {
        /// The routine read from it; nil when it was not read.
        var id: String?
        var raw: String
    }

    private(set) var entries: [Entry] = []

    /// Fails when `text` is not a JSON array.
    static func read(_ text: String) throws -> (saved: SavedRoutines, routines: [Routine]) {
        var saved = SavedRoutines()
        var routines: [Routine] = []
        if text.allSatisfy(\.isWhitespace) { return (saved, routines) }
        guard try JSONSerialization.jsonObject(with: Data(text.utf8)) is [Any] else {
            throw CocoaError(.propertyListReadCorrupt,
                             userInfo: [NSLocalizedDescriptionKey: "expected a JSON array"])
        }
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .custom(decodeDate)
        for raw in pieces(text) {
            // A second entry with the same id cannot be addressed, so it is only kept.
            if let r = try? decoder.decode(Routine.self, from: Data(raw.utf8)),
               !routines.contains(where: { $0.id == r.id }) {
                routines.append(r)
                saved.entries.append(Entry(id: r.id, raw: raw))
            } else {
                saved.entries.append(Entry(id: nil, raw: raw))
            }
        }
        return (saved, routines)
    }

    /// The entries in their order with the values in `routines`, then the new ones.
    func updated(with routines: [Routine]) throws -> SavedRoutines {
        var next = SavedRoutines()
        for e in entries {
            guard let id = e.id else { next.entries.append(e); continue }
            guard let r = routines.first(where: { $0.id == id }) else { continue }
            next.entries.append(Entry(id: id, raw: try Self.render(r, over: e.raw)))
        }
        let old = Set(entries.compactMap(\.id))
        for r in routines where !old.contains(r.id) {
            next.entries.append(Entry(id: r.id, raw: try Self.render(r, over: "{}")))
        }
        return next
    }

    var text: String {
        entries.isEmpty ? "[]" : "[\n  \(entries.map(\.raw).joined(separator: ",\n  "))\n]"
    }

    /// `routine` as saved, over the entry it was read from, whose other fields stay.
    private static func render(_ routine: Routine, over raw: String) throws -> String {
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        encoder.outputFormatting = [.sortedKeys, .withoutEscapingSlashes]
        var fields = members(raw)
        let oldSchedule = fields[Routine.CodingKeys.schedule.rawValue].map(members)
        for k in Routine.CodingKeys.allCases { fields[k.rawValue] = nil }
        let new = members(String(decoding: try encoder.encode(routine), as: UTF8.self))
        fields.merge(new) { $1 }
        let key = Routine.CodingKeys.schedule.rawValue
        if let oldSchedule, let schedule = new[key].map(members), oldSchedule["kind"] == schedule["kind"] {
            fields[key] = "{\(try lines(oldSchedule.merging(schedule) { $1 }).joined(separator: ", "))}"
        }
        return "{\n    \(try lines(fields).joined(separator: ",\n    "))\n  }"
    }

    private static func lines(_ members: [String: String]) throws -> [String] {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .withoutEscapingSlashes
        return try members.sorted { $0.key < $1.key }.map {
            "\(String(decoding: try encoder.encode($0.key), as: UTF8.self)): \($0.value)"
        }
    }

    /// The source text of each item of a JSON array, or each `"key": value` of
    /// an object. `json` must already have parsed.
    private static func pieces(_ json: String) -> [String] {
        let bytes = Array(json.utf8)
        var out: [String] = []
        var depth = 0, start = 0, i = 0
        var inString = false
        func add(_ end: Int) {
            let piece = String(decoding: bytes[start..<end], as: UTF8.self)
                .trimmingCharacters(in: .whitespacesAndNewlines)
            if !piece.isEmpty { out.append(piece) }
        }
        while i < bytes.count {
            let c = bytes[i]
            if inString {
                if c == UInt8(ascii: "\\") { i += 1 } else if c == UInt8(ascii: "\"") { inString = false }
            } else {
                switch c {
                case UInt8(ascii: "\""):
                    inString = true
                case UInt8(ascii: "["), UInt8(ascii: "{"):
                    depth += 1
                    if depth == 1 { start = i + 1 }
                case UInt8(ascii: "]"), UInt8(ascii: "}"):
                    depth -= 1
                    if depth == 0 { add(i) }
                case UInt8(ascii: ",") where depth == 1:
                    add(i)
                    start = i + 1
                default:
                    break
                }
            }
            i += 1
        }
        return out
    }

    /// An object's members: key to the source text of its value.
    private static func members(_ json: String) -> [String: String] {
        var out: [String: String] = [:]
        for piece in pieces(json) {
            let bytes = Array(piece.utf8)
            var end = 1
            while end < bytes.count, bytes[end] != UInt8(ascii: "\"") {
                end += bytes[end] == UInt8(ascii: "\\") ? 2 : 1
            }
            guard end < bytes.count, let colon = bytes[end...].firstIndex(of: UInt8(ascii: ":")),
                  let key = try? JSONDecoder().decode(String.self, from: Data(bytes[...end]))
            else { continue }
            out[key] = String(decoding: bytes[(colon + 1)...], as: UTF8.self)
                .trimmingCharacters(in: .whitespacesAndNewlines)
        }
        return out
    }

    /// ISO 8601, with or without fractional seconds (the TypeScript SDK's
    /// `toISOString` writes them; this one and the Rust SDK do not).
    @Sendable static func decodeDate(_ decoder: Decoder) throws -> Date {
        let s = try decoder.singleValueContainer().decode(String.self)
        let plain = ISO8601DateFormatter()
        if let d = plain.date(from: s) { return d }
        let frac = ISO8601DateFormatter()
        frac.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let d = frac.date(from: s) { return d }
        throw DecodingError.dataCorrupted(.init(codingPath: decoder.codingPath,
                                                debugDescription: "not an ISO 8601 date: \(s)"))
    }
}

/// The file the list lives in.
enum RoutineFile {
    /// Its text; nil only when there is no file.
    static func read(_ url: URL) throws -> String? {
        let data: Data
        do {
            data = try Data(contentsOf: url)
        } catch CocoaError.fileReadNoSuchFile {
            return nil
        }
        // Checked: a replacement character would be saved over the original bytes.
        guard let text = String(data: data, encoding: .utf8) else {
            throw CocoaError(.fileReadInapplicableStringEncoding)
        }
        return text
    }

    /// Writes a temporary file beside it, syncs it, and renames it into place,
    /// so a crash leaves the old list or the new one. The file is readable by
    /// its owner only (0600), as is a directory made for it (0700); an
    /// existing directory keeps its mode.
    static func write(_ text: String, to url: URL) throws {
        let dir = url.deletingLastPathComponent()
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true,
                                                attributes: [.posixPermissions: 0o700])
        let tmp = dir.appendingPathComponent(".\(url.lastPathComponent).\(UUID().uuidString).tmp")
        let fd = open(tmp.path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard fd >= 0 else { throw posixError() }
        do {
            let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
            try file.write(contentsOf: Data(text.utf8))
            try sync(fd)
            try file.close()
            guard rename(tmp.path, url.path) == 0 else { throw posixError() }
        } catch {
            unlink(tmp.path)
            throw error
        }
        // The rename must outlive a power cut too: a lost claim fires twice.
        // Some file systems cannot sync a directory; the list is saved.
        let dirFD = open(dir.path, O_RDONLY | O_CLOEXEC)
        if dirFD >= 0 {
            try? sync(dirFD)
            close(dirFD)
        }
    }

    private static func sync(_ fd: Int32) throws {
        // F_FULLFSYNC reaches the disk itself; not every file system has it.
        if fcntl(fd, F_FULLFSYNC) != 0, fsync(fd) != 0 { throw posixError() }
    }

    private static func posixError() -> POSIXError {
        POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
    }
}

/// Routines: storage, editing, and the clock that fires them.
///
/// Three things are kept deliberately separate:
///
/// 1. **Persistence**: a routine that does not survive an app restart is a
///    timer, not a routine, so the list is written to disk on every mutation.
/// 2. **The clock**: `tick(now:)` takes the instant to evaluate against. The
///    background loop is a thin wrapper over it, which is what makes the
///    scheduler testable without sleeping.
/// 3. **The firing**: delegated to a `RoutineRunner`, so the store itself has
///    no idea what a Space is. The slot is saved as used before the runner is
///    called, so a crash part-way never fires a routine twice.
///
/// The file may hold entries this version cannot read (a newer SDK wrote
/// them). They are not listed and never fire, but every save writes them back
/// unchanged. A file that cannot be read at all is never written over: every
/// change throws `RoutineStoreError.unreadable` until it is repaired.
@MainActor
public final class RoutineStore: ObservableObject {

    @Published public private(set) var routines: [Routine] = []
    /// The last thing the scheduler did, newest first. Shown in the panel so a
    /// firing, including a refused one, is visible rather than silent.
    @Published public private(set) var log: [FiringRecord] = []

    public struct FiringRecord: Identifiable, Equatable, Sendable {
        public let id = UUID()
        public var routineID: String
        public var title: String
        public var at: Date
        public var firing: RoutineFiring

        public init(routineID: String, title: String, at: Date, firing: RoutineFiring) {
            self.routineID = routineID
            self.title = title
            self.at = at
            self.firing = firing
        }
    }

    /// How long a runner gets to start a Bot's turn, for routines without
    /// their own `timeoutSeconds`.
    public var fireTimeout: Duration = .seconds(120)

    /// Where the list lives. Tests get their own file.
    public let fileURL: URL
    /// The file as this store last read or wrote it.
    private var saved = SavedRoutines()
    private var savedText: String?
    /// Routines whose runner has not returned yet, timed out or not.
    private var inFlight: Set<String> = []
    private var isTicking = false
    /// Held strongly: the runner owns the app's Bot store, so there is no
    /// cycle, and a deallocated runner would turn every firing into a silent
    /// no-op.
    private var runner: RoutineRunner?
    private var tickTask: Task<Void, Never>?

    public init(fileURL: URL, runner: RoutineRunner? = nil) {
        self.fileURL = fileURL
        self.runner = runner
        load()
    }

    deinit { tickTask?.cancel() }

    public func attach(runner: RoutineRunner) { self.runner = runner }

    // MARK: - Persistence

    /// Read the list back. When it cannot be read, `routines` stays as it was,
    /// the log says why, and every change throws until it can be.
    public func load() {
        do {
            if let text = try readFile() {
                try adopt(text)
            } else {
                routines = []
                saved = SavedRoutines()
                savedText = nil
            }
        } catch {
            note(error.localizedDescription)
        }
    }

    private func readFile() throws -> String? {
        do { return try RoutineFile.read(fileURL) } catch {
            throw RoutineStoreError.unreadable(reason: "\(error)")
        }
    }

    private func adopt(_ text: String) throws {
        do { (saved, routines) = try SavedRoutines.read(text) } catch {
            throw RoutineStoreError.unreadable(reason: "\(error)")
        }
        savedText = text
        let kept = saved.entries.filter { $0.id == nil }.count
        if kept > 0 {
            note("\(kept) saved \(kept == 1 ? "entry" : "entries") this version cannot read "
                 + "will not run (kept in the file)")
        }
    }

    /// Applies `change` to the list as it is saved now, then writes it.
    /// Another process's changes are read first. `change` returns nil for
    /// "nothing to do"; on a throw nothing changed, here or on disk.
    @discardableResult
    private func commit<T>(_ change: (inout [Routine]) -> T?) throws -> T? {
        // A file that has gone missing is written again from memory.
        if let text = try readFile(), text != savedText { try adopt(text) }
        var next = routines
        guard let out = change(&next) else { return nil }
        do {
            let updated = try saved.updated(with: next)
            let text = updated.text
            try RoutineFile.write(text, to: fileURL)
            (saved, savedText, routines) = (updated, text, next)
        } catch {
            throw RoutineStoreError.save(reason: "\(error)")
        }
        return out
    }

    /// Writes the list. Every method that changes it already does.
    public func save() throws {
        try commit { _ in () }
    }

    // MARK: - CRUD

    public func routines(for botID: String) -> [Routine] {
        routines.filter { $0.botID == botID }
            .sorted { $0.createdAt < $1.createdAt }
    }

    public func routine(_ id: String) -> Routine? { routines.first { $0.id == id } }

    /// Adds a routine. On a throw it was neither saved nor added.
    @discardableResult
    public func create(botID: String, title: String, prompt: String,
                       schedule: RoutineSchedule, enabled: Bool = true,
                       timeoutSeconds: Int? = nil, now: Date = Date()) throws -> Routine {
        // Whole seconds: the saved form has no fractional part, so a reloaded
        // routine compares equal to the one in memory.
        let r = Routine(botID: botID, title: title, prompt: prompt,
                        schedule: schedule, isEnabled: enabled, createdAt: Self.wholeSeconds(now),
                        timeoutSeconds: timeoutSeconds)
        try commit { $0.append(r) }
        return r
    }

    /// Replaces the routine with the same id. Its firing history only moves
    /// forward, so saving a copy taken before a firing does not fire it again.
    public func update(_ routine: Routine) throws {
        try commit { all -> Void? in
            guard let i = all.firstIndex(where: { $0.id == routine.id }) else { return nil }
            var next = routine
            if let last = all[i].lastFiredAt, last >= next.lastFiredAt ?? .distantPast {
                next.lastFiredAt = last
                next.lastClaimID = all[i].lastClaimID
                next.lastRunID = all[i].lastRunID
                next.lastOutcome = all[i].lastOutcome
            }
            all[i] = next
            return ()
        }
    }

    public func delete(_ id: String) throws {
        try commit { all -> Void? in
            guard let i = all.firstIndex(where: { $0.id == id }) else { return nil }
            all.remove(at: i)
            return ()
        }
    }

    /// Enable or disable without deleting. A disabled routine keeps its firing
    /// history, so re-enabling does not make it look brand new.
    public func setEnabled(_ enabled: Bool, for id: String) throws {
        try commit { all -> Void? in
            guard let i = all.firstIndex(where: { $0.id == id }) else { return nil }
            all[i].isEnabled = enabled
            return ()
        }
    }

    // MARK: - The clock

    /// Every routine that should fire at `now`.
    public func due(at now: Date, calendar: Calendar = .current) -> [Routine] {
        routines.filter { $0.isDue(at: now, calendar: calendar) }
    }

    /// Evaluate the clock once and fire whatever is due. Returns what it
    /// fired. Bots are served side by side, and one Bot's routines in turn.
    @discardableResult
    public func tick(now: Date = Date(), calendar: Calendar = .current) async -> [FiringRecord] {
        await fireDue(now: now, calendar: calendar) { true }
    }

    private func fireDue(now: Date, calendar: Calendar,
                         while wanted: @escaping @MainActor () -> Bool) async -> [FiringRecord] {
        let bots = Dictionary(grouping: due(at: now, calendar: calendar), by: \.botID).values.map { routines in
            Task { () -> [FiringRecord] in
                var fired: [FiringRecord] = []
                for r in routines where wanted() {
                    // As it is saved now: it may have been edited, deleted or
                    // fired while it waited.
                    let record = await run(r, now: now) { saved in
                        saved.isDue(at: now, calendar: calendar) ? saved : nil
                    }
                    if let record { fired.append(record) }
                }
                return fired
            }
        }
        var fired: [FiringRecord] = []
        for bot in bots { fired += await bot.value }
        return fired
    }

    /// Fire one routine immediately, whatever the clock says: the panel's
    /// "Run now" action.
    @discardableResult
    public func fire(_ routine: Routine, now: Date = Date()) async -> FiringRecord {
        if let record = await run(routine, now: now, pick: { _ in routine }) { return record }
        return record(routine, at: now, .failed(reason: "there is no such routine"))
    }

    /// One firing: saves the claim, then calls the runner, then saves the
    /// outcome. `pick` gives the routine to fire from its saved form, or nil
    /// for none.
    private func run(_ routine: Routine, now: Date,
                     pick: (Routine) -> Routine?) async -> FiringRecord? {
        let refusal: RoutineFiring? = inFlight.contains(routine.id)
            ? .refused(reason: "its previous firing has not finished starting") : nil
        let claimed: Routine?
        do {
            claimed = try commit { all in
                guard let i = all.firstIndex(where: { $0.id == routine.id }),
                      var fired = pick(all[i]) else { return nil }
                // The slot is used even on a refusal; otherwise the routine is
                // due forever and hammers a busy Bot once per tick.
                all[i].lastFiredAt = Self.wholeSeconds(now)
                all[i].lastOutcome = refusal?.summary ?? "starting"
                if refusal == nil { all[i].lastClaimID = UUID().uuidString }
                fired.lastFiredAt = all[i].lastFiredAt
                fired.lastOutcome = all[i].lastOutcome
                fired.lastClaimID = all[i].lastClaimID
                return fired
            }
        } catch {
            return record(routine, at: now, .failed(reason: "not started: \(error.localizedDescription)"))
        }
        guard let claimed else { return nil }
        if let refusal { return record(claimed, at: now, refusal) }
        return record(claimed, at: now, await start(claimed, now: now))
    }

    /// Calls the runner and saves what came of it, waiting no longer than the
    /// routine's time limit.
    private func start(_ claimed: Routine, now: Date) async -> RoutineFiring {
        guard let runner else {
            let firing = RoutineFiring.failed(reason: "no runner attached: not connected to a Space")
            settle(claimed, firing)
            return firing
        }
        // A sleep past this overflows; no firing takes 24 days to start.
        let own = claimed.timeoutSeconds.flatMap { $0 > 0 ? Duration.seconds(min($0, 2_147_483)) : nil }
        let limit = own ?? fireTimeout
        let first = FirstFiring()
        inFlight.insert(claimed.id)
        let work = Task {
            let firing = await runner.fire(claimed)
            inFlight.remove(claimed.id)
            // Too late for the caller, but the Bot did get its turn.
            if !first.offer(firing), case .started = firing {
                settle(claimed, firing)
                record(claimed, at: now, firing)
            }
        }
        let timer = Task {
            guard (try? await Task.sleep(for: limit)) != nil else { return }
            _ = first.offer(.failed(reason: "timed out after \(limit)"))
        }
        let firing = await first.value()
        timer.cancel()
        settle(claimed, firing)
        // Finished work ignores this.
        work.cancel()
        return firing
    }

    /// Saves the outcome of the firing `claimed` names, unless a newer one has
    /// replaced it.
    private func settle(_ claimed: Routine, _ firing: RoutineFiring) {
        do {
            try commit { all -> Void? in
                guard let i = all.firstIndex(where: {
                    $0.id == claimed.id && $0.lastClaimID == claimed.lastClaimID
                }) else { return nil }
                all[i].lastRunID = firing.runID ?? all[i].lastRunID
                all[i].lastOutcome = firing.summary
                return ()
            }
        } catch {
            note("the outcome of \"\(claimed.title)\" was not saved: \(error.localizedDescription)")
        }
    }

    @discardableResult
    private func record(_ routine: Routine, at now: Date, _ firing: RoutineFiring) -> FiringRecord {
        let record = FiringRecord(routineID: routine.id, title: routine.title,
                                  at: Self.wholeSeconds(now), firing: firing)
        push(record)
        return record
    }

    /// The background loop. One loop for every routine, not one timer each;
    /// starting again ends the loop that was running.
    public func startScheduler(every interval: Duration = .seconds(15)) {
        startScheduler(every: interval) { Date() }
    }

    func startScheduler(every interval: Duration, clock: @escaping @MainActor () -> Date) {
        tickTask?.cancel()
        // The task is the loop's token: once cancelled it never ticks or
        // sleeps again, however long a firing kept it.
        tickTask = Task { [weak self] in
            while !Task.isCancelled {
                guard await self?.schedulerTick(now: clock()) != nil else { return }
                try? await Task.sleep(for: interval)
            }
        }
    }

    /// Ticks never overlap: a loop started during another's last tick waits
    /// for its next turn.
    private func schedulerTick(now: Date) async {
        if isTicking { return }
        isTicking = true
        defer { isTicking = false }
        let loop = tickTask
        _ = await fireDue(now: now, calendar: .current) { loop?.isCancelled == false }
    }

    /// Stops the loop. A firing already under way finishes; no other starts.
    public func stopScheduler() { tickTask?.cancel(); tickTask = nil }

    public var isSchedulerRunning: Bool { tickTask != nil && !(tickTask?.isCancelled ?? true) }

    private static func wholeSeconds(_ d: Date) -> Date {
        Date(timeIntervalSince1970: floor(d.timeIntervalSince1970))
    }

    private func push(_ record: FiringRecord) {
        log.insert(record, at: 0)
        if log.count > 50 { log.removeLast(log.count - 50) }
    }

    private func note(_ text: String) {
        push(FiringRecord(routineID: "", title: "Routines", at: Date(), firing: .failed(reason: text)))
    }
}

/// The first of a runner's answer and its time limit.
@MainActor
private final class FirstFiring {
    private var firing: RoutineFiring?
    private var waiting: CheckedContinuation<RoutineFiring, Never>?

    /// Whether `firing` was the first offer.
    func offer(_ firing: RoutineFiring) -> Bool {
        guard self.firing == nil else { return false }
        self.firing = firing
        waiting?.resume(returning: firing)
        waiting = nil
        return true
    }

    func value() async -> RoutineFiring {
        if let firing { return firing }
        return await withCheckedContinuation { waiting = $0 }
    }
}
