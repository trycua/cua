// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import AppKit
import CoreVideo
import CuaSpacesFFI
@testable import CuaSpacesMacKit
import Foundation
import SwiftUI
import Testing

/// The preview cover's state (the core's), the auto-connect setting and the
/// one thumbnail store the notch tiles and the cover share.
@MainActor
@Suite("Desktop cover")
struct DesktopCoverTests {
    init() { _ = NSApplication.shared }

    func runningDetail(_ model: AppModel) async throws -> AppSpaceDetail {
        await model.refresh()
        let space = try #require(model.spaces.first { model.detail($0).canStream })
        return model.detail(space)
    }

    @Test func autoConnectIsOnByDefaultAndTheCoverSaysConnecting() async throws {
        let model = ViewModelTests().makeModel()
        #expect(model.settings.autoConnect)
        let detail = try await runningDetail(model)
        let cover = model.cover(detail, requested: false, stream: .noSession)
        #expect(cover.kind == .connecting && cover.text == "Connecting\u{2026}" && cover.openStream)
        #expect(model.cover(detail, requested: false, stream: .streaming).kind == .stream)
    }

    @Test func turnedOffTheCoverWaitsForConnect() async throws {
        let model = ViewModelTests().makeModel()
        await model.loadSettings()
        let general = try #require(model.settingsPage.sections.first { $0.id == "general" })
        let row = try #require(general.rows.first { $0.id == "auto-connect" })
        #expect(row.kind == .toggle && row.label == "Connect to the desktop automatically")
        #expect(row.options.first { $0.id == "on" }?.active == true)
        await model.choose(row: "auto-connect", option: "off")
        #expect(!model.settings.autoConnect)
        // Saved: a new model on the same file reads it back.
        #expect(!appSettingsLoad(path: model.settingsPath).autoConnect)
        let detail = try await runningDetail(model)
        let cover = model.cover(detail, requested: false, stream: .noSession)
        #expect(cover.kind == .connect && cover.button == "Connect" && !cover.openStream)
        // Pressed: open, connecting, then live.
        let pressed = model.cover(detail, requested: true, stream: .noSession)
        #expect(pressed.kind == .connecting && pressed.openStream)
        #expect(model.cover(detail, requested: true, stream: .streaming).kind == .stream)
    }

    /// The transport says streaming as soon as it opens: until a frame
    /// arrives, the cover still says Connecting.
    @Test func connectingLastsUntilTheFirstFrame() {
        typealias R = StreamPhaseReader<EmptyView>
        #expect(R.phase(.streaming, hasFrame: false) == .connecting)
        #expect(R.phase(.streaming, hasFrame: true) == .streaming)
        #expect(R.phase(.idle, hasFrame: false) == .idle)
        #expect(R.phase(.failed("x"), hasFrame: false) == .failed)
    }

    /// A stream that dropped says Reconnecting until its first frame, and
    /// the core's cover says so without a button.
    @Test func aDroppedStreamSaysReconnecting() async throws {
        typealias R = StreamPhaseReader<EmptyView>
        #expect(R.phase(.connecting, hasFrame: false, reconnecting: true) == .reconnecting)
        #expect(R.phase(.streaming, hasFrame: false, reconnecting: true) == .reconnecting)
        #expect(R.phase(.streaming, hasFrame: true, reconnecting: true) == .streaming)
        #expect(R.phase(.failed("x"), hasFrame: false, reconnecting: true) == .failed)
        let model = ViewModelTests().makeModel()
        let detail = try await runningDetail(model)
        let cover = model.cover(detail, requested: false, stream: .reconnecting)
        #expect(cover.kind == .connecting && cover.text == "Reconnecting\u{2026}")
        #expect(cover.button == nil && !cover.openStream && !cover.retry)
    }

    @Test func theNotchAndTheCoverReadOneEntry() async throws {
        let model = ViewModelTests().makeModel()
        #expect(model.thumbnails === model.notch.thumbnails)
        let image = DesktopCoverTests.desktop()
        var asked: [(String, UInt64?)] = []
        model.thumbnails.fetch = { id, maxAge in
            asked.append((id, maxAge))
            return SpaceThumbnailData(image: image.tiffRepresentation!, capturedAt: Date())
        }
        // The notch's refresh fills the entry the cover reads.
        let notchImage = await model.thumbnails.refresh("local:aurora", maxAge: 3)
        #expect(notchImage != nil)
        #expect(model.notch.thumbnails["local:aurora"] === model.thumbnails["local:aurora"])
        #expect(asked.count == 1 && asked[0].0 == "local:aurora" && asked[0].1 == 3_000)
    }

