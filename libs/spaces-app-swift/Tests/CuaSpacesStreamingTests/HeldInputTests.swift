// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

#if canImport(AppKit)
import AppKit
import Cua
import CuaSpaces
import Foundation
import Testing
@testable import CuaSpacesStreaming

/// A media session that can refuse to send.
private final class Wire: SpaceStreamSession, @unchecked Sendable {
    struct Down: Error {}
    private let lock = NSLock()
    private var texts = 0, closes = 0, down = false

    init() { super.init(noHandle: NoHandle()) }
    required init(unsafeFromHandle handle: UInt64) { fatalError("not used") }

    var isClosed: Bool { lock.withLock { closes > 0 } }
    var sent: Int { lock.withLock { texts } }
    func fail(_ value: Bool) { lock.withLock { down = value } }

    override func codec() -> String { "h264" }
    override func mediaSessionId() -> String { "media" }
    override func requestKeyframe() throws {}
    override func sendText(json: String) throws {
        try lock.withLock { if down { throw Down() }; texts += 1 }
    }
    override func isOpen() -> Bool { !isClosed }
    override func close() async throws -> SpaceStreamStats {
        lock.withLock { closes += 1 }
        return SpaceStreamStats(frames: 0, keyframes: 0, framesDropped: 0, framesGated: 0,
                                keyframeRequests: 0, audioPackets: 0, audioLost: 0, events: 0, malformed: 0)
    }
}

private final class Wires: SpaceStreamSourceProviding, @unchecked Sendable {
    private let lock = NSLock()
    private var all: [Wire] = []
    private var frames: FrameSink?
    var opened: [Wire] { lock.withLock { all } }
    var sink: FrameSink? { lock.withLock { frames } }

    func availableWindows() async throws -> [StreamWindow] { [] }
    func openSession(_ source: StreamSource, frames: FrameSink, audio: AudioSink?) async throws -> SpaceStreamSession {
        let wire = Wire()
        lock.withLock { all.append(wire); self.frames = frames }
        return wire
    }
    func joinPresence(name: String, color: String?) async throws -> SpacePresence {
        throw StreamError.noStream("no presence in this test")
    }
}

/// A stream view in an offscreen window (never ordered front, never key),
/// recording what it sends the Space. Events are built and handed to the view
/// directly: nothing is posted to the system.
@MainActor
private final class Pad {
    let window: NSWindow
    let view = LiveStreamInputView()
    private(set) var log: [String] = []

    init() {
        _ = NSApplication.shared
        window = NSWindow(contentRect: CGRect(x: 0, y: 0, width: 640, height: 400),
                          styleMask: [.titled], backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        view.frame = CGRect(x: 0, y: 0, width: 640, height: 400)
        view.surfaceSize = CGSize(width: 640, height: 400)
        window.contentView = view
        window.makeFirstResponder(view)
        view.onInput = { [weak self] events in
            for event in events {
                switch event {
                case let .pointer(phase, button?, _, _, _): self?.log.append("\(phase.rawValue) \(button.rawValue)")
                case let .key(key, down, _, _): self?.log.append("\(down ? "down" : "up") \(key)")
                default: break
                }
            }
        }
    }

    func mouse(_ type: NSEvent.EventType, at point: CGPoint = CGPoint(x: 100, y: 100)) -> NSEvent {
        NSEvent.mouseEvent(with: type, location: point, modifierFlags: [], timestamp: 0,
                           windowNumber: window.windowNumber, context: nil, eventNumber: 0,
                           clickCount: 1, pressure: 1)!
    }

    func key(_ type: NSEvent.EventType, _ characters: String, code: UInt16,
             _ flags: NSEvent.ModifierFlags = []) -> NSEvent {
        NSEvent.keyEvent(with: type, location: .zero, modifierFlags: flags, timestamp: 0,
                         windowNumber: window.windowNumber, context: nil, characters: characters,
                         charactersIgnoringModifiers: characters, isARepeat: false, keyCode: code)!
    }

    static let upArrow = String(Character(UnicodeScalar(NSUpArrowFunctionKey)!))
    func pressUpArrow() { view.keyDown(with: key(.keyDown, Self.upArrow, code: 126)) }
}

/// Whatever goes down on the Space comes up again, and a stream that failed
/// can be started again.
@Suite(.serialized) @MainActor struct HeldInputTests {

    // MARK: - Buttons

    @Test func twoButtonsHeldAtOnceAreEachReleased() {
        let pad = Pad()
        pad.view.mouseDown(with: pad.mouse(.leftMouseDown))
        pad.view.rightMouseDown(with: pad.mouse(.rightMouseDown))
        pad.view.mouseUp(with: pad.mouse(.leftMouseUp))
        pad.view.rightMouseUp(with: pad.mouse(.rightMouseUp))
        #expect(pad.log == ["down left", "down right", "up left", "up right"])
    }

