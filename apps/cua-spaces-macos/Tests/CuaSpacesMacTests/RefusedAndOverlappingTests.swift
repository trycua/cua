// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import AppKit
import CuaSDK
import CuaSpacesFFI
@testable import CuaSpacesMacKit
@testable import CuaSpacesStreaming
import Foundation
import Testing

/// The fixture Spaces with the daemon's tools, where the test refuses tools
/// and holds the stream providers.
private final class FaultBackend: SpacesBackend, AgentsToolRunning, @unchecked Sendable {
    private let inner = FixtureSpacesBackend()
    private let agents = FakeAgentsTools()
    private let lock = NSLock()
    private var refused: Set<String> = []
    private var holding = false
    private var held: [CheckedContinuation<Void, Never>] = []

    func refuse(_ tools: Set<String>) { lock.withLock { refused = tools } }
    func hold() { lock.withLock { holding = true } }
    var waiting: Int { lock.withLock { held.count } }
    func release() {
        lock.withLock { holding = false; defer { held = [] }; return held }.forEach { $0.resume() }
    }

    func agentsTool(_ tool: String, _ args: [String: Any]) async throws -> Any {
        if lock.withLock({ refused.contains(tool) }) { throw AgentsToolError(message: "\(tool) was refused") }
        if tool == "volume_mount_status" || tool == "volume_sync_status" { return [String: Any]() }
        return try await agents.agentsTool(tool, args)
    }
    func streamProvider(id: String) async throws -> SpaceStreamSourceProviding {
        if lock.withLock({ holding }) {
            await withCheckedContinuation { c in lock.withLock { held.append(c) } }
        }
        return try await inner.streamProvider(id: id)
    }

    /// Runs before the Nth list read answers; it may wait, or throw.
    var onRows: (@Sendable (Int) async throws -> Void)?
    private var rowsAsked = 0
    var listReads: Int { lock.withLock { rowsAsked } }
    func rows() async throws -> [AppSpaceRow] {
        let count = lock.withLock { rowsAsked += 1; return rowsAsked }
        try await onRows?(count)
        return try await inner.rows()
    }
    func create(_ args: AppCreateSpaceArgs, createId: String,
                progress: @escaping @Sendable (SpaceCreateProgress) -> Void) async throws -> String {
        try await inner.create(args, createId: createId, progress: progress)
    }
    func cancelCreate(createId: String) async throws {}
    func add(url: String, token: String?, name: String?) async throws {}
    func remove(id: String, removeOnly: Bool) async throws {}
    func setPower(id: String, on: Bool) async throws {}
    func localBackends() async -> [String]? { nil }
    func localStorage() async -> LocalStorage? { nil }
    func teleportContext(id: String) async throws -> (CuaSpacesFFI.Teleport, CuaSDK.Space)? { nil }
    func teleportHandle() -> CuaSpacesFFI.Teleport? { nil }
    func sendFiles(id: String, paths: [String]) async throws -> [AppSentFileInfo] { [] }
    func agentRuns(id: String) async throws -> [AppSpaceAgentRun] { [] }
}

/// A broker whose `overview` answers when the test says.
private final class HeldOverview: KeyvaultClientProtocol, @unchecked Sendable {
    private let lock_ = NSLock()
    private var asked: [CheckedContinuation<KeyvaultOverview, Never>] = []

    var count: Int { lock_.withLock { asked.count } }
    func answer(_ index: Int, _ o: KeyvaultOverview) { lock_.withLock { asked[index] }.resume(returning: o) }

    func overview() async -> KeyvaultOverview {
        await withCheckedContinuation { c in lock_.withLock { asked.append(c) } }
    }
    func execute(command: KvCommand) async throws -> KvOutcome { throw CuaError.Runtime(message: "not asked") }
    func favicons() async -> [KvFavicon] { [] }
    func inventory(app: String, profile: String?) async throws -> KvInventory { KeyvaultFixtures.chromeInventory() }
    func lock() async throws {}
    func readiness(app: String, profile: String?) async throws -> KvReadiness { throw CuaError.Runtime(message: "not asked") }
    func setupWithPassphrase(passphrase: String) async throws -> String? { nil }
    func unlockWithPassphrase(passphrase: String) async throws {}
}

