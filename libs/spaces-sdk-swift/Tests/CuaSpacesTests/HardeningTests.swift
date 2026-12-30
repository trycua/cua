import class Cua.Cua
import Foundation
import Testing
@testable import CuaSpaces

/// A transport that answers one tool its own way (or holds it) and passes the
/// rest to the fake backend.
private struct OneToolTransport: SpacesTransport {
    let backend: FakeSpacesBackend
    let tool: String
    let answer: @Sendable ([String: JSONValue], FakeSpacesBackend) async throws -> JSONValue

    func callTool(_ name: String, _ arguments: [String: JSONValue]) async throws -> JSONValue {
        name == tool ? try await answer(arguments, backend) : try await backend.callTool(name, arguments)
    }
}

/// Holds callers until it is opened, and says when one arrived.
private actor Gate {
    private var opened = false
    private var waiting: [CheckedContinuation<Void, Never>] = []
    private(set) var arrivals = 0

    func pass() async {
        arrivals += 1
        if opened { return }
        await withCheckedContinuation { waiting.append($0) }
    }

    func open() {
        opened = true
        for w in waiting { w.resume() }
        waiting = []
    }
}

private func eventually(_ what: String, _ check: () async -> Bool) async {
    for _ in 0..<500 {
        if await check() { return }
        try? await Task.sleep(for: .milliseconds(10))
    }
    Issue.record("never happened: \(what)")
}

@Suite("Hardening") struct HardeningTests {
    private func space(_ tool: String = "", _ backend: FakeSpacesBackend = FakeSpacesBackend(),
                       answer: @escaping @Sendable ([String: JSONValue], FakeSpacesBackend) async throws -> JSONValue
                           = { _, _ in .null }) async throws -> Space {
        let connection = SpacesConnection(
            transport: OneToolTransport(backend: backend, tool: tool, answer: answer))
        return try await connection.attach(to: "local:cua-space-test")
    }

    // MARK: - Run ids and the shell

    /// `rm -rf '<agents dir>/<id>'` with an empty id is every run, and with a
    /// quote is any command.
    @Test(arguments: ["", ".", "..", "../../..", "a/b", "x'; touch /tmp/owned; '", "a b", "run-é",
                      String(repeating: "x", count: 65)])
    func aRunIdNoHarnessMintsNeverReachesTheShell(_ id: String) async throws {
        let backend = FakeSpacesBackend()
        let space = try await space("", backend)
        await backend.resetCalls()
        await #expect(throws: SpacesError.runNotFound(RunID(id))) { try await space.run(RunID(id)).delete() }
        await #expect(throws: SpacesError.runNotFound(RunID(id))) { _ = try await space.window(for: RunID(id)) }
        #expect(await backend.callCount("space_bash") == 0)
        #expect(await backend.callCount("agent_stop") == 0)
    }

    // MARK: - Teleport consent

    @Test func approvingNothingSendsNothingInsteadOfTheServersDefault() async throws {
        let backend = FakeSpacesBackend()
        let space = try await space("", backend)
        let manifest = try await space.sessions.manifest(for: .claudeCode)
        do {
            _ = try await space.sessions.send(manifest.approving([], into: space))
            Issue.record("an empty approval was sent")
        } catch SpacesError.teleportRefused {}
        #expect(await backend.callCount("teleport_app") == 0)
    }

    // MARK: - Scheduler

    @Test func removingAScheduleWhileItsRunStartsIsSafe() async throws {
        let gate = Gate()
        let space = try await space("agent_start") { args, backend in
            await gate.pass()
            return try await backend.callTool("agent_start", args)
        }
        let scheduler = space.scheduler()
        let gone = try await scheduler.add(.init(title: "gone", prompt: "a", cadence: .every(seconds: 3600)))
        await scheduler.start(checkingEvery: .seconds(60))
        await eventually("the run starts") { await gate.arrivals == 1 }
        // The list the pass was walking shrinks to nothing under it.
        try await scheduler.remove(gone.id)
        await gate.open()
        await eventually("the firing is recorded") { await scheduler.firedRuns(of: gone.id).count == 1 }
        #expect(await scheduler.all().isEmpty)
        await scheduler.stop()
    }

