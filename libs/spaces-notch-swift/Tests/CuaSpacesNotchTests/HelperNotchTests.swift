// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import AppKit
@testable import CuaSpacesNotchHelper
@testable import CuaSpacesNotchUI
import Foundation
import Testing

/// The helper's surface: Electron's state in, the views' input out.
@MainActor
@Suite("Helper notch")
struct HelperNotchTests {
    final class Sink {
        var messages: [HelperMessage] = []
    }

    /// A notch without a panel, greeted with the fixture's hello.
    func notch() throws -> (HelperNotch, Sink) {
        let sink = Sink()
        let n = HelperNotch(emit: { sink.messages.append($0) })
        n.makesPanel = false
        let lines = try Fixtures.lines("host-messages.jsonl")
        #expect(n.receive(try HostMessage.decode(lines[0])))
        return (n, sink)
    }

    func fixtureState() throws -> HostState {
        guard case .state(let s) = try HostMessage.decode(try Fixtures.lines("host-messages.jsonl")[1]) else {
            throw CancellationError()
        }
        return s
    }

    @Test func helloTakesTheCoresMotionAndAnswersWithHelloAndTheScreens() throws {
        let (n, sink) = try notch()
        #expect(n.greeted)
        #expect(n.motion.hoverDwellMs == 300 && n.radii.open.top == 19)
        guard case .hello(let v, let pid)? = sink.messages.first else { Issue.record("no hello"); return }
        #expect(v == NotchProtocol.version && pid == ProcessInfo.processInfo.processIdentifier)
        guard case .screens? = sink.messages.dropFirst().first else { Issue.record("no screens"); return }
        #expect(sink.messages.count == 2)
    }

    @Test func anotherProtocolVersionIsRefused() {
        let sink = Sink()
        let n = HelperNotch(emit: { sink.messages.append($0) })
        n.makesPanel = false
        let motion = HelperNotch.unsetMotion
        let radii = NotchData.RadiiPair(closed: .init(top: 6, bottom: 14), open: .init(top: 19, bottom: 24))
        #expect(!n.receive(.hello(version: 2, motion: motion, radii: radii)))
        #expect(!n.greeted)
        #expect(sink.messages == [.error(message: "Electron speaks notch protocol 2; this helper speaks 1")])
    }

    /// The state maps onto what the views read: the view, the search text,
    /// the geometry (the layout's stage), the icons and the forced look.
    @Test func theStateIsWhatTheViewsRead() throws {
        let (n, _) = try notch()
        let s = try fixtureState()
        #expect(n.receive(.state(s)))
        #expect(n.view == s.view)
        #expect(n.query == "au")
        #expect(n.layout == s.layout)
        #expect(n.geometry == NotchGeometry(s.layout!))
        #expect(n.geometry.stage == CGSize(width: 680, height: 296))
        #expect(n.geometry.notch == CGSize(width: 192, height: 32))
        #expect(n.geometry.notchStyle)
        #expect(n.osIcon("apple") == NotchData.OsIcon(symbol: "apple.logo", svg: nil))
        #expect(n.osIcon("windows") == nil)
        #expect(n.highlight == NotchHighlight(.tile("local:aurora"), pressed: true))
        #expect(n.shown && n.dragging)
        // Without a layout the geometry stays (Electron sends one per screen
        // report).
        var later = s
        later.layout = nil
        later.view.phase = .closed
        #expect(n.receive(.state(later)))
        #expect(n.view.phase == .closed)
        #expect(n.geometry.stage == CGSize(width: 680, height: 296))
    }

    /// On a screen without a notch the helper draws the glass panel, and
    /// its search sits inside it: the hover fill clears the rounded corner
    /// and is as far from the top edge as from the side, whatever the menu
    /// bar's height (#4644, the SwiftUI app's `searchFillClearsThePanelCorner`).
    @Test func theGlassPanelsSearchStaysInsideThePanel() throws {
        let (n, _) = try notch()
        var s = try fixtureState()
        let margin: CGFloat = 4
        for menuBar in [24.0, 0.0, 30.0] {
            s.layout?.hasNotch = false
            s.layout?.notchStyle = false
            s.layout?.notch.height = menuBar
            #expect(n.receive(.state(s)))
            let g = n.geometry
            #expect(!g.notchStyle)
            let fill = g.searchFill(side: g.side(radii: n.radii), width: 120)
            let outline = NotchSurfaceShape(notchStyle: false, top: n.radii.open.top, bottom: n.radii.open.bottom,
                                             corner: g.glassCorner(open: true))
                .path(in: CGRect(origin: .zero, size: g.open))
            let c = NotchGeometry.searchCorner
            let center = CGPoint(x: fill.minX + c, y: fill.minY + c)
            for deg in stride(from: 180.0, through: 270.0, by: 5.0) {
                let a = deg * .pi / 180
                let p = CGPoint(x: center.x + (c + margin) * cos(a), y: center.y + (c + margin) * sin(a))
                #expect(outline.contains(p), "menu bar \(menuBar): \(p) outside the panel")
            }
            #expect(fill.minY == fill.minX, "as far from the top as from the side (\(fill))")
        }
    }

