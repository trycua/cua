import Foundation
import Testing
@testable import CuaSpaces

/// The routines JSON the TypeScript and Rust SDKs write, and the group chat
/// bounds, which the three OpenKoalaBots samples share.
@Suite(.serialized) final class RoutinesGroupsTests {

    /// What `@trycua/cua/spaces/routines` writes (fractional seconds) and what
    /// `cua_spaces::routines` writes (whole seconds) both load.
    @MainActor @Test func testRoutinesWrittenByTheOtherSDKsLoad() throws {
        let file = FileManager.default.temporaryDirectory
            .appendingPathComponent("routines-\(UUID().uuidString).json")
        defer { try? FileManager.default.removeItem(at: file) }
        let json = """
        [{"id":"A","botID":"b","title":"T","prompt":"p","schedule":{"kind":"everyMinutes","minutes":5},
          "isEnabled":true,"createdAt":"2026-09-25T09:30:00.123Z"},
         {"id":"B","botID":"b","title":"U","prompt":"q","schedule":{"kind":"weeklyOn","weekday":2,"hour":9,"minute":0},
          "isEnabled":false,"createdAt":"2026-09-25T09:30:00Z","lastFiredAt":"2026-09-25T10:00:00Z",
          "lastRunID":"run-1","lastOutcome":"started run run-1"}]
        """
        try json.write(to: file, atomically: true, encoding: .utf8)
        let store = RoutineStore(fileURL: file)
        XCTAssertEqual(store.routines.map(\.id), ["A", "B"])
        XCTAssertEqual(store.routine("B")?.schedule, .weeklyOn(weekday: 2, hour: 9, minute: 0))
        XCTAssertEqual(store.routine("B")?.lastRunID, "run-1")
        XCTAssertEqual(store.routine("A")?.schedule.label, "Every 5 minutes")
        XCTAssertEqual(store.routine("A")?.turnText, "[routine] T: p")
        XCTAssertTrue(store.log.isEmpty, "\(store.log)")
        // And this SDK writes whole seconds, the portable form.
        try store.setEnabled(true, for: "B")
        let saved = try String(contentsOf: file, encoding: .utf8)
        XCTAssertFalse(saved.contains(".123"))
    }

    // MARK: - What a save must never lose

    /// The list all three SDKs are tested with: two routines (one with fields
    /// of a newer SDK) and one entry whose schedule this version does not know.
    private static let preservation = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()
        .appendingPathComponent("../../../cua/crates/cua-spaces/assets/routines-preservation.json")

    private let dir = FileManager.default.temporaryDirectory
        .appendingPathComponent("cua-routines-\(UUID().uuidString)")
    private var file: URL { dir.appendingPathComponent("routines.json") }
    private let t0 = Date(timeIntervalSince1970: 1_790_000_000)

    init() throws {
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    }

    deinit { try? FileManager.default.removeItem(at: dir) }

    private func saved() throws -> [NSDictionary] { try parsed(Data(contentsOf: file)) }

    private func parsed(_ data: Data) throws -> [NSDictionary] {
        try XCTUnwrap(try JSONSerialization.jsonObject(with: data) as? [NSDictionary])
    }

    private func mode(_ url: URL) throws -> Int? {
        try FileManager.default.attributesOfItem(atPath: url.path)[.posixPermissions] as? Int
    }

    @MainActor private final class Runner: RoutineRunner {
        var fired: [Routine] = []
        var answer: (Routine) async -> RoutineFiring = { .started(runID: "run-\($0.title)") }
        func fire(_ routine: Routine) async -> RoutineFiring {
            fired.append(routine)
            return await answer(routine)
        }
    }

    /// A runner's answer the test gives when it is ready.
    @MainActor private final class Gate {
        private var waiting: CheckedContinuation<Void, Never>?
        func wait() async { await withCheckedContinuation { waiting = $0 } }
        func open() { waiting?.resume(); waiting = nil }
    }

    @MainActor @discardableResult
    private func add(_ store: RoutineStore, _ title: String = "New", bot: String = "inbox") throws -> Routine {
        try store.create(botID: bot, title: title, prompt: "p", schedule: .everyMinutes(1), now: t0)
    }

    @MainActor private func until(_ done: () -> Bool) async throws {
        for _ in 0..<500 where !done() { try await Task.sleep(for: .milliseconds(10)) }
        XCTAssertTrue(done(), "it never happened")
    }

