// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import AppKit
import CoreGraphics
import Cua
import CuaSpacesFFI
import Foundation
import SwiftUI
import Testing
@testable import CuaSpacesTeleport

@Suite(.serialized) @MainActor final class DropZoneTests {
    @Test func testDropZoneRoutesFilesWithoutTeleport() {
        let file = URL(fileURLWithPath: "/tmp/report.pdf")
        XCTAssertEqual(TeleportDropZone.route([file], teleport: nil), .files([file]))
        XCTAssertEqual(TeleportDropZone.route([URL(string: "https://cua.ai")!], teleport: nil), .none)
    }

    @Test func testDropZoneRoutesFilesThroughTheSDKParser() throws {
        let t = try Cua.embedded().teleport()
        let file = URL(fileURLWithPath: "/tmp/report.pdf")
        XCTAssertEqual(TeleportDropZone.route([file], teleport: t), .files([file]))
    }

    /// A window released inside a registered zone commits to that zone's
    /// Space; outside it, nothing commits.
    @Test func testWindowReleasedOverTheZoneCommits() throws {
        let watcher = WindowDragWatcher(teleport: try Cua.embedded().teleport())
        watcher.capturesThumbnails = false
        watcher.registerZone("local:dev") { CGRect(x: 100, y: 100, width: 200, height: 120) }
        XCTAssertEqual(watcher.zone(at: 150, 150), "local:dev")
        XCTAssertNil(watcher.zone(at: 10, 10))

        var commits: [WindowDropState.Commit] = []
        watcher.onCommit = { commits.append($0) }
        let w = TeleportWindow(windowId: 7, pid: 70, appName: "Visual Studio Code", title: "main.rs", bundlePath: nil)
        watcher.handle(TeleportWindowDragEvent(phase: "start", x: 10, y: 10, window: w, app: vscode))
        XCTAssertNil(watcher.state.overId)
        watcher.handle(TeleportWindowDragEvent(phase: "move", x: 150, y: 150, window: nil, app: nil))
        XCTAssertEqual(watcher.state.overId, "local:dev")
        watcher.handle(TeleportWindowDragEvent(phase: "end", x: 150, y: 150, window: nil, app: nil))
        XCTAssertEqual(commits.map(\.targetId), ["local:dev"])

        // A window resized from its left edge over the zone: never a drop.
        watcher.handle(TeleportWindowDragEvent(phase: "start", x: 150, y: 150, window: w, app: vscode,
                                               startFrame: AppLogicalRect(x: 170, y: 100, width: 400, height: 300),
                                               frame: AppLogicalRect(x: 150, y: 100, width: 420, height: 300)))
        XCTAssertFalse(watcher.state.active)
        watcher.handle(TeleportWindowDragEvent(phase: "end", x: 150, y: 150, window: nil, app: nil))
        XCTAssertEqual(commits.count, 1)

        watcher.unregisterZone("local:dev")
        watcher.handle(TeleportWindowDragEvent(phase: "start", x: 150, y: 150, window: w, app: vscode))
        watcher.handle(TeleportWindowDragEvent(phase: "end", x: 150, y: 150, window: nil, app: nil))
        XCTAssertEqual(commits.count, 1)
    }

    /// The drag events reach the main actor a moment after they happen. One
    /// that lands after `stop()` neither commits nor leaves a drag on screen.
    @Test func anEventThatLandsAfterStopIsIgnored() async throws {
        let watcher = WindowDragWatcher(teleport: try Cua.embedded().teleport())
        watcher.capturesThumbnails = false
        watcher.registerZone("local:dev") { CGRect(x: 100, y: 100, width: 200, height: 120) }
        var commits = 0
        watcher.onCommit = { _ in commits += 1 }
        let w = TeleportWindow(windowId: 7, pid: 70, appName: "Visual Studio Code", title: "main.rs", bundlePath: nil)
        let start = TeleportWindowDragEvent(phase: "start", x: 150, y: 150, window: w, app: vscode)
        let end = TeleportWindowDragEvent(phase: "end", x: 150, y: 150, window: nil, app: nil)

        let old = watcher.relay()
        old.onEvent(event: start)
        old.onEvent(event: end)
        old.onEvent(event: start)
        watcher.stop()
        try await Task.sleep(for: .milliseconds(50))
        #expect(commits == 0 && !watcher.state.active)

        // Watching again works.
        let new = watcher.relay()
        new.onEvent(event: start)
        new.onEvent(event: end)
        try await Task.sleep(for: .milliseconds(50))
        #expect(commits == 1)
    }

    /// The pane shows another Space and SwiftUI keeps the zone's view: a
    /// window dropped there goes to the Space on screen, and a zone that is
    /// gone takes nothing.
    @Test func theZoneFollowsTheSpaceItShows() async throws {
        _ = NSApplication.shared
        let watcher = WindowDragWatcher(teleport: try Cua.embedded().teleport())
        watcher.capturesThumbnails = false
        func zone(_ id: String) -> AnyView {
            AnyView(TeleportDropZone(spaceID: id, teleport: nil, watcher: watcher, onFiles: { _ in },
                                     onApp: { _, _ in }, onSendFile: {}, onTeleportApp: {})
                .frame(width: 400, height: 300))
        }
        let window = NSWindow(contentRect: CGRect(x: 100, y: 100, width: 400, height: 300),
                              styleMask: [.borderless], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        let host = NSHostingView(rootView: zone("local:first"))
        window.contentView = host
        defer { window.contentView = nil; window.close() }
        let top = NSScreen.screens.first?.frame.maxY ?? window.frame.maxY
        func under() -> String? { watcher.zone(at: window.frame.midX, top - window.frame.midY) }
        func settle(_ id: String?) async throws {
            for _ in 0..<200 where under() != id {
                host.layoutSubtreeIfNeeded()
                try await Task.sleep(for: .milliseconds(5))
            }
        }
        try await settle("local:first")
        #expect(under() == "local:first")

        host.rootView = zone("local:second")
        try await settle("local:second")
        #expect(under() == "local:second", "a drop here would go to the Space shown before")

        host.rootView = AnyView(EmptyView())
        try await settle(nil)
        #expect(under() == nil)
    }

    /// Two views that swap Spaces: neither removes the other's new zone.
    @Test func aZoneIsRemovedOnlyByItsOwner() throws {
        let watcher = WindowDragWatcher(teleport: try Cua.embedded().teleport())
        let first = NSObject(), second = NSObject()
        watcher.registerZone("local:dev", owner: first) { CGRect(x: 0, y: 0, width: 10, height: 10) }
        watcher.registerZone("local:dev", owner: second) { CGRect(x: 0, y: 0, width: 10, height: 10) }
        watcher.unregisterZone("local:dev", owner: first)
        #expect(watcher.zone(at: 5, 5) == "local:dev")
        watcher.unregisterZone("local:dev", owner: second)
        #expect(watcher.zone(at: 5, 5) == nil)
    }
}