    @Test func aViewThatStopsTakingInputReleasesTheButton() {
        let pad = Pad()
        pad.view.mouseDown(with: pad.mouse(.leftMouseDown))
        pad.view.isInteractive = false
        pad.view.mouseUp(with: pad.mouse(.leftMouseUp))
        #expect(pad.log == ["down left", "up left"])
    }

    @Test func aViewTakenAwayReleasesTheButtonAndTheKey() {
        let pad = Pad()
        pad.view.mouseDown(with: pad.mouse(.leftMouseDown))
        pad.pressUpArrow()
        pad.window.contentView = nil
        #expect(pad.log.sorted() == ["down left", "down up", "up left", "up up"])
    }

    /// The Space's screen gets smaller during a drag that has left it.
    @Test func aResizeDuringADragStillReleasesTheButton() {
        let pad = Pad()
        pad.view.mouseDown(with: pad.mouse(.leftMouseDown, at: CGPoint(x: 10, y: 200)))
        pad.view.surfaceSize = CGSize(width: 100, height: 400)
        pad.view.mouseUp(with: pad.mouse(.leftMouseUp, at: CGPoint(x: 5, y: 200)))
        #expect(pad.log == ["down left", "up left"])
    }

    // MARK: - Keys

    /// Control is let go before C: the key-up then looks like plain typing.
    @Test func aChordWhoseModifierIsReleasedFirstStillReleasesItsKey() {
        let pad = Pad()
        pad.view.keyDown(with: pad.key(.keyDown, "c", code: 8, .control))
        pad.view.keyUp(with: pad.key(.keyUp, "c", code: 8))
        #expect(pad.log == ["down c", "up c"])
    }

    @Test func aKeyHeldWhenTheKeyboardGoesElsewhereIsReleased() {
        let pad = Pad()
        pad.pressUpArrow()
        pad.window.makeFirstResponder(nil)
        #expect(pad.log == ["down up", "up up"])
    }

    /// Command-Tab: the view stays first responder of a window without keys.
    @Test func aKeyHeldWhenAnotherWindowTakesTheKeyboardIsReleased() {
        let pad = Pad()
        pad.pressUpArrow()
        NotificationCenter.default.post(name: NSWindow.didResignKeyNotification, object: pad.window)
        #expect(pad.log == ["down up", "up up"])
    }

    // MARK: - The session

    @Test func aFailedStreamStartsAgain() async throws {
        let wires = Wires()
        let session = LiveStreamSession(provider: wires)
        await session.start()
        wires.sink?.onEvent(event: MediaEvent(kind: "lifecycle", json: #"{"kind":"closed"}"#))
        for _ in 0..<400 where session.status == .streaming { try await Task.sleep(for: .milliseconds(5)) }
        #expect(session.status == .failed("the streamed target closed"))
        await session.start()
        #expect(session.status == .streaming)
        #expect(wires.opened.count == 2 && wires.opened[0].isClosed, "the failed transport was left open")
        await session.start()
        #expect(wires.opened.count == 2, "a start while streaming does nothing")
        await session.stop()
    }

    @Test func inputThatNeverLeftIsNotCountedAsSent() async throws {
        let wires = Wires()
        let session = LiveStreamSession(provider: wires)
        await session.start()
        let wire = try #require(wires.opened.first)
        wire.fail(true)
        session.send([.textCommit("a")])
        #expect(session.inputEventsSent == 0)
        #expect(session.inputFailure != nil, "the viewer looks as if the input landed")
        wire.fail(false)
        session.send([.textCommit("b")])
        #expect(session.inputEventsSent == 1 && wire.sent == 1)
        await session.stop()
    }

    // MARK: - The decoder

    private final class Count: @unchecked Sendable {
        private let lock = NSLock()
        private var n = 0
        func add() { lock.withLock { n += 1 } }
        var value: Int { lock.withLock { n } }
    }

    /// A keyframe with no parameter sets, or with ones no decoder takes.
    @Test(arguments: [
        Data([0, 0, 0, 1, 0x65, 1, 2, 3]),
        Data([0, 0, 0, 1, 0x67, 0xFF, 0, 0, 0, 1, 0x68, 0xFF, 0, 0, 0, 1, 0x65, 1, 2, 3]),
    ])
    func aKeyframeThatCannotStartADecoderAsksForAnother(_ unit: Data) {
        let decoder = H264Decoder()
        let asked = Count()
        decoder.onNeedsKeyframe = { asked.add() }
        decoder.decode(payload: unit, descriptor: StreamFrameBacklogTests.descriptor(width: 64, height: 64, sequence: 1))
        #expect(asked.value == 1, "black forever: nobody asked for a keyframe")
        #expect(decoder.decodeFailureCount == 1)
    }
}
#endif
