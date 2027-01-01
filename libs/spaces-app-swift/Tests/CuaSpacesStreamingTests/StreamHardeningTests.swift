// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

#if canImport(AppKit)
import AppKit
import CoreMedia
import CoreVideo
import Cua
import Foundation
import SwiftUI
import Testing
import VideoToolbox
@testable import CuaSpacesStreaming

/// A media session that records what it is sent and whether it was closed.
private final class Media: SpaceStreamSession, @unchecked Sendable {
    private let lock = NSLock()
    private var texts: [String] = []
    private var closes = 0

    init() { super.init(noHandle: NoHandle()) }
    required init(unsafeFromHandle handle: UInt64) { fatalError("not used") }

    var sent: String { lock.withLock { texts.joined(separator: "\n") } }
    var isClosed: Bool { lock.withLock { closes > 0 } }

    override func codec() -> String { "h264" }
    override func mediaSessionId() -> String { "media" }
    override func requestKeyframe() throws {}
    override func sendText(json: String) throws { lock.withLock { texts.append(json) } }
    override func isOpen() -> Bool { !isClosed }
    override func close() async throws -> SpaceStreamStats {
        lock.withLock { closes += 1 }
        return SpaceStreamStats(frames: 0, keyframes: 0, framesDropped: 0, framesGated: 0,
                                keyframeRequests: 0, audioPackets: 0, audioLost: 0, events: 0, malformed: 0)
    }
}

/// One Space: every stream opened on it, and a window list the test can hold.
private final class OneSpace: SpaceStreamSourceProviding, @unchecked Sendable {
    private let lock = NSLock()
    private var medias: [Media] = []
    private var frames: FrameSink?
    private var held: CheckedContinuation<Void, Never>?
    private let holdsWindows: Bool
    private let failsWindows: Bool

    init(holdsWindows: Bool = false, failsWindows: Bool = false) {
        self.holdsWindows = holdsWindows
        self.failsWindows = failsWindows
    }

    var opened: [Media] { lock.withLock { medias } }
    var sink: FrameSink? { lock.withLock { frames } }
    var isListing: Bool { lock.withLock { held != nil } }
    var isStreaming: Bool { opened.contains { !$0.isClosed } }
    func answerWindows() {
        lock.withLock { let c = held; held = nil; return c }?.resume()
    }

    func availableWindows() async throws -> [StreamWindow] {
        if holdsWindows { await withCheckedContinuation { c in lock.withLock { held = c } } }
        if failsWindows { throw StreamError.noStream("the list timed out") }
        return []
    }
    func openSession(_ source: StreamSource, frames: FrameSink, audio: AudioSink?) async throws -> SpaceStreamSession {
        let media = Media()
        lock.withLock { medias.append(media); self.frames = frames }
        return media
    }
    func joinPresence(name: String, color: String?) async throws -> SpacePresence {
        throw StreamError.noStream("no presence in this test")
    }
}

@MainActor
private func eventually(_ what: String, _ cond: @MainActor () -> Bool) async {
    for _ in 0..<600 {
        if cond() { return }
        try? await Task.sleep(for: .milliseconds(5))
    }
    Issue.record("timed out waiting for \(what)")
}

/// A view in an offscreen window (never ordered front, never key).
@MainActor
private final class Stage {
    let window: NSWindow
    let host: NSHostingView<AnyView>

    init(_ root: some View) {
        window = NSWindow(contentRect: CGRect(x: 0, y: 0, width: 640, height: 400),
                          styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        host = NSHostingView(rootView: AnyView(root))
        window.contentView = host
        host.layoutSubtreeIfNeeded()
    }

    func show(_ root: some View) {
        host.rootView = AnyView(root)
        host.layoutSubtreeIfNeeded()
    }

    var stream: LiveStreamInputView? { Self.find(host) }

    func close() { window.contentView = nil; window.close() }

    private static func find(_ v: NSView) -> LiveStreamInputView? {
        if let s = v as? LiveStreamInputView { return s }
        for sub in v.subviews { if let f = find(sub) { return f } }
        return nil
    }
}

/// What a hostile Space, another participant, or SwiftUI reusing a view can
/// do to a stream.
@Suite(.serialized) @MainActor struct StreamHardeningTests {
    init() {
        _ = NSApplication.shared
        StreamPiPController.presentsPanels = false
    }

    private func started() async -> (OneSpace, LiveStreamSession) {
        let space = OneSpace()
        let session = LiveStreamSession(provider: space)
        await session.start()
        return (space, session)
    }