    @MainActor @Test func testEveryChangeKeepsWhatThisVersionDoesNotKnow() async throws {
        let original = try String(contentsOf: Self.preservation, encoding: .utf8)
        try original.write(to: file, atomically: true, encoding: .utf8)
        // The source text, integers past 64 bits included.
        let from = try XCTUnwrap(original.range(of: "{\n    \"id\"", options: .backwards))
        let to = try XCTUnwrap(original.range(of: "}", options: .backwards))
        let unknown = String(original[from.lowerBound..<to.upperBound])
        let before = try parsed(Data(original.utf8))
        let store = RoutineStore(fileURL: file, runner: Runner())
        XCTAssertEqual(store.routines.map(\.title), ["Morning sweep", "Weekly report"])
        XCTAssertTrue(store.log[0].firing.summary.contains("1 saved entry this version cannot read"))

        let added = try add(store)
        XCTAssertEqual(Array(try saved().prefix(3)), before)
        XCTAssertEqual(try saved()[3]["id"] as? String, added.id)
        XCTAssertTrue(try String(contentsOf: file, encoding: .utf8).contains(unknown))

        var sweep = store.routines[0]
        try store.setEnabled(true, for: store.routines[1].id)
        sweep.title = "Sweep"
        sweep.schedule = .dailyAt(hour: 7, minute: 5)
        try store.update(sweep)
        await store.fire(added, now: t0)
        try store.delete(added.id)
        let first = try XCTUnwrap(before[0].mutableCopy() as? NSMutableDictionary)
        first["title"] = "Sweep"
        first["schedule"] = ["kind": "dailyAt", "hour": 7, "minute": 5, "timeZone": "Europe/Rome"] as NSDictionary
        let second = try XCTUnwrap(before[1].mutableCopy() as? NSMutableDictionary)
        second["isEnabled"] = true
        XCTAssertEqual(try saved(), [first, second, before[2]])
        let text = try String(contentsOf: file, encoding: .utf8)
        XCTAssertTrue(text.contains(unknown) && text.contains("9007199254740993"), text)
        // A different kind of schedule leaves nothing of the old one.
        sweep.schedule = .everyMinutes(1)
        try store.update(sweep)
        XCTAssertEqual(try saved()[0]["schedule"] as? NSDictionary, ["kind": "everyMinutes", "minutes": 1])
    }

