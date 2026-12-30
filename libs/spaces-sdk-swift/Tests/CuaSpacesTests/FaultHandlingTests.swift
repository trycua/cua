import Foundation
import Testing
@testable import CuaSpaces

/// A transport that lets a test answer, hold or fail any call, and records
/// all of them. A `nil` answer passes the call to the fake backend.
private actor Script: SpacesTransport {
    typealias Answer = @Sendable (String, [String: JSONValue]) async throws -> JSONValue?

    let backend = FakeSpacesBackend()
    private let answer: Answer
    /// Fail like a transport that notices its caller was cancelled.
    private let honoursCancellation: Bool
    private(set) var log: [(tool: String, args: [String: JSONValue])] = []

    init(honoursCancellation: Bool = false, _ answer: @escaping Answer = { _, _ in nil }) {
        self.honoursCancellation = honoursCancellation
        self.answer = answer
    }

    func callTool(_ name: String, _ arguments: [String: JSONValue]) async throws -> JSONValue {
        if honoursCancellation { try Task.checkCancellation() }
        log.append((name, arguments))
        if let own = try await answer(name, arguments) { return own }
        return try await backend.callTool(name, arguments)
    }

    func calls(_ tool: String) -> [[String: JSONValue]] { log.filter { $0.tool == tool }.map(\.args) }
    func commands() -> [String] { calls("space_bash").compactMap { $0["command"]?.stringValue } }
}

/// A flag a test sets and an answer waits for.
private actor Flag {
    private var isUp = false
    private(set) var arrivals = 0
    func raise() { isUp = true }
    func arrive() { arrivals += 1 }
    func wait() async {
        arrivals += 1
        while !isUp { try? await Task.sleep(for: .milliseconds(5)) }
    }
}

private func eventually(_ what: String, _ check: () async -> Bool) async {
    for _ in 0..<600 {
        if await check() { return }
        try? await Task.sleep(for: .milliseconds(5))
    }
    Issue.record("never happened: \(what)")
}

/// What the SDK does when a call fails, is cancelled, or races another.
@Suite("Fault handling") struct FaultHandlingTests {
    private func space(_ script: Script) async throws -> Space {
        try await SpacesConnection(transport: script).attach(to: "local:cua-space-test")
    }

    // MARK: - Teleport

    /// Every retry of `teleport_app` can deliver the user's session.
    @Test func aCancelledTeleportStopsAsking() async throws {
        let script = Script { tool, _ in
            guard tool == "teleport_app" else { return nil }
            try? await Task.sleep(for: .milliseconds(5))
            return .object(["consent_required": true, "moved": false, "request_id": "req-1"])
        }
        let space = try await space(script)
        let sending = Task {
            try await space.sessions.sendLoginOnly(for: .claudeCode, acknowledgingSensitiveItems: true)
        }
        await eventually("the request") { await script.calls("teleport_app").count >= 1 }
        sending.cancel()
        try await Task.sleep(for: .milliseconds(200))
        let after = await script.calls("teleport_app").count
        try await Task.sleep(for: .milliseconds(600))
        #expect(await script.calls("teleport_app").count == after, "still asking for the user's session")
        await #expect(throws: CancellationError.self) { _ = try await sending.value }
    }

    // MARK: - Runs

    /// The run directory holds the only record of the process.
    @Test(arguments: ["throws", "still running", "not probed"])
    func aRunThatCouldNotBeStoppedKeepsItsRecord(_ how: String) async throws {
        let script = Script { tool, _ in
            guard tool == "agent_stop" else { return nil }
            switch how {
            case "throws": throw SpacesError.toolFailed(tool: tool, message: "error: guest not answering")
            case "still running": return .object(["stopped": false, "alive": true, "reason": "STILL RUNNING"])
            default: return .object(["stopped": false, "reason": "could not confirm"])
            }
        }
        let space = try await space(script)
        let run = try await space.startAgent(prompt: "x")
        let cleanup = try await run.delete()
        #expect(try await space.fileExists(run.id.directory), "nothing can find the process again")
        #expect(!cleanup.processStopped && !cleanup.directoryRemoved && !cleanup.isComplete)
        #expect(cleanup.residue.contains { $0.hasSuffix(run.id.rawValue) }, "\(cleanup.residue)")
    }