    private func buffer(_ side: Int = 64) throws -> CVPixelBuffer {
        var b: CVPixelBuffer?
        CVPixelBufferCreate(nil, side, side, kCVPixelFormatType_32BGRA,
                            [kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary] as CFDictionary, &b)
        return try #require(b)
    }

    // MARK: - A window list that fails

    /// The menu's list is not the picture: a list that fails leaves a live
    /// stream live (and so its reconnects), and says so beside the menu.
    @Test func aFailedWindowListIsNotTheStreamsFailure() async throws {
        let space = OneSpace(failsWindows: true)
        let session = LiveStreamSession(provider: space)
        await session.start()
        session.ingest(try buffer(), descriptor: StreamFrameBacklogTests.descriptor(width: 64, height: 64, sequence: 1))
        let before = session.status
        await session.refreshWindows()
        #expect(session.status == before)
        #expect(session.windowsFailure?.contains("the list timed out") == true)
        await session.stop()
    }

    /// A screen opens its desktop whether or not the Space lists its windows.
    @Test func aScreenStartsWithoutAWindowList() async {
        let space = OneSpace(failsWindows: true)
        let session = LiveStreamSession(provider: space)
        await session.screenAppeared(as: nil)
        #expect(space.isStreaming)
        await session.stop()
    }

    // MARK: - A view reused for another session

    /// The pane shows another Space: clicks, keys and the clipboard go to
    /// that one, and a button held on the first is released there.
    @Test func inputFollowsTheSessionOnScreen() async throws {
        let (first, a) = await started()
        let (second, b) = await started()
        a.ingest(try buffer(), descriptor: StreamFrameBacklogTests.descriptor(width: 64, height: 64, sequence: 1))
        let stage = Stage(LiveStreamView(session: a))
        defer { stage.close() }
        let view = try #require(stage.stream)
        #expect(a.presentation.presenterCount == 1)
        let middle = view.convert(CGPoint(x: view.bounds.midX, y: view.bounds.midY), to: nil)
        view.mouseDown(with: try #require(NSEvent.mouseEvent(
            with: .leftMouseDown, location: middle, modifierFlags: [], timestamp: 0,
            windowNumber: stage.window.windowNumber, context: nil, eventNumber: 0, clickCount: 1, pressure: 1)))
        #expect(first.opened[0].sent.contains(#""phase":"down""#))