/// A daemon whose feed answers when the test says.
private final class HeldFeed: AgentsToolRunning, @unchecked Sendable {
    private let lock = NSLock()
    private var asked: [CheckedContinuation<[[String: Any]], Never>] = []

    var count: Int { lock.withLock { asked.count } }
    func answer(_ index: Int, _ rows: [[String: Any]]) { lock.withLock { asked[index] }.resume(returning: rows) }

    func agentsTool(_ tool: String, _ args: [String: Any]) async throws -> Any {
        guard tool == "notifications_list" else { return [String: Any]() }
        let rows = await withCheckedContinuation { c in lock.withLock { asked.append(c) } }
        return ["notifications": rows]
    }
}

/// What the daemon refuses is said, and requests that overlap leave nothing
/// behind that no one can close.
@Suite("Refused and overlapping requests", .serialized, .timeLimit(.minutes(2))) @MainActor
struct RefusedAndOverlappingTests {
    init() {
        _ = NSApplication.shared
        StreamPiPController.presentsPanels = false
    }

    private func eventually(_ what: String, _ condition: () -> Bool) async {
        for _ in 0..<2000 where !condition() { try? await Task.sleep(for: .milliseconds(5)) }
        #expect(condition(), "never happened: \(what)")
    }

    // MARK: - Refused by the daemon

    @Test(arguments: [("notifications.markAllRead", "notifications_ack"), ("notifications.markRead", "notifications_ack"),
                      ("notifications.delete", "notifications_delete"), ("notifications.deleteAll", "notifications_delete")])
    func aRefusedNotificationChangeIsAnError(_ method: String, _ tool: String) async throws {
        let backend = FaultBackend()
        let bridge = WebUIBridge(model: ViewModelTests().makeModel(backend), allowedOrigins: [])
        backend.refuse([tool])
        await #expect(throws: (any Error).self) { _ = try await bridge.handle(method, ["ids": ["n1"]]) }
        backend.refuse([])
        #expect(try await bridge.handle(method, ["ids": ["n1"]]) is NSNull)
    }

    /// A poll from before a delete, answering last, does not bring the entry back.
    @Test func anOlderPollDoesNotBringADeletedNotificationBack() async throws {
        let feed = HeldFeed()
        let m = PersistentModel(tools: feed)
        let poll = Task { await m.pollNotifications() }
        await eventually("the poll") { feed.count == 1 }
        let gone = Task { try await m.deleteNotifications(ids: ["n1"]) }
        await eventually("the read after the delete") { feed.count == 2 }
        feed.answer(1, [])
        try await gone.value
        feed.answer(0, [["id": "n1", "at_ms": 1_000, "kind": "turn_ended", "title": "ada", "body": "Ready."]])
        await poll.value
        #expect(m.feed.isEmpty)
    }

    /// An agent's request for access that could not be read is not "no requests".
    @Test func volumeRequestsThatCannotBeReadAreAnError() async throws {
        let backend = FaultBackend()
        let bridge = WebUIBridge(model: ViewModelTests().makeModel(backend), allowedOrigins: [])
        for tool in ["volume_requests", "volume_grants"] {
            backend.refuse([tool])
            await #expect(throws: (any Error).self) { _ = try await bridge.handle("volume.overview", [:]) }
        }
        // The mount and the sync are extras: without them the page still lists.
        backend.refuse(["volume_mount_status", "volume_sync_status"])
        let read = try #require(try await bridge.handle("volume.overview", [:]) as? [String: Any])
        #expect((read["requests"] as? [Any])?.count == 1)
        #expect(read["mount"] is NSNull)
    }