    @Test func aCancelledScopeStillDeletesItsRun() async throws {
        let script = Script(honoursCancellation: true)
        let space = try await space(script)
        let inside = Flag()
        let scope = Task {
            try await space.withAgentRun(AgentStartRequest(prompt: "x")) { _ in
                await inside.arrive()
                try await Task.sleep(for: .seconds(60))
            }
        }
        await eventually("the body") { await inside.arrivals == 1 }
        scope.cancel()
        _ = await scope.result
        #expect(await script.calls("agent_stop").count == 1, "the agent runs on with nobody to stop it")
        let left = await script.backend.files.filter { $0.contains("/.cua/agents/") }
        #expect(left.isEmpty)
    }

    /// The run looked ready, but another client's message got the turn.
    @Test func aQueuedMessageRefusedAfterItsWaitKeepsWaiting() async throws {
        let tries = Flag()
        let script = Script { tool, _ in
            guard tool == "agent_message" else { return nil }
            await tries.arrive()
            return .object(["delivered": .bool(await tries.arrivals >= 3), "reason": "a turn is in flight"])
        }
        let space = try await space(script)
        let run = try await space.startAgent(prompt: "x")
        await script.backend.setAcceptsMessage(run.id, true)
        let delivery = try await run.send("later", mode: .queue(timeout: .seconds(20), queuedUntil: .processExit))
        #expect(delivery.accepted, "dropped with time left: \(delivery.reason)")
        let outbox = await run.outbox
        #expect(await outbox.messages(for: run.id).isEmpty)
    }

    @Test func aMessageNeverOvertakesOneAlreadyWaiting() async throws {
        let ready = Flag()
        let script = Script { tool, _ in
            guard tool == "agent_message" else { return nil }
            await ready.arrive()
            return .object(["delivered": .bool(await ready.arrivals > 1), "reason": "a turn is in flight"])
        }
        let space = try await space(script)
        let run = try await space.startAgent(prompt: "x")
        let outbox = await run.outbox
        func queue(_ text: String) -> Task<Delivery, Error> {
            Task { try await run.send(text, mode: .queue(timeout: .seconds(20), queuedUntil: .processExit)) }
        }
        let first = queue("first")
        await eventually("the first waits") { await outbox.messages(for: run.id).count == 1 }
        let second = queue("second")
        try await Task.sleep(for: .milliseconds(300))
        await script.backend.setAcceptsMessage(run.id, true)
        let results = [try await first.value, try await second.value]
        #expect(results.map(\.accepted) == [true, true])
        // The very first try is the one that was refused.
        let sent = await script.calls("agent_message").compactMap { $0["text"]?.stringValue }
        #expect(sent == ["first", "first", "second"])
    }

    // MARK: - Output

