// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import CoreGraphics
import Cua
import Foundation
import Testing
@testable import CuaSpacesStreaming

private final class QuietMedia: SpaceStreamSession, @unchecked Sendable {
    init() { super.init(noHandle: NoHandle()) }
    required init(unsafeFromHandle handle: UInt64) { fatalError("not used") }

    override func codec() -> String { "h264" }
    override func mediaSessionId() -> String { "media" }
    override func requestKeyframe() throws {}
    override func sendText(json: String) throws {}
    override func isOpen() -> Bool { true }
    override func close() async throws -> SpaceStreamStats {
        SpaceStreamStats(frames: 0, keyframes: 0, framesDropped: 0, framesGated: 0,
                         keyframeRequests: 0, audioPackets: 0, audioLost: 0, events: 0, malformed: 0)
    }
}

/// Answers `nextEvent` and `updateCursor` only when the test says so, even
/// after the caller was cancelled, as a call already in the SDK does.
private final class HeldPresence: SpacePresence, @unchecked Sendable {
    private let lock = NSLock()
    private var _polls: [CheckedContinuation<CuaSDK.PresenceEvent?, Never>] = []
    private var _updates: [CheckedContinuation<Void, Never>] = []
    private var _cursors: [PresenceCursor] = []

    init() { super.init(noHandle: NoHandle()) }
    required init(unsafeFromHandle handle: UInt64) { fatalError("not used") }

    var isPolled: Bool { lock.withLock { !_polls.isEmpty } }
    var cursors: [PresenceCursor] { lock.withLock { _cursors } }

    func answer(_ event: CuaSDK.PresenceEvent?) {
        let polls = lock.withLock { defer { _polls = [] }; return _polls }
        for poll in polls { poll.resume(returning: event) }
    }

    func finishUpdates() {
        let updates = lock.withLock { defer { _updates = [] }; return _updates }
        for update in updates { update.resume() }
    }

    override func view() -> PresenceView { PresenceView(me: "p-me") }
    override func me() async throws -> PresenceParticipant {
        PresenceParticipant(participantId: "p-me", principalId: "u", displayName: "Me", color: "#3b82f6",
                            kind: "human")
    }
    override func roster() async throws -> [PresenceMember] { [] }
    override func leave() async throws {}
    override func nextEvent(timeoutMs: UInt64?) async throws -> CuaSDK.PresenceEvent? {
        await withCheckedContinuation { c in lock.withLock { _polls.append(c) } }
    }
    override func updateCursor(cursor: PresenceCursor) async throws {
        await withCheckedContinuation { c in
            lock.withLock { _cursors.append(cursor); _updates.append(c) }
        }
    }
}

private final class PresenceProvider: SpaceStreamSourceProviding, @unchecked Sendable {
    private let lock = NSLock()
    private var _colors: [String?] = []
    private var _presences: [HeldPresence] = []

    var colors: [String?] { lock.withLock { _colors } }
    var presences: [HeldPresence] { lock.withLock { _presences } }

    func availableWindows() async throws -> [StreamWindow] { [] }
    func openSession(_ source: StreamSource, frames: FrameSink,
                     audio: AudioSink?) async throws -> SpaceStreamSession { QuietMedia() }
    func joinPresence(name: String, color: String?) async throws -> SpacePresence {
        let presence = HeldPresence()
        lock.withLock { _colors.append(color); _presences.append(presence) }
        return presence
    }
}

@MainActor
private func eventually(_ what: String, _ cond: @MainActor () -> Bool) async {
    for _ in 0..<400 {
        if cond() { return }
        try? await Task.sleep(for: .milliseconds(5))
    }
    Issue.record("timed out waiting for \(what)")
}

/// The session's presence across its opens: what it asks for, and what an
/// SDK call left over from an earlier open may still change.
@Suite(.serialized) @MainActor struct PresenceSessionTests {
    private let window = StreamWindow(id: "w-1", app: "Terminal", title: "t", epoch: 1)

    @Test func everyOpenJoinsWithTheColorAskedFor() async {
        let provider = PresenceProvider()
        let session = LiveStreamSession(provider: provider)
        await session.joinPresence(as: "Me", color: "#ff8800")
        // The screen view joins by name alone.
        await session.joinPresence(as: "Me")
        await session.start()
        await session.select(.window(window))
        #expect(provider.colors == ["#ff8800", "#ff8800"])
        await session.stop()
        await session.joinPresence(as: "Someone else")
        await session.start()
        #expect(provider.colors == ["#ff8800", "#ff8800", nil])
        await session.stop()
        for presence in provider.presences { presence.answer(nil) }
    }

    @Test func anEventOfTheLastSourceNeverReachesTheNextRoster() async throws {
        let provider = PresenceProvider()
        let session = LiveStreamSession(provider: provider)
        await session.joinPresence(as: "Me")
        await session.start()
        let old = try #require(provider.presences.first)
        await eventually("the first poll") { old.isPolled }
        await session.select(.window(window))
        let ghost = PresenceParticipant(participantId: "p-ghost", principalId: "g", displayName: "Ghost",
                                        color: "", kind: "human")
        old.answer(CuaSDK.PresenceEvent(kind: "joined", participant: ghost, participantId: nil, cursor: nil))
        try await Task.sleep(for: .milliseconds(100))
        #expect(session.participants.isEmpty, "\(session.participants)")

        // The new source's own events still do.
        let new = try #require(provider.presences.last)
        #expect(new !== old)
        await eventually("the new poll") { new.isPolled }
        new.answer(CuaSDK.PresenceEvent(kind: "joined", participant: ghost, participantId: nil, cursor: nil))
        await eventually("the new roster") { session.participants.map(\.id) == ["p-ghost"] }
        await session.stop()
        new.answer(nil)
    }

    @Test func aCursorOfTheLastSourceIsNotSentToTheNext() async throws {
        let provider = PresenceProvider()
        let session = LiveStreamSession(provider: provider, source: .window(window))
        await session.joinPresence(as: "Me")
        await session.start()
        let old = try #require(provider.presences.first)
        let size = CGSize(width: 100, height: 100)
        session.movePresenceCursor(viewPoint: CGPoint(x: 50, y: 50), in: size)
        await eventually("the first cursor") { old.cursors.count == 1 }
        // Waits behind the one being sent.
        session.movePresenceCursor(viewPoint: CGPoint(x: 60, y: 50), in: size)
        await session.select(.desktop)
        let new = try #require(provider.presences.last)
        #expect(new !== old)
        old.finishUpdates()
        try await Task.sleep(for: .milliseconds(100))
        #expect(new.cursors.isEmpty, "window \(new.cursors.first?.windowId ?? "-") is not this stream's")
        new.finishUpdates()
        await session.stop()
        for presence in provider.presences { presence.answer(nil) }
    }
}