    /// The panel is up whenever the notch shows, before (or without) a
    /// layout, as the SwiftUI app's `NotchController.show()` keeps its panel;
    /// a layout that comes later only sizes it.
    @Test func aShownNotchKeepsItsPanelWithoutALayout() throws {
        let (n, _) = try notch()
        var s = try fixtureState()
        let layout = s.layout
        s.layout = nil
        #expect(n.receive(.state(s)))
        #expect(n.panelUp)
        s.layout = layout
        #expect(n.receive(.state(s)))
        #expect(n.panelUp && n.layout == layout)
        s.shown = false
        #expect(n.receive(.state(s)))
        #expect(!n.panelUp)
        s.shown = true
        #expect(n.receive(.state(s)))
        #expect(n.panelUp)
    }

    /// Nothing is drawn before hello: the core's motion is not known yet.
    @Test func noPanelBeforeHello() throws {
        let n = HelperNotch(emit: { _ in })
        n.makesPanel = false
        #expect(n.receive(.state(try fixtureState())))
        #expect(!n.panelUp)
    }

    @Test func thumbnailsAndTheGhostDecodeAndClear() throws {
        let (n, _) = try notch()
        let lines = try Fixtures.lines("host-messages.jsonl")
        #expect(n.receive(try HostMessage.decode(lines[2])))
        #expect(n.thumbnail("local:aurora")?.size == NSSize(width: 1, height: 1))
        #expect(n.receive(.thumbnail(spaceId: "local:aurora", image: nil)))
        #expect(n.thumbnail("local:aurora") == nil)
        let png = Data(base64Encoded: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
        #expect(n.receive(.ghost(image: png)))
        #expect(n.ghost != nil)
        #expect(n.receive(.ghost(image: nil)))
        #expect(n.ghost == nil)
        #expect(!n.receive(.quit))
    }

    /// A deleted Space's screenshot is dropped with it, so a later Space with
    /// the same id never shows it. A view that does not list every Space
    /// (closed, or narrowed by a search) drops nothing.
    @Test func aDeletedSpacesThumbnailIsForgotten() throws {
        let (n, _) = try notch()
        let thumbnail = try HostMessage.decode(try Fixtures.lines("host-messages.jsonl")[2])
        let all = try fixtureState()
        #expect(n.receive(.state(all)))
        #expect(n.receive(thumbnail))

        var closed = all
        closed.view.phase = .closed
        closed.view.tiles = []
        closed.view.dropMode = false
        closed.view.header = nil
        #expect(n.receive(.state(closed)))
        #expect(n.thumbnail("local:aurora") != nil)

        var searched = all
        searched.view.dropMode = false
        searched.view.header?.query = "build"
        searched.view.tiles.removeAll { $0.id == "local:aurora" }
        #expect(n.receive(.state(searched)))
        #expect(n.thumbnail("local:aurora") != nil)

        var deleted = searched
        deleted.view.header?.query = ""
        #expect(n.receive(.state(deleted)))
        #expect(n.thumbnail("local:aurora") == nil)
        #expect(n.receive(.state(all)))
        #expect(n.thumbnail("local:aurora") == nil)

        // While something is dragged the whole list shows, whatever was typed.
        #expect(n.receive(thumbnail))
        deleted.view.dropMode = true
        deleted.view.header?.query = "build"
        #expect(n.receive(.state(deleted)))
        #expect(n.thumbnail("local:aurora") == nil)
    }

    /// Input goes to the core as events; clicks become actions.
    @Test func inputBecomesEventsAndActions() throws {
        let (n, sink) = try notch()
        sink.messages = []
        n.send(.hoverEnter)
        n.send(.dropTargeted(targeted: true))
        n.openSpace("local:aurora")
        n.run(.list)
        n.run(.settings)
        n.openAccess()
        n.dismissAccess()
        n.openPermissionSettings(pane: "accessibility")
        n.drop([URL(fileURLWithPath: "/Applications/Notes.app"), URL(fileURLWithPath: "/tmp/a b.txt")], on: "local:aurora")
        n.stageChanged(open: true)
        n.stageChanged(open: false)
        #expect(sink.messages == [
            .event(.hoverEnter),
            .event(.dropTargeted(targeted: true)),
            .action(.openSpace(spaceId: "local:aurora")),
            .event(.dismiss), .action(.openMain),
            .event(.dismiss), .action(.openSettings),
            .action(.openAccess),
            .action(.dismissAccess),
            .action(.openPermissionSettings(pane: "accessibility")),
            .action(.drop(spaceId: "local:aurora", paths: ["/Applications/Notes.app", "/tmp/a b.txt"])),
            .stage(open: true),
            .stage(open: false),
        ])
    }

    /// Typing runs ahead of the core: an echo of an older search text never
    /// undoes newer typing, but the core clearing it wins.
    @Test func theSearchTextIsNotUndoneByALateEcho() throws {
        let (n, sink) = try notch()
        var s = try fixtureState()
        s.query = ""
        n.receive(.state(s))
        sink.messages = []
        n.search("a")
        n.search("ab")
        n.search("ab")
        #expect(sink.messages == [.event(.search(query: "a")), .event(.search(query: "ab"))])
        s.query = "a"
        n.receive(.state(s))
        #expect(n.query == "ab", "the echo of \"a\" arrives after \"ab\" was typed")
        s.query = "ab"
        n.receive(.state(s))
        #expect(n.query == "ab")
        s.query = ""
        n.receive(.state(s))
        #expect(n.query == "", "the core cleared it (the panel closed)")
    }

    /// Other state can change before the core receives the next search.
    @Test(arguments: ["", "a"])
    func aRepeatedSearchEchoDoesNotUndoNewerTyping(older: String) throws {
        let (n, sink) = try notch()
        var s = try fixtureState()
        s.query = ""
        n.receive(.state(s))
        sink.messages = []
        if !older.isEmpty { n.search(older) }
        n.search("ab")
        s.query = older
        n.receive(.state(s))
        #expect(n.query == "ab")
        s.dragging.toggle()
        n.receive(.state(s))
        #expect(n.query == "ab")
        #expect(n.dragging == s.dragging, "the rest of the repeated state still applies")
        s.query = "ab"
        n.receive(.state(s))
        #expect(n.query == "ab")
        let searches = older.isEmpty ? ["ab"] : [older, "ab"]
        #expect(sink.messages == searches.map { .event(.search(query: $0)) }, "receiving state never emits typing")
    }

    @Test func theCoreCanClearTheSearchWhileTypingIsInFlight() throws {
        let (n, _) = try notch()
        var s = try fixtureState()
        s.query = "a"
        n.receive(.state(s))
        n.search("ab")
        s.query = ""
        n.receive(.state(s))
        #expect(n.query == "", "Escape clears the search while the panel stays open")
        n.search("c")
        s.query = "c"
        n.receive(.state(s))
        #expect(n.query == "c")
    }

    /// Closing wins over both an unchanged empty state and an echo of a
    /// pending backspace to empty.
    @Test(arguments: ["", "a"])
    func closingThePanelClearsAnUnacknowledgedSearch(initial: String) throws {
        let (n, _) = try notch()
        var s = try fixtureState()
        s.query = initial
        n.receive(.state(s))
        n.search("")
        n.search("ab")
        s.query = ""
        s.view.phase = .closed
        n.receive(.state(s))
        #expect(n.query == "")
        s.view.phase = .tiles
        n.receive(.state(s))
        #expect(n.query == "", "reopening starts with the core's cleared search")
    }

    @Test func backspacingToAnEarlierSearchStillAcknowledgesNewTyping() throws {
        let (n, _) = try notch()
        var s = try fixtureState()
        s.query = "a"
        n.receive(.state(s))
        n.search("ab")
        n.search("a")
        n.search("ac")
        for echo in ["a", "ab", "ab", "a", "a", "ac"] {
            s.query = echo
            n.receive(.state(s))
            #expect(n.query == "ac")
        }
        s.query = ""
        n.receive(.state(s))
        #expect(n.query == "")
    }

    /// A window dragged over the app's own window: the window under the
    /// dragged one at that point goes back with the request's id.
    @Test func windowUnderIsAnsweredWithTheRequestsId() throws {
        let (n, sink) = try notch()
        var asked: (Double, Double, Int?)?
        n.windowUnder = { x, y, below in
            asked = (x, y, below)
            return x < 1000 ? 4242 : nil
        }
        sink.messages = []
        #expect(n.receive(.windowUnder(id: 7, x: 640.5, y: 412, below: 5120)))
        #expect(n.receive(.windowUnder(id: 8, x: 2000, y: 10, below: nil)))
        #expect(sink.messages == [.windowUnder(id: 7, window: 4242), .windowUnder(id: 8, window: nil)])
        #expect(asked?.0 == 2000 && asked?.2 == nil)
    }

    /// A panel that never goes on screen.
    final class OffscreenPanel: NotchPanel {
        var key = false
        var onScreen = false
        override var isKeyWindow: Bool { key }
        override func makeKey() { key = true }
        override func orderFrontRegardless() { onScreen = true }
        override func orderOut(_ sender: Any?) {
            onScreen = false
            key = false
        }
    }

    final class Clicks {
        var handler: (@MainActor () -> Void)?
    }

    /// A notch with an offscreen panel and hand-made clicks in other apps.
    func panelNotch() throws -> (HelperNotch, Sink, OffscreenPanel, Clicks) {
        let sink = Sink()
        let panel = OffscreenPanel()
        let clicks = Clicks()
        let n = HelperNotch(emit: { sink.messages.append($0) })
        n.newPanel = { panel }
        n.watchClicks = { clicks.handler = $0; return clicks }
        n.unwatchClicks = { _ in clicks.handler = nil }
        #expect(n.receive(try HostMessage.decode(try Fixtures.lines("host-messages.jsonl")[0])))
        return (n, sink, panel, clicks)
    }

    /// The fixture's state, far from any real pointer.
    func farState(_ phase: NotchData.Phase) throws -> HostState {
        var s = try fixtureState()
        s.view.phase = phase
        s.dragging = false
        s.layout?.stageFrame = .init(x: -90_000, y: -90_000, width: 680, height: 296)
        return s
    }

    /// Electron restarts a crashed helper and sends the open state first: the
    /// view starts open and never steps there, yet a click outside closes it.
    @Test func aNotchThatStartsOpenIsDismissedByAClickOutside() throws {
        let (n, sink, _, clicks) = try panelNotch()
        n.receive(.state(try farState(.tiles)))
        sink.messages = []
        clicks.handler?()
        #expect(sink.messages == [.event(.dismiss)])
        n.receive(.state(try farState(.closed)))
        #expect(clicks.handler == nil, "closed: clicks are no longer watched")
        n.receive(.state(try farState(.tiles)))
        #expect(clicks.handler != nil)
        var hidden = try farState(.tiles)
        hidden.shown = false
        n.receive(.state(hidden))
        #expect(clicks.handler == nil, "hidden: clicks are no longer watched")
    }

    /// The search made the panel key; closed, it must not keep swallowing
    /// what is typed into the app in front.
    @Test func closingGivesTheKeyboardBackAndKeepsThePanelUp() throws {
        let (n, _, panel, _) = try panelNotch()
        n.receive(.state(try farState(.tiles)))
        n.takeKeyboard()
        var searching = try farState(.tiles)
        searching.query = "a"
        n.receive(.state(searching))
        #expect(panel.isKeyWindow, "still open: the search keeps the keyboard")
        n.receive(.state(try farState(.closed)))
        #expect(!panel.isKeyWindow)
        #expect(panel.onScreen)
    }

    /// The system moves the panel as a display goes and comes back. The
    /// screens are the same again, so Electron sends no new layout.
    @Test func thePanelReturnsToItsLayoutAfterADisplayChange() throws {
        let (n, _, panel, _) = try panelNotch()
        n.receive(.state(try farState(.closed)))
        let placed = NSRect(x: -90_000, y: -90_000, width: 680, height: 296)
        #expect(panel.frame == placed)
        panel.setFrame(NSRect(x: -80_000, y: -80_000, width: 680, height: 296), display: false)
        NotificationCenter.default.post(name: NSApplication.didChangeScreenParametersNotification, object: nil)
        #expect(panel.frame == placed)
    }

    /// A link's path is not a file the person dropped.
    @Test func onlyFilesAreDroppedOnATile() throws {
        let (n, sink) = try notch()
        let tile = try fixtureState().view.tiles[0]
        let link = try #require(URL(string: "https://example.com/etc/hosts"))
        let file = URL(fileURLWithPath: "/tmp/a b.txt")
        sink.messages = []
        #expect(!n.accept([link], on: tile))
        #expect(sink.messages.isEmpty)
        #expect(n.accept([link, file], on: tile))
        #expect(sink.messages == [.action(.drop(spaceId: "local:aurora", paths: ["/tmp/a b.txt"]))])
        var closed = tile
        closed.dropTarget = false
        #expect(!n.accept([file], on: closed))
    }

    @Test func theSelftestPasses() {
        #expect(NotchHelperRunner.selftest() == 0)
    }
}