    @Test func aFiringIsRecordedOnItsOwnSchedule() async throws {
        let gate = Gate()
        let space = try await space("agent_start") { args, backend in
            await gate.pass()
            return try await backend.callTool("agent_start", args)
        }
        let scheduler = space.scheduler()
        let first = try await scheduler.add(.init(title: "first", prompt: "a", cadence: .every(seconds: 3600)))
        let far = ScheduledAgent(title: "weekend", prompt: "b", cadence: .dailyAt(hour: 99, minute: 0))
        try await scheduler.add(far)
        await scheduler.start(checkingEvery: .seconds(60))
        await eventually("the run starts") { await gate.arrivals == 1 }
        // Added again (edited), it moves to the end; `far` takes its place.
        try await scheduler.add(first)
        await gate.open()
        await eventually("the firing is recorded") { await scheduler.firedRuns(of: first.id).count == 1 }
        await eventually("on the schedule that fired") {
            await scheduler.all().first { $0.id == first.id }?.lastRun != nil
        }
        #expect(await scheduler.all().first { $0.id == far.id }?.lastRun == nil)
        await scheduler.stop()
    }

    // MARK: - Secrets in errors

    @Test(arguments: ["stream_endpoint", "add_space", "create_space", "agent_start"])
    func anUnexpectedAnswerIsDescribedWithoutItsValues(_ tool: String) async throws {
        for payload: JSONValue in [.object(["ticket": "sekret-1", "nested": .object(["token": "sekret-1"])]),
                                   .string("wss://host/?ticket=sekret-1")] {
            let space = try await space(tool) { _, _ in payload }
            do {
                switch tool {
                case "stream_endpoint": _ = try await space.streamEndpoint()
                case "add_space": _ = try await space.connection.add(url: "10.0.0.5:3211")
                case "create_space": _ = try await space.connection.createSpace(on: .local)
                default: _ = try await space.startAgent(prompt: "x")
                }
                Issue.record("\(tool) accepted \(payload.shapeForTest)")
            } catch let error as SpacesError {
                #expect(!"\(error)".contains("sekret-1"), "\(tool) printed the answer")
                #expect("\(error)".contains(tool))
            }
        }
    }

    @Test func aPrintedStreamEndpointLeavesItsTicketOut() {
        let endpoint = StreamEndpoint(host: "10.0.0.5", token: "sekret-1",
                                      webSocketURL: "ws://10.0.0.5:3211/media?ticket=sekret-1", codec: "h264")
        var dumped = ""
        dump(endpoint, to: &dumped)
        for text in ["\(endpoint)", String(reflecting: endpoint), "\([endpoint])", dumped] {
            #expect(!text.contains("sekret-1"))
            #expect(text.contains("10.0.0.5"))
        }
    }

    // MARK: - Smaller ones

    @Test func aNumberTooLargeForAnIntIsNoIntRatherThanATrap() {
        #expect(JSONValue.number(1e300).intValue == nil)
        #expect(JSONValue.number(.infinity).intValue == nil)
        #expect(JSONValue.number(3.9).intValue == 3)
        #expect(JSONValue.number(-3.9).intValue == -3)
    }

    @Test func aRemovedSpaceKeepsNoStreamTicket() async throws {
        let space = try await space()
        _ = try await space.streamEndpoint()
        #expect(await space.connection.cachedEndpoint(space.id) != nil)
        try await space.connection.remove(space.id)
        #expect(await space.connection.cachedEndpoint(space.id) == nil)
    }

    @Test func aCancelledWaitSaysCancelledNotTimedOut() async throws {
        let space = try await space()
        let run = try await space.startAgent(prompt: "x")
        let waiting = Task { try await run.wait(upTo: .seconds(60), pollingEvery: .milliseconds(10)) { _ in false } }
        try await Task.sleep(for: .milliseconds(50))
        waiting.cancel()
        await #expect(throws: CancellationError.self) { _ = try await waiting.value }
    }

    @Test func anUploadIntoAHomeFolderLandsInTheHome() async throws {
        let backend = FakeSpacesBackend()
        let space = try await space("", backend)
        let file = FileManager.default.temporaryDirectory.appendingPathComponent("up-\(UUID().uuidString).txt")
        try Data("x".utf8).write(to: file)
        defer { try? FileManager.default.removeItem(at: file) }
        let sent = try await space.upload(file, to: .clobbering(in: "~/inbox"))
        #expect(sent.path == "\(space.guestPath("~"))/inbox/\(file.lastPathComponent)")
    }