    // MARK: - The Space list

    /// An older read that fails last does not say the list just read is out of date.
    @Test func anOlderListReadThatFailsSaysNothing() async throws {
        let backend = FaultBackend()
        let model = ViewModelTests().makeModel(backend)
        let (gate, open) = AsyncStream<Void>.makeStream()
        backend.onRows = { count in
            guard count == 1 else { return }
            for await _ in gate { break }
            throw AgentsToolError(message: "connection closed")
        }
        let older = Task { await model.refresh() }
        await eventually("the first read") { backend.listReads == 1 }
        await model.refresh(fresh: true)
        #expect(model.loaded && model.rosterError == nil)
        open.yield()
        await older.value
        #expect(model.rosterError == nil)
    }

    // MARK: - Streams

    /// Two requests that open a Space's stream together share one set of panels.
    @Test func overlappingRequestsShareOneSetOfPanels() async throws {
        let backend = FaultBackend()
        let model = ViewModelTests().makeModel(backend)
        await model.refresh()
        let id = try #require(model.spaces.first?.id)
        let bridge = WebUIBridge(model: model, allowedOrigins: [])
        backend.hold()
        let a = Task { try await bridge.stream(for: id).pips }
        let b = Task { try await bridge.stream(for: id).pips }
        await eventually("both ask for the stream") { backend.waiting == 2 }
        backend.release()
        let (first, second) = (try await a.value, try await b.value)
        #expect(first === second, "the first set's panels can no longer be listed or closed")
        #expect(bridge.streams[id]?.pips === first)
    }

    /// The desktop popped out twice while its stream opens is one panel with
    /// one hold: closing it lets the stream go.
    @Test func aDesktopPoppedOutTwiceIsLetGoWhenItCloses() async throws {
        let backend = FaultBackend()
        let model = ViewModelTests().makeModel(backend)
        await model.refresh()
        let id = try #require(model.spaces.first?.id)
        let window = WebUIWindowController(model: model)
        defer { window.close() }
        let surfaces = try #require(window.videoSurfaces)
        surfaces.after = { _, work in work() }
        let stream = try await window.bridge.stream(for: id)
        backend.hold()
        let a = Task { try await window.bridge.popOut(.desktop, of: id, stream: stream) }
        let b = Task { try await window.bridge.popOut(.desktop, of: id, stream: stream) }
        await eventually("the stream opens") { backend.waiting == 1 && surfaces.stats().first?["users"] as? Int == 2 }
        backend.release()
        try await a.value
        try await b.value
        #expect(stream.pips.isOpen(.desktop))
        #expect(surfaces.streamsSnapshot().first?.1.holds == 1)
        stream.pips.popIn(.desktop)
        await eventually("the stream is let go") { surfaces.stats().isEmpty }
    }

    /// Sizes are the Space's own words: a nonsense one is no size, not a crash.
    @Test(arguments: [1e300, 4_294_967_296, .infinity, .nan, -5, 0, 0.2])
    func aWindowSizeNoPixelCountHoldsIsNotACrash(_ side: Double) {
        let w = StreamRowsModel.remote(StreamWindow(id: "w", app: "a", title: "t", surfaceSize: CGSize(width: side, height: 800)))
        #expect(w.widthPx == nil)
        #expect(w.heightPx == 800)
    }

    @Test(arguments: [1e300, 4_294_967_296, .infinity])
    func aPickerWindowSizeNoPixelCountHoldsIsNotACrash(_ side: Double) {
        let w = TeleportPickerSources.remote(CuaSDK.SpaceWindow(
            windowId: "w", epoch: 1, title: "t", appName: "a", appId: "a", pid: 1, bounds: [0, 0, side, 800.6],
            onScreen: true, focused: false, available: true, limitation: "", origin: nil))
        #expect(w.widthPx == nil)
        #expect(w.heightPx == 800)
    }