    @Test func aStreamAfterAPageStartsWhereThePageEnded() async throws {
        let script = Script()
        let space = try await space(script)
        let run = try await space.startAgent(prompt: "x")
        await script.backend.setOutput(of: run.id, to: "a\nb\nc")
        let page = try await run.output()
        // The harness's window slides: `a` and `b` are gone from it.
        await script.backend.setOutput(of: run.id, to: "c\nd\ne")
        await script.backend.finish(run.id)
        var said: [String] = []
        for await event in run.events(since: page.next, pollingEvery: .milliseconds(5)) {
            if case let .text(line) = event.kind { said.append(line) }
        }
        #expect(said == ["d", "e"])
        #expect(try await run.output().events.map(\.text) == ["a", "b", "c", "d", "e"],
                "the stream threw away what the page had collected")
    }

    @Test func aLongerTailAddsOnlyWhatIsNew() {
        var window = TranscriptWindow()
        window.ingest("c\nd")
        window.ingest("a\nb\nc\nd\ne")
        #expect(window.lines == ["a", "b", "c", "d", "e"])
        #expect(!window.lostBefore, "nothing was lost")
        window.ingest("d\ne")
        #expect(window.lines == ["a", "b", "c", "d", "e"])
    }

    @Test func aTailEndingInANewlineIsNotADifferentTail() {
        var window = TranscriptWindow()
        window.ingest("a\nb\n")
        window.ingest("a\nb\nc\n")
        #expect(window.lines == ["a", "b", "c"])
        #expect(!window.lostBefore)
    }

    @Test func aLineStillBeingWrittenIsReplacedByTheWholeOne() {
        var window = TranscriptWindow()
        window.ingest("a\nhel")
        window.ingest("a\nhello\nb")
        #expect(window.lines == ["a", "hello", "b"])
        #expect(!window.lostBefore)
    }

    @Test func aPageOfAnySizeIsNotACrash() async throws {
        let script = Script()
        let space = try await space(script)
        let run = try await space.startAgent(prompt: "x")
        await script.backend.setOutput(of: run.id, to: "a\nb\nc")
        let first = try await run.output(limit: 1)
        let rest = try await run.output(from: first.next, limit: .max)
        #expect(rest.events.map(\.text) == ["b", "c"])
    }

    // MARK: - Files

    /// Read, edit, write back: an empty read would replace the real file.
    @Test(arguments: [
        ["encoding": "base64", "content": "not base64!"], ["encoding": "base64"],
        ["encoding": "utf16", "content": "eA=="],
    ] as [[String: JSONValue]])
    func aVolumeFileThatDoesNotDecodeIsNeverAnEmptyOne(_ answer: [String: JSONValue]) async throws {
        let script = Script { tool, _ in tool == "volume_read" ? .object(answer) : nil }
        let drive = await SpacesConnection(transport: script).drive
        await #expect(throws: SpacesError.self) { _ = try await drive.read("public/rules.md") }
    }

    @Test func aFileThatCouldNotBeDeletedIsAnError() async throws {
        // rm fails: the shell prints nothing to stdout and the file stays.
        let script = Script { tool, args in
            tool == "space_bash" && args["command"]?.stringValue?.hasPrefix("rm ") == true ? .string("") : nil
        }
        let space = try await space(script)
        try await space.write("x", to: "/etc/kept")
        await #expect(throws: SpacesError.self) { try await space.removeFile("/etc/kept") }
        try await space.removeFile("/etc/never-there")
    }

    @Test func aFileNameIsNeverAnOption() async throws {
        let script = Script()
        let space = try await space(script)
        try? await space.removeFile("-rf")
        _ = try? await space.fileExists("-rf")
        let commands = await script.commands()
        #expect(!commands.isEmpty && commands.allSatisfy { $0.contains("'./-rf'") }, "\(commands)")
    }

    /// The local copy of a file is of the file as it is, not as it was.
    @Test func aChangedFileIsFetchedAgain() async throws {
        let script = Script()
        let space = try await space(script)
        let path = "/work/\(UUID().uuidString)/notes.txt"
        let file = space.files.file(path)
        func text() async throws -> String { String(decoding: try await file.contents(), as: UTF8.self) }
        try await space.write("one", to: path)
        #expect(try await text() == "one")
        try await space.write("two", to: path)
        #expect(try await text() == "two", "the copy from before the write")

        let local = FileManager.default.temporaryDirectory.appendingPathComponent("up-\(UUID().uuidString)")
        try Data("three".utf8).write(to: local)
        defer { try? FileManager.default.removeItem(at: local) }
        try await space.upload(local, to: .exactPath(path))
        #expect(try await text() == "three", "the copy from before the upload")

        try await file.delete()
        #expect(file.localURL == nil, "a copy of a file that was deleted")
    }

    // MARK: - Stream tickets

    private static func endpoint(_ n: Int, expires: String? = nil) -> JSONValue {
        var o: [String: JSONValue] = ["ws_url": .string("ws://10.0.0.5:3211/media?ticket=t-\(n)"),
                                      "ticket": .string("t-\(n)"), "codec": "h264"]
        if let expires { o["ticket_expires_at"] = .string(expires) }
        return .object(o)
    }

    @Test func anExpiredTicketIsNotServedFromTheCache() async throws {
        let stamp = ISO8601DateFormatter()
        let soon = stamp.string(from: Date().addingTimeInterval(-1))
        let later = stamp.string(from: Date().addingTimeInterval(600))
        let mints = Flag()
        let script = Script { tool, _ in
            guard tool == "stream_endpoint" else { return nil }
            await mints.arrive()
            let n = await mints.arrivals
            return Self.endpoint(n, expires: n == 1 ? soon : later)
        }
        let space = try await space(script)
        _ = try await space.streamEndpoint()
        #expect(try await space.streamEndpoint().token == "t-2", "the first ticket has expired")
        #expect(try await space.streamEndpoint().token == "t-2", "the second has not")
    }

    /// The Space is stopped while a ticket for it is on its way.
    @Test func aTicketMintedBeforeAStopIsNotKeptAfterIt() async throws {
        let gate = Flag()
        let script = Script { tool, _ in
            guard tool == "stream_endpoint" else { return nil }
            await gate.wait()
            return Self.endpoint(1)
        }
        let space = try await space(script)
        let minting = Task { try await space.streamEndpoint() }
        await eventually("the mint") { await gate.arrivals == 1 }
        _ = try await space.connection.stopSpace(space.id)
        await gate.raise()
        _ = try await minting.value
        #expect(await space.connection.cachedEndpoint(space.id) == nil)
    }

    // MARK: - Network sharing

    /// Sharing with one Space ends; the user's own sharing with another does not.
    @Test func scopedSharingStopsOnlyItsOwnSpace() async throws {
        let script = Script()
        let space = try await space(script)
        try await space.connection.hotspot.sharing(with: space.id) {}
        #expect(await script.calls("hotspot_stop").map { $0["space"]?.stringValue } == [space.id.rawValue])
    }

    @Test func cancelledSharingStillStops() async throws {
        let script = Script(honoursCancellation: true)
        let space = try await space(script)
        let inside = Flag()
        let sharing = Task {
            try await space.connection.hotspot.sharing(with: space.id) {
                await inside.arrive()
                try await Task.sleep(for: .seconds(60))
            }
        }
        await eventually("sharing") { await inside.arrivals == 1 }
        sharing.cancel()
        _ = await sharing.result
        #expect(await script.backend.hotspotSpace == nil, "the Space still uses this computer's network")
    }

    @Test func sharingThatCouldNotBeStoppedIsAnError() async throws {
        let script = Script { tool, _ in
            if tool == "hotspot_stop" { throw SpacesError.toolFailed(tool: tool, message: "error: not answering") }
            return nil
        }
        let space = try await space(script)
        await #expect(throws: SpacesError.self) {
            try await space.connection.hotspot.sharing(with: space.id) {}
        }
    }

    // MARK: - The scheduler

    private static let utc: Calendar = {
        var c = Calendar(identifier: .gregorian)
        c.timeZone = TimeZone(identifier: "UTC")!
        return c
    }()
    private static func at(_ text: String) -> Date { ISO8601DateFormatter().date(from: text)! }

    /// 2026-12-04 is a Friday.
    @Test(arguments: [
        ("2026-12-03T09:00:10Z", "2026-12-04T11:30:00Z", true),   // asleep from 8 to 11:30
        ("2026-12-01T09:00:10Z", "2026-12-04T08:00:00Z", true),   // several slots: once
        ("2026-12-04T09:00:10Z", "2026-12-04T23:00:00Z", false),  // done today
        ("2026-12-03T09:00:10Z", "2026-12-04T08:59:00Z", false),  // not yet
    ])
    func aSlotSleptThroughFiresOnce(_ last: String, _ now: String, _ due: Bool) {
        for cadence in [Cadence.dailyAt(hour: 9, minute: 0), .weekdaysAt(hour: 9, minute: 0)] {
            var schedule = ScheduledAgent(title: "t", prompt: "p", cadence: cadence)
            schedule.lastFired = Self.at(last)
            #expect(Scheduler.isDue(schedule, at: Self.at(now), calendar: Self.utc) == due)
            schedule.lastFired = Self.at(now)
            #expect(!Scheduler.isDue(schedule, at: Self.at(now).addingTimeInterval(30), calendar: Self.utc))
        }
    }

    /// 2026-12-04 is a Friday, which is the weekend in Israel's region
    /// settings. A weekday schedule runs Monday to Friday on every Mac.
    @Test(arguments: ["en_US", "he_IL"])
    func aWeekdayScheduleRunsOnFridayInEveryRegion(_ region: String) {
        var calendar = Self.utc
        calendar.locale = Locale(identifier: region)
        var schedule = ScheduledAgent(title: "t", prompt: "p", cadence: .weekdaysAt(hour: 9, minute: 0))
        schedule.lastFired = Self.at("2026-12-03T09:00:10Z")
        #expect(Scheduler.isDue(schedule, at: Self.at("2026-12-04T09:00:30Z"), calendar: calendar))
        schedule.lastFired = Self.at("2026-12-04T09:00:30Z")
        for weekend in ["2026-12-05T09:00:30Z", "2026-12-06T09:00:30Z"] {
            #expect(!Scheduler.isDue(schedule, at: Self.at(weekend), calendar: calendar))
        }
    }

    @Test func aStoppedSchedulerStartsNoMoreRuns() async throws {
        let gate = Flag()
        let script = Script { tool, _ in
            if tool == "agent_start" { await gate.wait() }
            return nil
        }
        let scheduler = try await space(script).scheduler()
        for title in ["first", "second"] {
            try await scheduler.add(.init(title: title, prompt: title, cadence: .every(seconds: 3600)))
        }
        await scheduler.start(checkingEvery: .seconds(60))
        await eventually("the first run") { await gate.arrivals == 1 }
        await scheduler.stop()
        await gate.raise()
        try await Task.sleep(for: .milliseconds(200))
        #expect(await script.calls("agent_start").count == 1, "started after stop()")
    }

    /// Fails the first save after a firing.
    private actor FlakyStore: ScheduleStore {
        private(set) var saved: [ScheduledAgent] = []
        private var failures = 1
        func load() async throws -> [ScheduledAgent] { saved }
        func save(_ schedules: [ScheduledAgent]) async throws {
            if schedules.contains(where: { $0.lastRun != nil }), failures > 0 {
                failures -= 1
                throw CocoaError(.fileWriteOutOfSpace)
            }
            saved = schedules
        }
    }

    /// Unsaved, the firing would happen again after a relaunch.
    @Test func aFiringTheStoreRefusedIsSavedOnALaterPass() async throws {
        let store = FlakyStore()
        let scheduler = try await space(Script()).scheduler(store: store)
        try await scheduler.add(.init(title: "t", prompt: "p", cadence: .every(seconds: 3600)))
        await scheduler.start(checkingEvery: .milliseconds(20))
        await eventually("the firing is saved") { await store.saved.first?.lastRun != nil }
        await scheduler.stop()
    }

    // MARK: - Your cloud

    @Test func aCloudTestWithAFailedCheckHasNotPassed() {
        let failed: JSONValue = .array([.object(["name": "credentials", "ok": false])])
        let passed: JSONValue = .array([.object(["name": "credentials", "ok": true])])
        #expect(!CloudTestReport(["provider": "aws", "checks": failed]).ok)
        #expect(CloudTestReport(["provider": "aws", "checks": passed]).ok)
    }

    @Test func aDumpedCloudTargetLeavesItsTokenOut() {
        var text = ""
        dump(CloudTarget("hetzner", token: "tok-secret"), to: &text)
        #expect(!text.contains("tok-secret") && text.contains("hetzner"))
    }
}