        stage.show(LiveStreamView(session: b))
        await eventually("the second session on screen") { b.presentation.framesPresented > 0 }
        #expect(stage.stream === view, "SwiftUI kept the view, which is the case under test")
        view.onInput?([.textCommit("for-the-second")])
        view.onPaste?([.textCommit("pasted-in-the-second")], "clipboard")
        await eventually("the paste") { second.opened[0].sent.contains("pasted-in-the-second") }
        #expect(second.opened[0].sent.contains("for-the-second"))
        #expect(!first.opened[0].sent.contains("the-second"), "typed into the Space that is not on screen")
        #expect(first.opened[0].sent.contains(#""phase":"up""#), "the held button is released where it was pressed")
        #expect(a.presentation.presenterCount == 0 && b.presentation.presenterCount == 1)
        await a.stop()
        await b.stop()
    }

    @Test func aScreenGivenAnotherSessionStartsItAndStopsTheOld() async throws {
        let first = OneSpace(), second = OneSpace()
        let a = LiveStreamSession(provider: first), b = LiveStreamSession(provider: second)
        let stage = Stage(SpaceScreenView(session: a))
        defer { stage.close() }
        await eventually("the first stream") { first.isStreaming }
        stage.show(SpaceScreenView(session: b))
        await eventually("the second stream") { second.isStreaming }
        await eventually("the first to stop") { !first.isStreaming }
        #expect(a.status == .idle)
        stage.show(EmptyView())
        await eventually("the second to stop") { !second.isStreaming }
    }

    // MARK: - Streams nobody looks at

    /// The view goes away while the window list is still on its way.
    @Test func aScreenThatLeftBeforeItsStreamOpenedOpensNone() async throws {
        let space = OneSpace(holdsWindows: true)
        let session = LiveStreamSession(provider: space)
        let stage = Stage(SpaceScreenView(session: session))
        defer { stage.close() }
        await eventually("the window list") { space.isListing }
        stage.show(EmptyView())
        try await Task.sleep(for: .milliseconds(100))
        space.answerWindows()
        try await Task.sleep(for: .milliseconds(300))
        #expect(space.opened.isEmpty, "a stream opened for a view that is gone")
        #expect(session.status == .idle)
        await session.stop()
    }

    /// The panel outlives the view that opened it, and closing it then stops
    /// the stream.
    @Test func aPopOutLeftOnItsOwnStopsTheStreamWhenItCloses() async throws {
        let space = OneSpace()
        let session = LiveStreamSession(provider: space)
        let stage = Stage(SpaceScreenView(session: session))
        defer { stage.close() }
        await eventually("the stream") { space.isStreaming }
        var controller: StreamPiPController? = StreamPiPController()
        controller?.popOut(session: session)
        weak var panel: NSWindow?
        panel = controller?.window
        controller = nil
        stage.show(EmptyView())
        try await Task.sleep(for: .milliseconds(200))
        #expect(space.isStreaming, "popped out, it plays on")
        let open = try #require(panel, "the panel went away and left the stream running")
        open.close()
        await eventually("the stream to stop") { !space.isStreaming }
        #expect(!session.isPoppedOut && session.status == .idle)
    }

    /// Popped out, but its view is back: closing the panel hands the stream
    /// to the view.
    @Test func aPopOutWhoseViewIsThereNeverStopsTheStream() async throws {
        let space = OneSpace()
        let session = LiveStreamSession(provider: space)
        let stage = Stage(SpaceScreenView(session: session))
        defer { stage.close() }
        await eventually("the stream") { space.isStreaming }
        StreamPiPController().popOut(session: session)
        stage.show(EmptyView())
        try await Task.sleep(for: .milliseconds(100))
        stage.show(SpaceScreenView(session: session))
        try await Task.sleep(for: .milliseconds(100))
        try #require(StreamPiPController.presenting(session)).popIn()
        try await Task.sleep(for: .milliseconds(200))
        #expect(space.isStreaming && !session.isPoppedOut)
        #expect(StreamPiPController.presenting(session) == nil)
        await session.stop()
    }

    @Test func oneControllerNeverMarksTwoSessionsPoppedOut() async throws {
        let (_, a) = await started()
        let (_, b) = await started()
        let controller = StreamPiPController()
        controller.popOut(session: a)
        controller.popOut(session: b)
        #expect(!a.isPoppedOut && b.isPoppedOut && controller.session === b)
        controller.popIn()
        #expect(!b.isPoppedOut)
        await a.stop()
        await b.stop()
    }

    /// A reader slower than the stream holds one frame, not all of them.
    @Test func aSlowReaderOfFramesHoldsOnlyTheNewest() async throws {
        let (_, session) = await started()
        let frames = Viewer(session: session).frames
        var newest: CVPixelBuffer?
        for i in 1...8 {
            let next = try buffer()
            session.ingest(next, descriptor: StreamFrameBacklogTests.descriptor(width: 64, height: 64,
                                                                                sequence: UInt64(i)))
            newest = next
            try await Task.sleep(for: .milliseconds(40))
        }
        var reader = frames.makeAsyncIterator()
        let got = await reader.next()
        #expect(got === newest, "an old frame was waiting")
        await session.stop()
    }

    // MARK: - Numbers from the Space

    /// The capture time is the sender's: any UInt64.
    @Test func aCaptureTimePastInt64IsNotACrash() throws {
        var format: CMFormatDescription?
        CMVideoFormatDescriptionCreate(allocator: nil, codecType: kCMVideoCodecType_H264, width: 64, height: 64,
                                       extensions: nil, formatDescriptionOut: &format)
        let block = try #require(H264Decoder.makeAVCCBlockBuffer(from: [Data([0x65, 1, 2, 3])]))
        let description = try #require(format)
        let sample = try #require(H264Decoder.makeSampleBuffer(
            blockBuffer: block, formatDescription: description, timestampMicroseconds: .max))
        #expect(CMSampleBufferGetPresentationTimeStamp(sample).value == Int64.max)
    }

    /// A size no surface has is ignored; the last good one stays.
    @Test(arguments: ["1e-307", "1e300", "-5", "0"])
    func aSurfaceSizeNoDisplayHasIsIgnored(_ side: String) async throws {
        let (space, session) = await started()
        func resize(_ w: String, _ h: String) {
            space.sink?.onEvent(event: MediaEvent(kind: "lifecycle", json:
                #"{"kind":"resized","geometry":{"width_px":\#(w),"height_px":\#(h)}}"#))
        }
        resize("1280", "800")
        await eventually("the size") { session.surfaceSize == CGSize(width: 1280, height: 800) }
        let stage = Stage(LiveStreamView(session: session))
        defer { stage.close() }
        resize(side, side)
        try await Task.sleep(for: .milliseconds(100))
        stage.host.layoutSubtreeIfNeeded()
        #expect(session.surfaceSize == CGSize(width: 1280, height: 800))
        #expect(Viewer(session: session).snapshot.evidenceLine.contains("1280x800"))
        await session.stop()
    }

    @Test func geometryOfAnImpossibleSurfaceIsNotDrawn() {
        for side in [1e-307, 1e300, CGFloat.infinity, .nan] {
            let g = StreamGeometry(surfaceSize: CGSize(width: side, height: side),
                                   viewSize: CGSize(width: 640, height: 400))
            #expect(!g.isUsable && g.contentRect == .zero)
            #expect(StreamPiPController.aspect(of: g.surfaceSize) == 1.6)
        }
        #expect(StreamPiPController.aspect(of: CGSize(width: 1, height: 60_000)) == 0.1)
    }

    // MARK: - The decoder

    private final class Token: Sendable {
        let gone: DispatchSemaphore
        init(_ gone: DispatchSemaphore) { self.gone = gone }
        deinit { gone.signal() }
    }

    /// The last reference to a decoder goes away while a frame is being
    /// delivered: it must not wait for that delivery from inside it.
    @Test func aDecoderReleasedDuringADeliveryIsFreed() async throws {
        let frame = try await Task.detached { try Self.keyframe() }.value
        let descriptor = StreamFrameBacklogTests.descriptor(width: 64, height: 64, sequence: 1)
        let inside = DispatchSemaphore(value: 0), leave = DispatchSemaphore(value: 0)
        let gone = DispatchSemaphore(value: 0)
        let freed = await withCheckedContinuation { (done: CheckedContinuation<Bool, Never>) in
            DispatchQueue.global().async {
                var decoder: H264Decoder? = H264Decoder()
                let token = Token(gone)
                decoder?.onFrame = { [token] _, _ in
                    _ = token
                    inside.signal()
                    _ = leave.wait(timeout: .now() + 5)
                }
                decoder?.decode(payload: frame, descriptor: descriptor)
                guard inside.wait(timeout: .now() + 5) == .success else { return done.resume(returning: false) }
                DispatchQueue.global().asyncAfter(deadline: .now() + 0.2) { leave.signal() }
                decoder = nil
                DispatchQueue.global().async {
                    done.resume(returning: gone.wait(timeout: .now() + 5) == .success)
                }
            }
        }
        #expect(freed, "the decoder waits for itself, on VideoToolbox's thread, forever")
    }

    private final class Encoded: @unchecked Sendable { var sample: CMSampleBuffer? }

    /// One real H.264 keyframe, as the Annex B access unit a Space sends.
    /// Off the main actor: starting the encoder takes long enough to hold up
    /// the other suites' timing.
    private nonisolated static func keyframe() throws -> Data {
        var session: VTCompressionSession?
        VTCompressionSessionCreate(allocator: nil, width: 64, height: 64, codecType: kCMVideoCodecType_H264,
                                   encoderSpecification: nil, imageBufferAttributes: nil,
                                   compressedDataAllocator: nil, outputCallback: nil, refcon: nil,
                                   compressionSessionOut: &session)
        let encoder = try #require(session)
        var picture: CVPixelBuffer?
        CVPixelBufferCreate(nil, 64, 64, kCVPixelFormatType_32BGRA, nil, &picture)
        let out = Encoded()
        VTCompressionSessionEncodeFrame(encoder, imageBuffer: try #require(picture), presentationTimeStamp: .zero,
                                        duration: .invalid, frameProperties: nil, infoFlagsOut: nil) { _, _, s in
            out.sample = s
        }
        VTCompressionSessionCompleteFrames(encoder, untilPresentationTimeStamp: .invalid)
        let sample = try #require(out.sample)
        let format = try #require(CMSampleBufferGetFormatDescription(sample))
        var unit = Data()
        for i in 0..<2 {
            var bytes: UnsafePointer<UInt8>?
            var size = 0
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                format, parameterSetIndex: i, parameterSetPointerOut: &bytes, parameterSetSizeOut: &size,
                parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil)
            unit += Data([0, 0, 0, 1]) + Data(bytes: try #require(bytes), count: size)
        }
        let block = try #require(CMSampleBufferGetDataBuffer(sample))
        var avcc = Data(count: CMBlockBufferGetDataLength(block))
        avcc.withUnsafeMutableBytes {
            _ = CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: $0.count, destination: $0.baseAddress!)
        }
        while avcc.count > 4 {
            let size = avcc.prefix(4).reduce(0) { $0 << 8 | Int($1) }
            unit += Data([0, 0, 0, 1]) + avcc.dropFirst(4).prefix(size)
            avcc = Data(avcc.dropFirst(4 + size))
        }
        return unit
    }
}
#endif