    @Test func theStoreKeepsTheNewestAndForgetsGoneSpaces() async {
        let store = SpaceThumbnails()
        let a = DesktopCoverTests.desktop(), b = DesktopCoverTests.desktop()
        let now = Date()
        store.set("s1", a, at: now)
        // An older capture never replaces a newer one (a stream's last
        // frame is newer than the daemon's cache).
        store.set("s1", b, at: now.addingTimeInterval(-60))
        #expect(store["s1"] === a)
        store.set("s1", b, at: now.addingTimeInterval(1))
        #expect(store["s1"] === b)
        store.set("s2", a)
        store.retain(["s2"])
        #expect(store["s1"] == nil && store["s2"] != nil)
        store["s2"] = nil
        #expect(store.entries.isEmpty)
    }

    /// Answers the test gives by hand, in the order they were asked for.
    @MainActor
    final class Answers {
        private(set) var waiting: [CheckedContinuation<SpaceThumbnailData?, Never>] = []

        func ask() async -> SpaceThumbnailData? { await withCheckedContinuation { waiting.append($0) } }

        /// Until `count` requests wait (bounded).
        func until(_ count: Int) async {
            for _ in 0..<1000 where waiting.count < count { await Task.yield() }
            #expect(waiting.count == count)
        }

        func answer(_ i: Int, width: Int, at: Date) {
            let image = DesktopCoverTests.bitmap(width, 10).tiffRepresentation!
            waiting[i].resume(returning: SpaceThumbnailData(image: image, capturedAt: at))
        }
    }

    /// A deleted Space's picture does not come back with an answer that was
    /// on its way, nor show on a Space made again under the same name.
    @Test func aRemovedSpacesLateAnswerIsDropped() async {
        let store = SpaceThumbnails()
        let answers = Answers()
        store.fetch = { _, _ in await answers.ask() }
        let now = Date()
        let old = Task { await store.refresh("s1", maxAge: 15) }
        await answers.until(1)
        store.remove("s1")
        let next = Task { await store.refresh("s1", maxAge: 15) }
        await answers.until(2)
        guard answers.waiting.count == 2 else {
            answers.answer(0, width: 20, at: now)
            return
        }
        answers.answer(0, width: 20, at: now)
        _ = await old.value
        #expect(store.entries["s1"] == nil, "the old desktop stays gone")
        answers.answer(1, width: 30, at: now.addingTimeInterval(-5))
        #expect(await next.value?.size.width == 30)
    }

    /// The same when the Space left the list before its first image came.
    @Test func aSpaceGoneFromTheListDropsItsLateAnswer() async {
        let store = SpaceThumbnails()
        let answers = Answers()
        store.fetch = { _, _ in await answers.ask() }
        let asked = Task { await store.refresh("s1", maxAge: 15) }
        await answers.until(1)
        store.retain([])
        answers.answer(0, width: 20, at: Date())
        #expect(await asked.value == nil)
        #expect(store.entries.isEmpty)
    }

    /// The page's `maxAgeMs` is any number: one past what the SDK takes is
    /// the most it takes, not a crash.
    @Test func anAgeOfAnySizeIsAsked() async {
        let store = SpaceThumbnails()
        var asked: [UInt64?] = []
        store.fetch = { _, ms in
            asked.append(ms)
            return nil
        }
        for age in [1.5, -3, 1e300, .infinity] { await store.refresh("s1", maxAge: age) }
        #expect(asked == [1500, 0, .max, .max])
    }

    @Test func aSpaceMadeAgainIsWarmedAgain() async {
        let store = SpaceThumbnails()
        var asked: [String] = []
        store.fetch = { id, _ in
            asked.append(id)
            return nil
        }
        await store.warm(["s1"])
        store.remove("s1")
        await store.warm(["s1"])
        store.retain([])
        await store.warm(["s1"])
        #expect(asked == ["s1", "s1", "s1"])
    }

