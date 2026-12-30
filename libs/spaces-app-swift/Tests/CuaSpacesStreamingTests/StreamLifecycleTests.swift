// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import CoreGraphics
import CoreVideo
import Cua
import Foundation
import Testing
@testable import CuaSpaces
@testable import CuaSpacesStreaming

/// A media session that never touches Rust: counts closes and answers the
/// three calls `LiveStreamSession` makes.
private final class FakeMedia: SpaceStreamSession, @unchecked Sendable {
    let id: String
    private let lock = NSLock()
    private var closes = 0

    init(id: String) {
        self.id = id
        super.init(noHandle: NoHandle())
    }

    required init(unsafeFromHandle handle: UInt64) { fatalError("not used") }

    var closeCount: Int { lock.lock(); defer { lock.unlock() }; return closes }

    override func codec() -> String { "h264" }
    override func mediaSessionId() -> String { id }
    override func requestKeyframe() throws {}
    override func sendText(json: String) throws {}
    override func isOpen() -> Bool { closeCount == 0 }
    override func close() async throws -> SpaceStreamStats {
        lock.lock(); closes += 1; lock.unlock()
        return SpaceStreamStats(frames: 0, keyframes: 0, framesDropped: 0, framesGated: 0,
                                keyframeRequests: 0, audioPackets: 0, audioLost: 0,
                                events: 0, malformed: 0)
    }
}

/// Opens are held until `release()`; every opened session and its frame
/// sink are kept, so a test can check each was closed and poke a stale one.
private actor Gate {
    private var waiting: [CheckedContinuation<Void, Never>] = []
    private var open = false
    private(set) var arrivals = 0

    func pass() async {
        arrivals += 1
        if open { return }
        await withCheckedContinuation { waiting.append($0) }
    }

    func release() {
        open = true
        for c in waiting { c.resume() }
        waiting.removeAll()
    }
}

private final class GatedProvider: SpaceStreamSourceProviding, @unchecked Sendable {
    let gate = Gate()
    private let lock = NSLock()
    private var medias: [FakeMedia] = []
    private var sinks: [FrameSink] = []
    /// Yield this many times inside every open, to shuffle interleavings.
    let yields: Int

    init(gated: Bool = true, yields: Int = 0) {
        self.yields = yields
        if !gated { Task { [gate] in await gate.release() } }
    }

    private var down = false
    private var refused = 0
    private var dropsLeft = 0

    /// The next `n` opens connect, and drop again before they are over.
    func dropNextOpens(_ n: Int) { lock.withLock { dropsLeft = n } }

    private var closesLeft = 0
    /// The window of the next `n` opens closes before they are over.
    func closeTargetDuringNextOpens(_ n: Int) { lock.withLock { closesLeft = n } }

    var opened: [FakeMedia] { lock.lock(); defer { lock.unlock() }; return medias }
    /// Opens refused so far (while `isDown`).
    var refusedCount: Int { lock.lock(); defer { lock.unlock() }; return refused }
    /// While set, every open fails as a dead daemon's would.
    var isDown: Bool {
        get { lock.lock(); defer { lock.unlock() }; return down }
        set { lock.lock(); down = newValue; lock.unlock() }
    }
    var frameSinks: [FrameSink] { lock.lock(); defer { lock.unlock() }; return sinks }

    func availableWindows() async throws -> [StreamWindow] { [] }

