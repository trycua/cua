// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import Cua
import Foundation
import Testing
@testable import CuaSpaces
@testable import CuaSpacesStreaming

/// Holds everyone who passes until `release()`.
private actor Hold {
    private var waiting: [CheckedContinuation<Void, Never>] = []
    private var open: Bool
    private(set) var arrivals = 0

    init(open: Bool) { self.open = open }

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

private final class Counter: @unchecked Sendable {
    private let lock = NSLock()
    private var n = 0
    var value: Int { lock.withLock { n } }
    func add() { lock.withLock { n += 1 } }
}

/// A media session whose close waits on `closing`.
private final class SlowMedia: SpaceStreamSession, @unchecked Sendable {
    let closing: Hold
    let closes = Counter()
    private let lock = NSLock()
    private var texts: [String] = []
    var sent: [String] { lock.withLock { texts } }

    init(closing: Hold) {
        self.closing = closing
        super.init(noHandle: NoHandle())
    }

    required init(unsafeFromHandle handle: UInt64) { fatalError("not used") }

    override func codec() -> String { "h264" }
    override func mediaSessionId() -> String { "media" }
    override func requestKeyframe() throws {}
    override func sendText(json: String) throws { lock.withLock { texts.append(json) } }
    override func isOpen() -> Bool { closes.value == 0 }
    override func close() async throws -> SpaceStreamStats {
        closes.add()
        // Closing what is closing already answers at once.
        if closes.value == 1 { await closing.pass() }
        return SpaceStreamStats(frames: 0, keyframes: 0, framesDropped: 0, framesGated: 0,
                                keyframeRequests: 0, audioPackets: 0, audioLost: 0,
                                events: 0, malformed: 0)
    }
}

private final class CountedPresence: SpacePresence, @unchecked Sendable {
    let leaves = Counter()
    let polls = Counter()

    init() { super.init(noHandle: NoHandle()) }
    required init(unsafeFromHandle handle: UInt64) { fatalError("not used") }

    override func view() -> PresenceView { PresenceView(me: "p-me") }
    override func me() async throws -> PresenceParticipant {
        PresenceParticipant(participantId: "p-me", principalId: "u", displayName: "Me", color: "#3b82f6",
                            kind: "human")
    }
    override func roster() async throws -> [PresenceMember] { [] }
    override func updateCursor(cursor: PresenceCursor) async throws {}
    override func leave() async throws { leaves.add() }
    override func nextEvent(timeoutMs: UInt64?) async throws -> CuaSDK.PresenceEvent? {
        polls.add()
        try await Task.sleep(for: .milliseconds(5))
        throw CuaError.Timeout(message: "waiting for a presence event")
    }
}

private final class SlowProvider: SpaceStreamSourceProviding, @unchecked Sendable {
    let closing: Hold
    let joining: Hold
    let hasPresence: Bool
    private let lock = NSLock()
    private var _medias: [SlowMedia] = []
    private var _presences: [CountedPresence] = []
    private var _sinks: [FrameSink] = []

    init(closing: Bool = true, joining: Bool = true, presence: Bool = false) {
        self.closing = Hold(open: closing)
        self.joining = Hold(open: joining)
        hasPresence = presence
    }

    var medias: [SlowMedia] { lock.withLock { _medias } }
    var presences: [CountedPresence] { lock.withLock { _presences } }
    var sinks: [FrameSink] { lock.withLock { _sinks } }

    func availableWindows() async throws -> [StreamWindow] { [] }

    func openSession(_ source: StreamSource, frames: FrameSink,
                     audio: AudioSink?) async throws -> SpaceStreamSession {
        let media = SlowMedia(closing: closing)
        lock.withLock { _medias.append(media); _sinks.append(frames) }
        return media
    }

    func joinPresence(name: String, color: String?) async throws -> SpacePresence {
        guard hasPresence else { throw StreamError.noStream("no presence in this test") }
        await joining.pass()
        let presence = CountedPresence()
        lock.withLock { _presences.append(presence) }
        return presence
    }
}

@MainActor
private func eventually(_ what: String, _ cond: @MainActor () async -> Bool) async {
    for _ in 0..<400 {
        if await cond() { return }
        try? await Task.sleep(for: .milliseconds(5))
    }
    Issue.record("timed out waiting for \(what)")
}

/// Closing a transport takes a round trip to the Space, and a join can take
/// seconds. What the app does meanwhile (stop, start, switch) wins.
@Suite(.serialized) @MainActor struct StreamTeardownTests {

    @Test func aPresenceJoinThatOutlivesItsStreamLeavesAgain() async throws {
        let provider = SlowProvider(joining: false, presence: true)
        let session = LiveStreamSession(provider: provider)
        await session.joinPresence(as: "Me")
        await session.start()
        #expect(session.status == .streaming)
        await session.stop()
        await provider.joining.release()
        await eventually("the late join") { provider.presences.count == 1 }
        let ghost = try #require(provider.presences.first)
        await eventually("the ghost to leave") { ghost.leaves.value == 1 }
        #expect(ghost.polls.value == 0, "nothing listens for a stopped session")
        #expect(session.presenceView == nil && session.localParticipant == nil)
    }

    @Test func aStreamStartedAgainJoinsPresenceItself() async throws {
        let provider = SlowProvider(joining: false, presence: true)
        let session = LiveStreamSession(provider: provider)
        await session.joinPresence(as: "Me")
        await session.start()
        await session.stop()
        // The first join is still out: this open asks for its own.
        await session.start()
        await eventually("the second join") { await provider.joining.arrivals == 2 }
        await provider.joining.release()
        await eventually("presence") { session.localParticipant != nil }
        #expect(provider.presences.count == 2)
        #expect(provider.presences.map(\.leaves.value).sorted() == [0, 1])
        await session.stop()
        #expect(provider.presences.map(\.leaves.value) == [1, 1])
    }

    @Test func aStartWhileTheOldTransportClosesOpensANewOne() async {
        let provider = SlowProvider(closing: false)
        let session = LiveStreamSession(provider: provider)
        await session.start()
        let stop = Task { await session.stop() }
        await eventually("the close") { await provider.closing.arrivals == 1 }
        #expect(session.status == .idle, "stopped at once, not when the Space answers")
        await session.start()
        #expect(session.status == .streaming)
        await provider.closing.release()
        await stop.value
        #expect(session.status == .streaming, "the finished stop touches nothing newer")
        #expect(provider.medias.map(\.closes.value) == [1, 0])
        await session.stop()
        #expect(provider.medias.map(\.closes.value) == [1, 1])
    }

    @Test func aStopDuringASourceSwitchStays() async {
        let provider = SlowProvider(closing: false)
        let session = LiveStreamSession(provider: provider)
        await session.start()
        let window = StreamWindow(id: "w-1", app: "Terminal", title: "t", epoch: 1)
        let select = Task { await session.select(.window(window)) }
        await eventually("the close") { await provider.closing.arrivals == 1 }
        await session.stop()
        await provider.closing.release()
        await select.value
        #expect(session.status == .idle)
        #expect(provider.medias.count == 1, "the switch did not reopen a stopped stream")
        await session.stop()
    }

    @Test func aStopWhileReconnectingLeavesNoConnectingStatus() async throws {
        let provider = SlowProvider(closing: false)
        let session = LiveStreamSession(provider: provider)
        session.reconnectDelays = [.milliseconds(1)]
        await session.start()
        let sink = try #require(provider.sinks.first)
        sink.onEvent(event: MediaEvent(kind: "closed", json: #"{"code":1006,"reason":"reset"}"#))
        await eventually("the dropped transport's close") { await provider.closing.arrivals == 1 }
        await session.stop()
        await provider.closing.release()
        try await Task.sleep(for: .milliseconds(100))
        #expect(session.status == .idle)
        #expect(!session.isReconnecting)
        #expect(provider.medias.count == 1)
    }

    /// What is typed while a window reopens with `allow_activation` follows
    /// the refused input, in order; a stop drops it all. `startsAgain`: a
    /// start arrived while the refused transport was closing.
    @Test(arguments: [false, true])
    func inputDuringTheActivationReopenIsNotLost(startsAgain: Bool) async throws {
        func typing(_ text: String) -> [InteractiveInputEvent] { [.textCommit(text)] }
        let provider = SlowProvider(closing: false)
        let window = StreamWindow(id: "w-1", app: "Terminal", title: "t", epoch: 1)
        let session = LiveStreamSession(provider: provider, source: .window(window))
        await session.start()
        session.send(typing("refused"))
        let sink = try #require(provider.sinks.first)
        sink.onEvent(event: MediaEvent(kind: "input_ack", json:
            #"{"through_sequence":1,"delivered":false,"error":{"code":"would_require_activation"}}"#))
        await eventually("the close") { await provider.closing.arrivals == 1 }
        session.send(typing("second"))
        session.send(typing("third"))
        if startsAgain { await session.start() }
        await provider.closing.release()
        await eventually("the reopen") { provider.medias.count == 2 }
        let reopened = try #require(provider.medias.last)
        await eventually("the input") { reopened.sent.count == 3 }
        for (text, frame) in zip(["refused", "second", "third"], reopened.sent) {
            #expect(frame.contains(text), "\(frame)")
        }
        session.send(typing("fourth"))
        #expect(reopened.sent.count == 4, "input goes straight through again")
        await session.stop()
    }

    @Test func inputTypedBeforeAStopNeverReachesTheNextStream() async throws {
        let provider = SlowProvider(closing: false)
        let window = StreamWindow(id: "w-1", app: "Terminal", title: "t", epoch: 1)
        let session = LiveStreamSession(provider: provider, source: .window(window))
        await session.start()
        let sink = try #require(provider.sinks.first)
        sink.onEvent(event: MediaEvent(kind: "input_ack", json:
            #"{"through_sequence":0,"delivered":false,"error":{"code":"would_require_activation"}}"#))
        await eventually("the close") { await provider.closing.arrivals == 1 }
        session.send([.textCommit("old")])
        await session.stop()
        await session.start()
        await provider.closing.release()
        try await Task.sleep(for: .milliseconds(100))
        #expect(provider.medias.count == 2)
        #expect(provider.medias.allSatisfy { $0.sent.isEmpty })
        await session.stop()
    }

    /// The Space refused input to a window until it may activate it, and the
    /// person closed the stream while the reopen waited.
    @Test func aStopDuringTheActivationReopenStays() async throws {
        let provider = SlowProvider(closing: false)
        let window = StreamWindow(id: "w-1", app: "Terminal", title: "t", epoch: 1)
        let session = LiveStreamSession(provider: provider, source: .window(window))
        await session.start()
        let sink = try #require(provider.sinks.first)
        sink.onEvent(event: MediaEvent(kind: "input_ack", json:
            #"{"through_sequence":0,"delivered":false,"error":{"code":"would_require_activation"}}"#))
        await eventually("the close") { await provider.closing.arrivals == 1 }
        await session.stop()
        await provider.closing.release()
        try await Task.sleep(for: .milliseconds(100))
        #expect(session.status == .idle)
        #expect(provider.medias.count == 1)
        await session.stop()
    }
}