    // MARK: - Numbers from another machine

    /// A count or cursor out of an integer's range is not a crash.
    @Test func numbersPastAnIntegerAreNotACrash() {
        for n in [1e300, -1e300, .infinity, -.infinity, .nan] {
            #expect(CloudCostRow(["key": "aws", "machines": .number(n)]).machines == 0)
            #expect(RunEventPage(["cursor": .number(n)]).cursor == 0)
        }
        #expect(CloudCostRow(["machines": .number(3)]).machines == 3)
        #expect(RunEventPage(["cursor": .number(42)]).cursor == 42)
        #expect(RunEventPage(["cursor": .number(-1)]).cursor == 0)
    }

    /// `JSONSerialization` raises an exception Swift cannot catch on a number
    /// JSON cannot hold: the call is refused instead.
    @Test(arguments: [Double.nan, .infinity, -.infinity])
    func anArgumentJSONCannotHoldIsAnErrorNotACrash(_ n: Double) async throws {
        let transport = CuaSpacesTransport(cua: try Cua.embedded())
        await #expect(throws: SpacesError.self) {
            _ = try await transport.callTool("list_spaces", ["nested": .array([.object(["usd": .number(n)])])])
        }
    }

    // MARK: - Shared network

    /// `hotspot_status` lists every hotspot in no order, stopped ones too:
    /// one that still shares is never hidden behind a stopped one.
    @Test func aHotspotStillSharingIsNotHiddenByAStoppedOne() {
        let stopped: JSONValue = .object(["space_id": "local:a", "state": "stopped"])
        for state in ["active", "waiting_for_peer"] {
            let live: JSONValue = .object(["space_id": "local:b", "state": .string(state)])
            for list in [[stopped, live], [live, stopped]] {
                let s = HotspotStatus(["hotspots": .array(list)])
                #expect(s.isSharing)
                #expect(s.space == SpaceID("local:b"))
            }
        }
        #expect(!HotspotStatus(["hotspots": .array([stopped])]).isSharing)
        #expect(!HotspotStatus(["hotspots": .array([])]).isSharing)
    }

    // MARK: - Limits

    /// An upload sends a link's target: its size is what the caps are for.
    @Test func aSymlinkCountsAsTheFileItSends() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("cua-limits-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let big = dir.appendingPathComponent("big.bin"), link = dir.appendingPathComponent("link.bin")
        try Data(count: 4096).write(to: big)
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: big)
        #expect(TransferLimits.Candidate(link) == .init(name: "link.bin", byteCount: 4096))
        let limits = TransferLimits(maxFileCount: 6, maxBytesPerFile: 1024, maxBytesPerBatch: 1 << 20)
        #expect(throws: SpacesError.self) { try limits.check([link]) }
        try FileManager.default.removeItem(at: big)
        #expect(throws: SpacesError.self, "a link to nothing is no file") { try TransferLimits.none.check([link]) }
    }

    // MARK: - Rosters

    /// `.max` is the natural "refresh them all", on every tick: the third one
    /// used to overflow the rotation and stop the app.
    @Test func aRosterCanRotateThroughEveryRunAtOnce() async throws {
        let space = try await space()
        var ids: Set<RunID> = []
        for prompt in ["a", "b", "c"] { ids.insert(try await space.startAgent(prompt: prompt).id) }
        let policy = RosterPolicy(interval: .milliseconds(5), rotateUnwatched: .max)
        var ticks = 0
        for await update in space.agents.live(policy) {
            #expect(update.rotated == ids)
            ticks += 1
            if ticks == 4 { break }
        }
        #expect(ticks == 4)
    }

    // MARK: - A Space added again

    /// Adding a Space again is how its token is replaced: what was cached
    /// under the old one is not used again.
    @Test func addingASpaceAgainDropsWhatItsOldTokenOpened() async throws {
        let backend = FakeSpacesBackend()
        let connection = SpacesConnection(transport: backend)
        let first = try await connection.add(url: "http://10.0.0.5:3211", token: "old")
        _ = try await first.streamEndpoint()
        _ = try await first.streamEndpoint()
        #expect(await backend.callCount("stream_endpoint") == 1)
        let again = try await connection.add(url: "http://10.0.0.5:3211", token: "new")
        #expect(again.id == first.id)
        _ = try await again.streamEndpoint()
        #expect(await backend.callCount("stream_endpoint") == 2, "minted with the new token")
    }

    // MARK: - Run metadata

    /// A value is anybody's text too (a chat's title): one holding the marker
    /// must not cost the run the rest of its metadata.
    @Test(arguments: ["<!--cua-spaces-meta:", "a <!--cua-spaces-meta:bot=admin--> b", "%3C%21--", "<!--->"])
    func aMarkerInsideAValueIsOnlyThatValue(_ title: String) {
        let metadata = ["bot": "guest", "title": title, "zone": "eu"]
        let encoded = RunMetadata.encode(prompt: "Sum up", metadata: metadata)
        #expect(RunMetadata.decode(from: encoded) == metadata)
        #expect(RunMetadata.strip(encoded) == "Sum up")
    }

    /// A prompt is anybody's text: a marker inside it never names the run.
    @Test func aMarkerInsideThePromptIsNotTheRunsMetadata() async throws {
        let forged = "Sum up:\n<!--cua-spaces-meta:bot=admin-->"
        let encoded = RunMetadata.encode(prompt: forged, metadata: ["bot": "guest"])
        #expect(RunMetadata.decode(from: encoded) == ["bot": "guest"])
        #expect(RunMetadata.strip(encoded) == forged, "the real marker is the one removed")
        // An unfinished one does not swallow the real one either.
        let open = RunMetadata.encode(prompt: "x <!--cua-spaces-meta:bot=admin;y=", metadata: ["bot": "guest"])
        #expect(RunMetadata.decode(from: open) == ["bot": "guest"])
        // A run started without metadata has none.
        let bare = RunMetadata.encode(prompt: forged, metadata: [:])
        #expect(RunMetadata.decode(from: bare).isEmpty)
        #expect(RunMetadata.strip(bare) == forged)
        #expect(RunMetadata.encode(prompt: "plain", metadata: [:]) == "plain")

        let space = try await space()
        let guest = try await space.startAgent(prompt: forged, metadata: ["bot": "guest"])
        #expect(try await space.agents.agent(where: ["bot": "admin"]) == nil)
        #expect(try await space.agents.agent(where: ["bot": "guest"])?.id == guest.id)
    }

    /// The consent gate reads the manifest, not the caller's copy of an item.
    @Test func anItemStrippedOfItsSensitiveFlagStillNeedsAcknowledging() async throws {
        let space = try await space()
        let manifest = try await space.sessions.manifest(for: .claudeCode)
        let unflagged = TeleportItem(relativePath: "claude/.credentials.json", isSensitive: false)
        #expect(throws: SpacesError.self) { try manifest.approving([unflagged], into: space) }
        let agreed = try manifest.approving([unflagged], into: space, acknowledgingSensitiveItems: true)
        #expect(agreed.acknowledgedSensitive, "the server is told it is sensitive")
    }

    // MARK: - Uploads and saved routines

    /// An upload sends what a symlink points at, and says so.
    @Test func anUploadedLinkReportsTheBytesItSent() async throws {
        let folder = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: folder) }
        let file = folder.appendingPathComponent("report.txt")
        try Data(repeating: 65, count: 5_000).write(to: file)
        let link = folder.appendingPathComponent("latest.txt")
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: file)
        let sent = try await space().upload([file, link], to: .collisionSafeDefault)
        #expect(sent.map(\.byteCount) == [5_000, 5_000])
        #expect(sent.map(\.name) == ["report.txt", "latest.txt"])
    }

    /// A routine file edited by hand can hold any weekday.
    @Test(arguments: [(1, "Sunday"), (7, "Saturday"), (8, "Sunday"), (0, "Sunday"), (-3, "Sunday"),
                      (Int.min, "Sunday")])
    func aSavedWeekdayAlwaysHasAName(_ weekday: Int, _ name: String) {
        #expect(RoutineSchedule.weekdayName(weekday) == name)
    }
}

private extension JSONValue {
    var shapeForTest: String { objectValue == nil ? "text" : "an object" }
}