    /// A Space deleted from another computer leaves the list, and its
    /// picture goes with it.
    @Test func aRefreshForgetsThePicturesOfSpacesNoLongerListed() async throws {
        let model = ViewModelTests().makeModel()
        await model.refresh()
        let listed = try #require(model.spaces.first?.id)
        model.thumbnails.set(listed, DesktopCoverTests.bitmap(20, 10))
        model.thumbnails.set("local:gone", DesktopCoverTests.bitmap(20, 10))
        await model.refresh(fresh: true)
        #expect(model.thumbnails.entries["local:gone"] == nil)
        #expect(model.thumbnails.entries[listed] != nil)
    }

    /// The store never holds more than its byte cap, however many Spaces
    /// or refreshes come through: the least recently used image goes first.
    @Test func theStoreStaysWithinItsByteCap() {
        let store = SpaceThumbnails()
        store.byteCap = 4 << 20
        // 640 x 400 x 4 bytes, about 1 MB each.
        let each = SpaceThumbnails.bytes(of: DesktopCoverTests.bitmap(640, 400))
        #expect(each == 640 * 400 * 4)
        for round in 0..<20 {
            for i in 0..<10 {
                store.set("s\(i)", DesktopCoverTests.bitmap(640, 400),
                          at: Date().addingTimeInterval(Double(round)))
                #expect(store.totalBytes <= store.byteCap, "round \(round) Space \(i)")
            }
        }
        #expect(store.entries.count == store.byteCap / each)
        #expect(store.totalBytes == store.entries.values.reduce(0) { $0 + $1.bytes })
        // The newest are kept; a read keeps an image from going next.
        #expect(store["s9"] != nil && store["s0"] == nil)
        _ = store["s6"]
        store.set("s0", DesktopCoverTests.bitmap(640, 400))
        #expect(store["s6"] != nil && store["s7"] == nil)
        store.retain([])
        #expect(store.totalBytes == 0 && store.entries.isEmpty)
    }

    /// A stream's last frame is kept at thumbnail size, not full size.
    @Test func theLastFrameIsKeptAtThumbnailSize() throws {
        var buffer: CVPixelBuffer?
        CVPixelBufferCreate(nil, 2560, 1600, kCVPixelFormatType_32BGRA,
                            [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary, &buffer)
        let frame = try #require(buffer)
        let image = try #require(SpaceThumbnails.image(frame))
        let max = Int(SpaceThumbnails.policy.maxDimension)
        #expect(Int(image.size.width) == max && Int(image.size.height) == max * 1600 / 2560)
    }

    static func bitmap(_ w: Int, _ h: Int) -> NSImage {
        let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: w, pixelsHigh: h, bitsPerSample: 8,
                                   samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                                   colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
        let image = NSImage(size: NSSize(width: w, height: h))
        image.addRepresentation(rep)
        return image
    }

    @Test func warmingAsksTheCacheOncePerSpace() async {
        let store = SpaceThumbnails()
        var asked: [UInt64?] = []
        store.fetch = { _, maxAge in
            asked.append(maxAge)
            return nil
        }
        await store.warm(["s1"])
        await store.warm(["s1"])
        #expect(asked.count == 1, "once per launch")
        #expect(asked == [nil], "any age: the daemon's cache answers at once")
    }

    /// A stand-in desktop for the preview: a wallpaper gradient, a menu bar
    /// and two windows.
    static func desktop(size: NSSize = NSSize(width: 640, height: 400)) -> NSImage {
        NSImage(size: size, flipped: false) { rect in
            NSGradient(colors: [NSColor(calibratedRed: 0.16, green: 0.33, blue: 0.62, alpha: 1),
                                NSColor(calibratedRed: 0.86, green: 0.47, blue: 0.36, alpha: 1)])?
                .draw(in: rect, angle: -60)
            NSColor(white: 0.97, alpha: 0.9).setFill()
            NSRect(x: 0, y: rect.height - 16, width: rect.width, height: 16).fill()
            for (frame, tone) in [(NSRect(x: 60, y: 90, width: 300, height: 220), 0.98),
                                  (NSRect(x: 300, y: 50, width: 260, height: 180), 0.2)] {
                NSColor(white: tone, alpha: 1).setFill()
                NSBezierPath(roundedRect: frame, xRadius: 8, yRadius: 8).fill()
            }
            return true
        }
    }
}