    @MainActor @Test func testAFileThatCannotBeReadRefusesEveryChangeAndIsLeftAsItIs() throws {
        let original = try Data(contentsOf: Self.preservation)
        let known = try XCTUnwrap(try SavedRoutines.read(String(decoding: original, as: UTF8.self)).routines.first)
        func refuses(_ store: RoutineStore) {
            let changes: [() throws -> Void] = [
                { try self.add(store) }, { try store.update(known) }, { try store.delete(known.id) },
                { try store.setEnabled(false, for: known.id) }, { try store.save() },
            ]
            for change in changes {
                do {
                    try change()
                    XCTFail("the change was made")
                } catch RoutineStoreError.unreadable {
                } catch {
                    XCTFail("\(error)")
                }
            }
        }
        for bytes in [original.dropLast(20), Data(#"{"version":2,"routines":[]}"#.utf8), Data([0x5B, 0x22, 0xFF, 0x22, 0x5D])] {
            try bytes.write(to: file)
            let store = RoutineStore(fileURL: file)
            XCTAssertTrue(store.log[0].firing.summary.contains("could not be read"))
            refuses(store)
            XCTAssertEqual(try Data(contentsOf: file), Data(bytes))
            XCTAssertTrue(store.routines.isEmpty)
            // Repaired: the same store works again.
            try original.write(to: file)
            try add(store)
            XCTAssertEqual(try saved().count, 4)
            // Damaged after it was read: still not written over.
            try bytes.write(to: file)
            refuses(store)
            XCTAssertEqual(try Data(contentsOf: file), Data(bytes))
        }
        // Any read error but "no such file": a directory is in its place.
        refuses(RoutineStore(fileURL: dir))
    }

    @MainActor @Test func testTheFileIsPrivateAndAFailedSaveChangesNothing() throws {
        let deep = dir.appendingPathComponent("new/deep")
        let file = deep.appendingPathComponent("routines.json")
        let store = RoutineStore(fileURL: file)
        XCTAssertTrue(store.routines.isEmpty && store.log.isEmpty)
        let r = try add(store, "Mine")
        XCTAssertEqual(try mode(file), 0o600)
        XCTAssertEqual(try mode(deep), 0o700)
        try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: file.path)
        try store.save()
        XCTAssertEqual(try mode(file), 0o600)
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: deep.path), ["routines.json"])

        let before = try Data(contentsOf: file)
        try FileManager.default.setAttributes([.posixPermissions: 0o500], ofItemAtPath: deep.path)
        for change in [{ try self.add(store) }, { try store.delete(r.id) }, { try store.setEnabled(false, for: r.id) }] as [() throws -> Void] {
            do {
                try change()
                XCTFail("the change was made")
            } catch RoutineStoreError.save {
            }
        }
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: deep.path)
        XCTAssertEqual(store.routines, [r])
        XCTAssertEqual(try Data(contentsOf: file), before)

        // Another process's change is kept.
        try add(RoutineStore(fileURL: file), "Other process")
        try add(store, "Mine too")
        XCTAssertEqual(RoutineStore(fileURL: file).routines.map(\.title), ["Mine", "Other process", "Mine too"])
    }

    // MARK: - One firing per slot

    @MainActor @Test func testTheClaimIsSavedFirstSoACrashNeverFiresTwice() async throws {
        let gate = Gate()
        let runner = Runner()
        runner.answer = { _ in await gate.wait(); return .started(runID: "x") } // the process dies here
        let crashed = RoutineStore(fileURL: file, runner: runner)
        let r = try add(crashed)
        let at = t0.addingTimeInterval(61)
        let tick = Task { await crashed.tick(now: at) }
        try await until { !runner.fired.isEmpty }
        let claim = try XCTUnwrap(runner.fired[0].lastClaimID)
        XCTAssertEqual(try saved()[0]["lastClaimID"] as? String, claim)

        let second = Runner()
        let restarted = RoutineStore(fileURL: file, runner: second)
        XCTAssertEqual(restarted.routines[0].lastFiredAt, at)
        XCTAssertEqual(restarted.routines[0].lastOutcome, "starting")
        var none = await restarted.tick(now: at)
        XCTAssertTrue(none.isEmpty)
        // Saving a copy from before the firing does not bring the slot back.
        var edited = r
        edited.title = "Edited"
        try restarted.update(edited)
        XCTAssertEqual(restarted.routines[0].title, "Edited")
        none = await restarted.tick(now: at)
        XCTAssertTrue(none.isEmpty)
        // Two stores that both think it is due: one fires.
        let later = at.addingTimeInterval(61)
        let twin = RoutineStore(fileURL: file, runner: second)
        XCTAssertEqual(twin.due(at: later).count, 1)
        let one = await restarted.tick(now: later), two = await twin.tick(now: later)
        XCTAssertEqual(one.count + two.count, 1)
        XCTAssertEqual(second.fired.count, 1)
        // No claim, no firing.
        try FileManager.default.setAttributes([.posixPermissions: 0o500], ofItemAtPath: dir.path)
        let failed = await twin.tick(now: later.addingTimeInterval(61))
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: dir.path)
        XCTAssertTrue(failed[0].firing.summary.contains("not started: "))
        XCTAssertEqual(second.fired.count, 1)
        gate.open()
        _ = await tick.value
    }

    @MainActor @Test func testAStuckRoutineTimesOutHoldsUpNoOtherBotAndDoesNotOverlapItself() async throws {
        let gate = Gate()
        let runner = Runner()
        runner.answer = { r in
            if r.title == "Stuck" { await gate.wait() }
            return .started(runID: "run-\(r.title)")
        }
        let store = RoutineStore(fileURL: file, runner: runner)
        let stuck = try store.create(botID: "a", title: "Stuck", prompt: "p", schedule: .everyMinutes(1),
                                     timeoutSeconds: 1, now: t0)
        XCTAssertEqual(try saved()[0]["timeoutSeconds"] as? Int, 1)
        try add(store, "Same Bot", bot: "a")
        let other = try add(store, "Other", bot: "b")
        let at = t0.addingTimeInterval(61)
        let tick = Task { await store.tick(now: at) }
        try await until { store.routine(other.id)?.lastRunID != nil }
        XCTAssertEqual(Set(runner.fired.map(\.title)), ["Stuck", "Other"])
        let fired = await tick.value
        XCTAssertEqual(Set(fired.map(\.title)), ["Stuck", "Same Bot", "Other"])
        XCTAssertTrue(try XCTUnwrap(store.routine(stuck.id)?.lastOutcome).contains("timed out after"))
        let again = await store.fire(stuck, now: at)
        guard case .refused = again.firing else { return XCTFail("\(again.firing)") }
        XCTAssertEqual(runner.fired.count, 3)
        gate.open()
        try await until { store.routine(stuck.id)?.lastRunID == "run-Stuck" }
    }

    @MainActor @Test func testStopAndStartDuringATickLeaveOneLoop() async throws {
        let gate = Gate()
        let runner = Runner()
        runner.answer = { _ in await gate.wait(); return .started(runID: "x") }
        let store = RoutineStore(fileURL: file, runner: runner)
        try add(store, "A")
        try add(store, "B")
        let at = t0.addingTimeInterval(61)
        var ticks = 0
        let clock: @MainActor () -> Date = { ticks += 1; return at }
        store.startScheduler(every: .milliseconds(50), clock: clock)
        try await until { runner.fired.count == 1 }
        store.stopScheduler()
        gate.open()
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertEqual(runner.fired.count, 1, "nothing new fires once stopped")
        store.startScheduler(every: .milliseconds(50), clock: clock)
        try await until { runner.fired.count == 2 }
        for _ in 0..<3 { store.startScheduler(every: .milliseconds(50), clock: clock) }
        gate.open()
        try await Task.sleep(for: .milliseconds(100))
        ticks = 0
        try await Task.sleep(for: .milliseconds(500))
        XCTAssertTrue((1...11).contains(ticks), "\(ticks) ticks in 500 ms at one per 50 ms")
        store.stopScheduler()
        ticks = 0
        try await Task.sleep(for: .milliseconds(150))
        XCTAssertEqual(ticks, 0)
    }

    @MainActor @Test func testGroupBoundsHoldInTheSDK() throws {
        XCTAssertThrowsError(try GroupChat(title: "x", members: ["a"]))
        XCTAssertThrowsError(try GroupChat(title: "x", members: (0..<7).map { "b\($0)" }))
        let chat = try GroupChat(title: "Launch", members: ["ada", "bo"])
        XCTAssertEqual(chat.membershipLabel, "2 of 6 bots")
        let framed = GroupChatStore.frame("Status?", for: "ada", in: chat) { $0 == "bo" ? "Bo" : $0 }
        XCTAssertTrue(framed.hasPrefix("[group:Launch] You are in a group chat with the user and Bo."))
        XCTAssertEqual(framed.split(separator: "\n").last, "Status?")
    }

    /// Answers each Bot at once; `during` runs in the middle of every call.
    @MainActor private final class Room: GroupMessenger {
        var told: [String] = []
        var during: (String) -> Void = { _ in }

        func deliver(_ text: String, to botID: String) async -> GroupDelivery {
            told.append(botID)
            during(botID)
            return GroupDelivery(botID: botID, accepted: true, reason: "")
        }
        func latestReply(from botID: String) async -> String? {
            during(botID)
            return "\(botID) here"
        }
        func isWorking(_ botID: String) -> Bool { false }
        func displayName(_ botID: String) -> String { botID }
    }

    /// A Bot removed while a message goes round is not told it.
    @MainActor @Test func testABotRemovedDuringASendIsNotTold() async throws {
        let room = Room()
        let store = GroupChatStore(messenger: room)
        let chat = try store.create(title: "Launch", members: ["ada", "bo", "cy"])
        room.during = { if $0 == "ada" { try? store.remove("cy", from: chat.id) } }
        let sent = await store.send("The plan", in: chat.id)
        XCTAssertEqual(room.told, ["ada", "bo"])
        XCTAssertEqual(sent.map(\.botID), ["ada", "bo"])
    }

    /// A Bot removed while its reply is read adds no line after it left.
    @MainActor @Test func testABotRemovedDuringAPollAddsNoLine() async throws {
        let room = Room()
        let store = GroupChatStore(messenger: room)
        let chat = try store.create(title: "Launch", members: ["ada", "bo", "cy"])
        room.during = { if $0 == "cy" { try? store.remove("cy", from: chat.id) } }
        let added = await store.collectReplies(in: chat.id)
        XCTAssertEqual(added.map(\.speaker), [.bot("ada"), .bot("bo")])
    }
}