    func openSession(_ source: StreamSource, frames: FrameSink,
                     audio: AudioSink?) async throws -> SpaceStreamSession {
        await gate.pass()
        for _ in 0..<yields { await Task.yield() }
        lock.lock()
        if down {
            refused += 1
            lock.unlock()
            throw StreamError.noStream("connection refused")
        }
        let media = FakeMedia(id: "media-\(medias.count)")
        medias.append(media)
        sinks.append(frames)
        let drops = dropsLeft > 0
        if drops { dropsLeft -= 1 }
        let closes = closesLeft > 0
        if closes { closesLeft -= 1 }
        lock.unlock()
        if closes {
            frames.onEvent(event: MediaEvent(kind: "lifecycle", json: #"{"kind":"closed"}"#))
            try await Task.sleep(for: .milliseconds(50))
        }
        if drops {
            frames.onEvent(event: MediaEvent(kind: "closed", json: #"{"code":1012,"reason":"restarting"}"#))
            // The session has the event before this open returns.
            try await Task.sleep(for: .milliseconds(50))
        }
        return media
    }

    /// How long a presence join takes before it fails (nil: at once).
    var presenceDelay: Duration?

    func joinPresence(name: String, color: String?) async throws -> SpacePresence {
        if let presenceDelay { try await Task.sleep(for: presenceDelay) }
        throw StreamError.noStream("no presence in this test")
    }
}

/// Bounded wait (never an unbounded poll).
@MainActor
private func eventually(_ what: String, _ cond: @MainActor () async -> Bool) async {
    for _ in 0..<400 {
        if await cond() { return }
        try? await Task.sleep(for: .milliseconds(5))
    }
    Issue.record("timed out waiting for \(what)")
}

/// The stream's lifecycle under concurrency: the crash in
/// `LiveStreamSession.open` (SIGSEGV comparing `media.codec()`) had a stale
/// build as its cause, but the same code let a start and a stop (or two
/// starts) race across the `await` in `open`: two transports opened, the
/// late one leaked and its frames and status won. These run under
/// `swift test --sanitize=thread` too.
@Suite(.serialized) @MainActor struct StreamLifecycleTests {

    /// Regression: a presence join waiting out its whole timeout (10 s: the
    /// datagram channel of a Space behind a port forward never answers) held
    /// the stream's open, so every Desktop sat on "Connecting…" for that
    /// long. The open waits `presenceWait` at most and goes on without it.
    @Test func aSlowPresenceJoinNeverHoldsTheStreamBack() async {
        let provider = GatedProvider(gated: false)
        provider.presenceDelay = .seconds(60)
        let session = LiveStreamSession(provider: provider)
        await session.joinPresence(as: "Me")
        let began = ContinuousClock.now
        await session.start()
        let took = ContinuousClock.now - began
        #expect(session.status == .streaming)
        // The join would take 60 s. The open must not wait for it, so the
        // limit is far under that and far over `presenceWait` plus what a
        // loaded CI runner adds (it measured 2.4 s once).
        #expect(took < .seconds(10), "opened after \(took)")
        #expect(provider.opened.count == 1)
        await session.stop()
    }

    @Test func concurrentStartsOpenOneTransport() async {
        let provider = GatedProvider()
        let session = LiveStreamSession(provider: provider)
        let starts = (0..<8).map { _ in Task { await session.start() } }
        await eventually("the first open") { await provider.gate.arrivals >= 1 }
        #expect(session.status == .connecting)
        await provider.gate.release()
        for s in starts { await s.value }
        #expect(provider.opened.count == 1, "one transport, not \(provider.opened.count)")
        #expect(session.status == .streaming)
        await session.stop()
        #expect(provider.opened.map(\.closeCount) == [1])
    }

    @Test func stopWhileOpeningClosesTheLateTransportAndIgnoresIt() async throws {
        let provider = GatedProvider()
        let session = LiveStreamSession(provider: provider)
        let start = Task { await session.start() }
        await eventually("the open") { await provider.gate.arrivals >= 1 }
        await session.stop()
        #expect(session.status == .idle)
        await provider.gate.release()
        await start.value
        let late = try #require(provider.opened.first)
        #expect(late.closeCount == 1, "the superseded transport is closed")
        #expect(session.status == .idle, "a stopped session stays stopped")
        // The superseded transport's events never reach the session.
        let sink = try #require(provider.frameSinks.first)
        sink.onEvent(event: MediaEvent(kind: "error", json: #"{"code":"x","message":"stale"}"#))
        try await Task.sleep(for: .milliseconds(50))
        #expect(session.status == .idle)
    }

    @Test func switchingSourceWhileOpeningKeepsOnlyTheNewSource() async throws {
        let provider = GatedProvider()
        let session = LiveStreamSession(provider: provider)
        let start = Task { await session.start() }
        await eventually("the open") { await provider.gate.arrivals >= 1 }
        let window = StreamWindow(id: "w-1", app: "Terminal", title: "t", epoch: 1)
        let select = Task { await session.select(.window(window)) }
        await eventually("the second open") { await provider.gate.arrivals >= 2 }
        await provider.gate.release()
        await start.value
        await select.value
        #expect(provider.opened.count == 2)
        #expect(provider.opened.map(\.closeCount).sorted() == [0, 1],
                "the desktop open is closed, the window's is live")
        #expect(session.status == .streaming)
        #expect(session.source == .window(window))
        await session.stop()
        #expect(provider.opened.allSatisfy { $0.closeCount == 1 })
    }

    /// Starts, stops and source switches from many tasks at once: every
    /// transport opened is closed exactly once and the session ends idle.
    @Test func startStopStormLeaksNothing() async {
        let provider = GatedProvider(gated: false, yields: 3)
        let session = LiveStreamSession(provider: provider)
        let window = StreamWindow(id: "w-2", app: "Files", title: "f", epoch: 1)
        await withTaskGroup(of: Void.self) { group in
            for i in 0..<60 {
                group.addTask { @MainActor in
                    switch i % 4 {
                    case 0, 1: await session.start()
                    case 2: await session.stop()
                    default: await session.select(i % 8 == 3 ? .window(window) : .desktop)
                    }
                }
            }
        }
        await session.stop()
        #expect(session.status == .idle)
        let opened = provider.opened
        #expect(!opened.isEmpty)
        #expect(opened.allSatisfy { $0.closeCount == 1 },
                "every transport closed once: \(opened.map(\.closeCount))")
    }

    /// The daemon (or the Space) went away under a live stream: it opens
    /// again by itself, saying so until its first frame, and the dropped
    /// transport is closed.
    @Test func aDroppedStreamReconnectsByItself() async throws {
        let provider = GatedProvider(gated: false)
        let session = LiveStreamSession(provider: provider)
        session.reconnectDelays = [.milliseconds(1), .milliseconds(20), .milliseconds(20)]
        await session.start()
        #expect(session.status == .streaming && !session.isReconnecting)
        // Down for the first try, back for the second.
        provider.isDown = true
        let sink = try #require(provider.frameSinks.first)
        sink.onEvent(event: MediaEvent(kind: "closed", json: #"{"code":1006,"reason":"reset"}"#))
        await eventually("reconnecting") { session.isReconnecting }
        await eventually("a refused try") { provider.refusedCount >= 1 }
        #expect(session.status == .connecting, "never failed between tries: \(session.status)")
        provider.isDown = false
        await eventually("the reopen") { provider.opened.count == 2 && session.status == .streaming }
        #expect(session.isReconnecting, "until its first frame")
        #expect(provider.opened.map(\.closeCount) == [1, 0])
        await session.stop()
        #expect(!session.isReconnecting && session.status == .idle)
    }

    /// Every try failed: the stream fails, with Try again, and Try again
    /// (stop, start) opens it once the daemon is back.
    @Test func aStreamThatCannotComeBackFailsAndTryAgainWorks() async throws {
        let provider = GatedProvider(gated: false)
        let session = LiveStreamSession(provider: provider)
        session.reconnectDelays = [.milliseconds(1), .milliseconds(1)]
        await session.start()
        provider.isDown = true
        let sink = try #require(provider.frameSinks.first)
        sink.onEvent(event: MediaEvent(kind: "closed", json: #"{"code":1006,"reason":"reset"}"#))
        await eventually("the failure") {
            if case .failed = session.status { return true } else { return false }
        }
        #expect(provider.refusedCount == 2 && !session.isReconnecting)
        guard case let .failed(why) = session.status else { return }
        #expect(why.contains("connection refused"), "\(why)")
        provider.isDown = false
        await session.stop()
        await session.start()
        #expect(session.status == .streaming && provider.opened.count == 2)
        await session.stop()
    }

    /// The daemon took the reopened stream and dropped it at once (it was
    /// still restarting): the session tries again. It used to ignore the
    /// second drop and show a dead stream as live for good.
    @Test func aStreamThatDropsWhileItReopensIsReopenedAgain() async throws {
        let provider = GatedProvider(gated: false)
        let session = LiveStreamSession(provider: provider)
        session.reconnectDelays = [.milliseconds(1), .milliseconds(1), .milliseconds(1)]
        await session.start()
        provider.dropNextOpens(1)
        let sink = try #require(provider.frameSinks.first)
        sink.onEvent(event: MediaEvent(kind: "closed", json: #"{"code":1006,"reason":"reset"}"#))
        await eventually("a third transport") { provider.opened.count == 3 && session.status == .streaming }
        #expect(provider.opened.map(\.closeCount) == [1, 1, 0], "each dropped transport is closed")
        await session.stop()
    }

    /// Every reopen dropped again: the stream fails, saying why.
    @Test func aStreamThatKeepsDroppingWhileItReopensFails() async throws {
        let provider = GatedProvider(gated: false)
        let session = LiveStreamSession(provider: provider)
        session.reconnectDelays = [.milliseconds(1), .milliseconds(1)]
        await session.start()
        provider.dropNextOpens(2)
        let sink = try #require(provider.frameSinks.first)
        sink.onEvent(event: MediaEvent(kind: "closed", json: #"{"code":1006,"reason":"reset"}"#))
        await eventually("the failure") {
            if case .failed = session.status { return true } else { return false }
        }
        guard case let .failed(why) = session.status else { return }
        #expect(why.contains("restarting"), "\(why)")
        #expect(!session.isReconnecting && provider.opened.count == 3)
        await session.stop()
    }

    /// Reconnected, with no frame yet, the window needs a reopen that
    /// activates it, and that open fails: nothing tries again, so the stream
    /// fails. It used to stay on "Reconnecting" with no way to try again.
    @Test func anOpenThatFailsAfterAReconnectIsAFailure() async throws {
        let provider = GatedProvider(gated: false)
        let window = StreamWindow(id: "w-1", app: "Terminal", title: "t", epoch: 1)
        let session = LiveStreamSession(provider: provider, source: .window(window))
        session.reconnectDelays = [.milliseconds(1)]
        await session.start()
        try #require(provider.frameSinks.first).onEvent(
            event: MediaEvent(kind: "closed", json: #"{"code":1006,"reason":"reset"}"#))
        await eventually("the reopen") { provider.opened.count == 2 && session.status == .streaming }
        #expect(session.isReconnecting, "until its first frame")
        // The reopen is over once its transport answers events.
        try await Task.sleep(for: .milliseconds(50))
        provider.isDown = true
        try #require(provider.frameSinks.last).onEvent(event: MediaEvent(kind: "input_ack", json:
            #"{"through_sequence":0,"delivered":false,"error":{"code":"would_require_activation"}}"#))
        await eventually("the failure") {
            if case .failed = session.status { return true } else { return false }
        }
        #expect(!session.isReconnecting)
        await session.stop()
    }

    /// A window closed in the Space while one of its frames was still being
    /// decoded: that frame does not bring the stream back, and the socket's
    /// close that follows does not start reconnecting to a window that is gone.
    @Test func aLateFrameDoesNotReviveAClosedWindow() async throws {
        let provider = GatedProvider(gated: false)
        let window = StreamWindow(id: "w-1", app: "Terminal", title: "t", epoch: 1)
        let session = LiveStreamSession(provider: provider, source: .window(window))
        session.reconnectDelays = [.milliseconds(1)]
        await session.start()
        let sink = try #require(provider.frameSinks.first)
        sink.onEvent(event: MediaEvent(kind: "lifecycle", json: #"{"kind":"closed"}"#))
        let closed = LiveStreamSession.Status.failed("the streamed target closed")
        await eventually("the close") { session.status == closed }
        var picture: CVPixelBuffer?
        CVPixelBufferCreate(nil, 64, 64, kCVPixelFormatType_32BGRA, nil, &picture)
        session.ingest(try #require(picture),
                       descriptor: StreamFrameBacklogTests.descriptor(width: 64, height: 64, sequence: 1))
        #expect(session.status == closed)
        sink.onEvent(event: MediaEvent(kind: "closed", json: #"{"code":4410,"reason":"target closed"}"#))
        try await Task.sleep(for: .milliseconds(100))
        #expect(session.status == closed && provider.opened.count == 1)
        // Try again opens it, and its frames count.
        await session.start()
        #expect(session.status == .streaming)
        session.ingest(try #require(picture),
                       descriptor: StreamFrameBacklogTests.descriptor(width: 64, height: 64, sequence: 1))
        #expect(session.decodedFrameCount == 1)
        await session.stop()
    }

    /// A window that closes before its stream is open is not a live stream,
    /// and trying again opens it.
    @Test func aWindowThatClosesWhileItOpensIsNotLive() async throws {
        let provider = GatedProvider(gated: false)
        provider.closeTargetDuringNextOpens(1)
        let window = StreamWindow(id: "w-1", app: "Terminal", title: "t", epoch: 1)
        let session = LiveStreamSession(provider: provider, source: .window(window))
        await session.start()
        #expect(session.status == .failed("the streamed target closed"))
        await session.start()
        #expect(session.status == .streaming)
        #expect(provider.opened.map(\.closeCount) == [1, 0])
        await session.stop()
    }

    /// The same during a reconnect: the window is gone, so no try follows.
    @Test func aWindowThatClosesWhileItReopensEndsTheReconnect() async throws {
        let provider = GatedProvider(gated: false)
        let window = StreamWindow(id: "w-1", app: "Terminal", title: "t", epoch: 1)
        let session = LiveStreamSession(provider: provider, source: .window(window))
        session.reconnectDelays = [.milliseconds(1), .milliseconds(1), .milliseconds(1)]
        await session.start()
        provider.closeTargetDuringNextOpens(1)
        try #require(provider.frameSinks.first).onEvent(
            event: MediaEvent(kind: "closed", json: #"{"code":1006,"reason":"reset"}"#))
        await eventually("the end of the reconnect") { provider.opened.count == 2 && !session.isReconnecting }
        try await Task.sleep(for: .milliseconds(100))
        #expect(session.status == .failed("the streamed target closed"))
        #expect(provider.opened.count == 2)
        await session.stop()
    }

    /// What a `Viewer` says while a dropped stream opens again: reconnecting,
    /// and not a clean state, unlike a first connection.
    @Test func aViewerSaysADroppedStreamIsReconnecting() async throws {
        let provider = GatedProvider(gated: false)
        let session = LiveStreamSession(provider: provider)
        session.reconnectDelays = [.seconds(30)]
        let viewer = Viewer(session: session)
        await session.start()
        #expect(viewer.snapshot.status.isLive)
        try #require(provider.frameSinks.first).onEvent(
            event: MediaEvent(kind: "closed", json: #"{"code":1006,"reason":"reset"}"#))
        await eventually("reconnecting") { session.isReconnecting }
        #expect(viewer.snapshot.status.phase == .reconnecting && !viewer.snapshot.status.isClean)
        var updates = viewer.statusUpdates.makeAsyncIterator()
        #expect(await updates.next()?.phase == .reconnecting)
        await session.stop()
        #expect(viewer.snapshot.status.phase == .idle)
    }

    /// A Space still being created is not dialled: the stream fails with
    /// words, and nothing reaches the SDK.
    @Test func aStartingSpaceIsNotStreamed() async throws {
        let connection = SpacesConnection(transport: FakeSpacesBackend())
        let info = SpaceInfo(id: SpaceID("local:cua-e2e-starting"), provider: .local,
                             operatingSystem: "linux", state: .starting,
                             rawPhase: "starting", ipAddress: nil)
        let session = LiveStreamSession(provider: SpaceStreamProvider(
            space: Space(info: info, connection: connection)))
        await session.start()
        guard case let .failed(why) = session.status else {
            Issue.record("expected a failure, got \(session.status)")
            return
        }
        #expect(why.contains("still starting"), "\(why)")
    }

    /// The frame relay's session id is written on the main actor while the
    /// SDK's delivery thread reads it (it was an unguarded `var`).
    @Test func relaySessionIdIsSafeAcrossThreads() async {
        let relay = FrameRelay(decoder: H264Decoder()) { _ in }
        let frame = VideoFrame(sequence: 1, codec: "vp8", keyframe: true, width: 2, height: 2,
                               captureTimestampUs: 0, codecEpoch: 1, geometryEpoch: 1,
                               data: Data([0, 0, 0, 1]), headerJson: "")
        let reader = Task.detached {
            for _ in 0..<2_000 { relay.onFrame(frame: frame) }
        }
        for i in 0..<2_000 { relay.setSession(SessionID("session-\(i)-with-a-long-enough-id")) }
        await reader.value
        relay.detach()
    }
}