    // MARK: - Child Space limits

    @Test func aMemoryLimitPastWhatTheFieldHoldsIsNotACrash() {
        for typed in [1e300, 18_446_744_073_709_551_616, 1e19] {
            #expect(LiveSpacesBackend.budgetLimits(["maxMemoryMb": typed]).maxMemoryMb == 9_007_199_254_740_991)
        }
        #expect(LiveSpacesBackend.budgetLimits(["maxMemoryMb": 32_768, "maxSpaces": 1e300]).maxMemoryMb == 32_768)
        #expect(LiveSpacesBackend.budgetLimits(["maxSpaces": 1e300]).maxSpaces == .max)
        #expect(LiveSpacesBackend.budgetLimits(["maxMemoryMb": -1]).maxMemoryMb == nil)
    }

    // MARK: - Updates

    /// The running copy was moved or deleted: the person is told, and nothing is opened.
    @Test func aMovedCopyIsToldWhyItCannotUpdate() {
        var shown: [NSAlert] = []
        var opened: [URL] = []
        SparkleUpdater.askToRelaunch(.init(version: nil), launched: LaunchedBundle(bundle: .main),
                                     present: { shown.append($0); return .alertFirstButtonReturn },
                                     relaunch: { opened.append($0) })
        #expect(shown.count == 1)
        #expect(shown.first?.informativeText.contains("moved or deleted") == true)
        #expect(shown.first?.buttons.map(\.title) == ["OK"])
        #expect(opened.isEmpty)
    }

    @Test func aNewCopyIsOpenedOnlyWhenAsked() {
        let launched = LaunchedBundle(bundle: .main)
        var opened: [URL] = []
        for answer in [NSApplication.ModalResponse.alertSecondButtonReturn, .alertFirstButtonReturn] {
            SparkleUpdater.askToRelaunch(.init(version: "9.9.9"), launched: launched,
                                         present: { _ in answer }, relaunch: { opened.append($0) })
        }
        #expect(opened == [launched.url])
    }

    // MARK: - Keyvault

    /// The broker's older answer, arriving last, does not undo the newer one.
    @Test func anOlderKeyvaultAnswerDoesNotReplaceANewerOne() async throws {
        let client = HeldOverview()
        let model = KeyvaultModel(client: client, clock: { fixtureNow })
        let old = try fixtureOverview()
        var new = old
        new.pending = []
        #expect(old != new)
        let a = Task { await model.refresh() }
        await eventually("the first read") { client.count == 1 }
        let b = Task { await model.refresh() }
        await eventually("the second read") { client.count == 2 }
        client.answer(1, new)
        await b.value
        client.answer(0, old)
        await a.value
        #expect(model.overview == new)
    }
}

/// The login item's stop signal reaches its child whenever it lands.
@Suite("Service stop", .serialized)
struct ServiceStopTests {
    private func child() throws -> Process {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/bin/sleep")
        p.arguments = ["20"]
        try p.run()
        return p
    }

    @Test func aStopBeforeTheChildIsKnownStillEndsIt() throws {
        ServiceStop.reset()
        defer { ServiceStop.reset() }
        #expect(!ServiceStop.requested)
        ServiceStop.deliver(SIGTERM)
        #expect(ServiceStop.requested)
        let p = try child()
        ServiceStop.adopt(p.processIdentifier)
        p.waitUntilExit()
        #expect(p.terminationReason == .uncaughtSignal && p.terminationStatus == SIGTERM)
    }

    @Test func aStopWhileTheChildRunsEndsIt() throws {
        ServiceStop.reset()
        defer { ServiceStop.reset() }
        let p = try child()
        ServiceStop.adopt(p.processIdentifier)
        #expect(p.isRunning)
        ServiceStop.deliver(SIGTERM)
        p.waitUntilExit()
        #expect(p.terminationReason == .uncaughtSignal && p.terminationStatus == SIGTERM)
    }
}
