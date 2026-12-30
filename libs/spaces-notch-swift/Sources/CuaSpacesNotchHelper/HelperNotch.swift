// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import AppKit
import CuaSpacesNotchUI
import Observation
import SwiftUI

/// The helper's notch: the shared views' surface over the notch protocol.
/// Electron's core decides everything (the view, the layout, timing); this
/// holds the latest state, owns the panel and turns input into messages.
@MainActor
@Observable
public final class HelperNotch: NotchSurface {
    public private(set) var view: NotchData.View = .empty
    public private(set) var query = ""
    public private(set) var geometry = NotchGeometry(HelperNotch.unplaced)
    public private(set) var motion = HelperNotch.unsetMotion
    public private(set) var radii = NotchData.RadiiPair(closed: .init(top: 0, bottom: 0), open: .init(top: 0, bottom: 0))
    public private(set) var highlight: NotchHighlight?
    public private(set) var ghost: NSImage?
    /// Latest thumbnail per Space id.
    public private(set) var thumbnails: [String: NSImage] = [:]
    /// The layout for the notch screen (none until Electron sent one).
    @ObservationIgnored public private(set) var layout: NotchData.Layout?
    /// Whether the notch shows (the setting).
    @ObservationIgnored public private(set) var shown = false
    /// A window drag runs (a click outside then does not dismiss).
    @ObservationIgnored public private(set) var dragging = false
    /// Hello came (motion and radii are the core's).
    @ObservationIgnored public private(set) var greeted = false
    /// The panel is up: made and ordered front (with `makesPanel` off, it
    /// would be). It is up whenever the notch shows, laid out or not, as the
    /// SwiftUI app's `NotchController.show()` keeps its panel.
    @ObservationIgnored public private(set) var panelUp = false
    @ObservationIgnored private var icons: [String: NotchData.OsIcon] = [:]
    /// Search texts sent and not yet echoed by a state, oldest first: a
    /// state carrying an older one never undoes newer typing.
    @ObservationIgnored private var sentQueries: [String] = []
    /// The last text from the core: another state with it is not a new echo.
    @ObservationIgnored private var hostQuery = ""
    @ObservationIgnored private let emit: (HelperMessage) -> Void
    @ObservationIgnored private var panel: NotchPanel?
    @ObservationIgnored private var outsideClick: Any?
    @ObservationIgnored private var observers: [NSObjectProtocol] = []
    /// Tests and `--selftest` turn this off so nothing goes on screen.
    @ObservationIgnored public var makesPanel = true
    /// Makes the panel; tests make one that never goes on screen.
    @ObservationIgnored var newPanel: () -> NotchPanel = { NotchPanel() }
    /// Watches clicks in other apps, and stops. Observes only: the click
    /// still reaches the app under it. Tests set their own.
    @ObservationIgnored var watchClicks: (@escaping @MainActor () -> Void) -> Any? = { clicked in
        NSEvent.addGlobalMonitorForEvents(matching: [.leftMouseDown, .rightMouseDown]) { _ in
            MainActor.assumeIsolated { clicked() }
        }
    }
    @ObservationIgnored var unwatchClicks: (Any) -> Void = { NSEvent.removeMonitor($0) }
    /// The window at a global top-left point under window `below` (any
    /// app's; the system's hit test, as the SwiftUI app's
    /// `SidebarDropTargets.windowUnder`). Tests set their own.
    @ObservationIgnored public var windowUnder: (Double, Double, Int?) -> Int? = { x, y, below in
        let primaryTop = NSScreen.screens.first?.frame.maxY ?? 0
        let n = NSWindow.windowNumber(at: NSPoint(x: x, y: primaryTop - y), belowWindowWithWindowNumber: below ?? 0)
        return n > 0 ? n : nil
    }

    public init(emit: @escaping (HelperMessage) -> Void) {
        self.emit = emit
    }

    /// The panel's window (tests).
    public var window: NSWindow? { panel }

    /// Applies one message from Electron; false for `quit`.
    @discardableResult
    public func receive(_ message: HostMessage) -> Bool {
        switch message {
        case .hello(let version, let motion, let radii):
            guard version == NotchProtocol.version else {
                emit(.error(message: "Electron speaks notch protocol \(version); this helper speaks \(NotchProtocol.version)"))
                return false
            }
            self.motion = motion
            self.radii = radii
            greeted = true
            emit(.hello(version: NotchProtocol.version, pid: ProcessInfo.processInfo.processIdentifier))
            reportScreens()
            // A screen that comes later (or the first, read before the app
            // finished launching) is reported then, panel or not.
            if makesPanel { watchScreens() }
        case .state(let s):
            icons = s.icons
            if s.view != view { view = s.view }
            forgetGoneSpaces()
            acceptQuery(s.query)
            highlight = s.highlight.flatMap { NotchHighlight.parse($0, firstTile: s.view.tiles.first(where: \.dropTarget)?.id) }
            dragging = s.dragging
            if let layout = s.layout { apply(layout) }
            if s.shown != shown || s.shown != panelUp { setShown(s.shown) }
            followPhase()
        case .thumbnail(let id, let image):
            thumbnails[id] = image.flatMap(NSImage.init(data:))
        case .ghost(let image):
            ghost = image.flatMap(NSImage.init(data:))
        case .windowUnder(let id, let x, let y, let below):
            emit(.windowUnder(id: id, window: windowUnder(x, y, below)))
        case .quit:
            return false
        }
        return true
    }

    /// Re-reads the screens and tells Electron (it answers with a layout).
    public func reportScreens() {
        emit(.screens(notch: NotchScreens.screen().map(NotchScreens.facts),
                      primary: NotchScreens.primary().map(NotchScreens.facts)))
    }

    /// Sizes the panel to the layout's stage frame, springing the shape to
    /// the new geometry (as the SwiftUI app does).
    func apply(_ layout: NotchData.Layout) {
        let g = NotchGeometry(layout)
        let first = self.layout == nil
        self.layout = layout
        if g != geometry {
            if first {
                geometry = g
            } else {
                withAnimation(.spring(response: motion.openResponse, dampingFraction: motion.closeDamping)) { geometry = g }
            }
        }
        placePanel()
    }

    /// Puts the panel on the layout's stage frame, when it is not there.
    private func placePanel() {
        guard let panel, let s = layout?.stageFrame else { return }
        let frame = NSRect(x: s.x, y: s.y, width: s.width, height: s.height)
        if panel.frame != frame { panel.setFrame(frame, display: true) }
    }

    /// Shows the panel once greeted when the setting allows it, sized to the
    /// layout when there is one (until then it has no size, as the SwiftUI
    /// app's panel before its first layout); hides it otherwise.
    func setShown(_ on: Bool) {
        shown = on
        guard on, greeted else {
            panelUp = false
            panel?.orderOut(nil)
            return
        }
        panelUp = true
        guard makesPanel else { return }
        if panel == nil {
            let panel = newPanel()
            let host = NotchHostingView(rootView: NotchContentView(surface: self))
            host.sizingOptions = []
            panel.contentView = host
            self.panel = panel
        }
        placePanel()
        panel?.orderFrontRegardless()
    }

    private func watchScreens() {
        guard observers.isEmpty else { return }
        for name in [NSApplication.didChangeScreenParametersNotification, NSApplication.didFinishLaunchingNotification] {
            observers.append(NotificationCenter.default.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.screensChanged()
                    // `NSScreen.screens` can lag the notification.
                    DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { self?.screensChanged() }
                }
            })
        }
    }

    /// The system may have moved the panel. Electron answers only when the
    /// screens differ, so a display that went and came back gets no layout:
    /// the panel goes back to the one it has.
    private func screensChanged() {
        placePanel()
        reportScreens()
    }

    /// What goes with the phase, whether the view stepped to it or was made
    /// on it (a helper restarted while the notch is open): clicks outside
    /// are watched while open, and closing gives the keyboard back.
    private func followPhase() {
        let open = panelUp && view.phase != .closed
        if open, outsideClick == nil, makesPanel {
            outsideClick = watchClicks { [weak self] in self?.clickedOutside() }
        } else if !open, let monitor = outsideClick {
            unwatchClicks(monitor)
            outsideClick = nil
        }
        if panelUp, !open { panel?.releaseKeyboard() }
    }

    private func clickedOutside() {
        guard let panel, !dragging else { return }
        if !panel.frame.contains(NSEvent.mouseLocation) { send(.dismiss) }
    }

    // MARK: - NotchSurface

    public func thumbnail(_ spaceId: String) -> NSImage? { thumbnails[spaceId] }
    public func osIcon(_ id: String) -> NotchData.OsIcon? { icons[id] }
    /// Electron sends real or estimated progress in `permille`.
    public func estimatedProgress(elapsedMs: Int64, estimateMs: UInt32) -> UInt32 { 0 }

    public func send(_ event: NotchData.Event) { emit(.event(event)) }

    public func search(_ query: String) {
        guard query != self.query else { return }
        self.query = query
        sentQueries.append(query)
        if sentQueries.count > 64 { sentQueries.removeFirst() }
        emit(.event(.search(query: query)))
    }

    /// A deleted Space's screenshot goes with it: it must not stay in memory
    /// or show on a later Space with the same id. Only a view that lists
    /// every Space tells (closed has no tiles; a search narrows them).
    private func forgetGoneSpaces() {
        let searching = !(view.header?.query ?? "").trimmingCharacters(in: .whitespaces).isEmpty
        guard view.phase == .tiles, view.dropMode || !searching else { return }
        let listed = Set(view.tiles.map(\.id))
        if thumbnails.keys.contains(where: { !listed.contains($0) }) {
            thumbnails = thumbnails.filter { listed.contains($0.key) }
        }
    }

    /// Repeated text is not a new acknowledgement. A closed panel always
    /// forgets its search; otherwise a new text echoes typing or clears it.
    private func acceptQuery(_ q: String) {
        let repeated = q == hostQuery
        hostQuery = q
        if q.isEmpty && view.phase == .closed {
            sentQueries.removeAll()
        } else if repeated {
            return
        } else if let i = sentQueries.firstIndex(of: q) {
            sentQueries.removeFirst(i + 1)
            if !sentQueries.isEmpty { return }
        } else {
            sentQueries.removeAll()
        }
        if q != query { query = q }
    }

    public func openSpace(_ spaceId: String) { emit(.action(.openSpace(spaceId: spaceId))) }

    /// A header button: closes the panel; Electron brings its window forward
    /// on the Spaces list or Settings.
    public func run(_ button: NotchData.ButtonId) {
        emit(.event(.dismiss))
        switch button {
        case .list: emit(.action(.openMain))
        case .settings: emit(.action(.openSettings))
        }
    }

    public func openAccess() { emit(.action(.openAccess)) }
    public func dismissAccess() { emit(.action(.dismissAccess)) }
    public func openPermissionSettings(pane: String) { emit(.action(.openPermissionSettings(pane: pane))) }
    public func drop(_ urls: [URL], on spaceId: String) {
        emit(.action(.drop(spaceId: spaceId, paths: urls.map(\.path))))
    }

    public func stageChanged(open: Bool) {
        emit(.stage(open: open))
    }

    public func takeKeyboard() { panel?.makeKey() }

    /// The helper has no scenes: Electron opens its own windows.
    public func attach(openMain: @escaping () -> Void, openSettings: @escaping () -> Void) {}

    // MARK: - Before the first state

    /// A zero-size layout (nothing is on screen until Electron sends one).
    static let unplaced: NotchData.Layout = {
        let zero = NotchData.Rect(x: 0, y: 0, width: 0, height: 0)
        return NotchData.Layout(hasNotch: false, notch: zero, closedFrame: zero, openFrame: zero, promptFrame: zero,
                                tabFrame: zero, tabInsetNotch: 0, tabInsetOuter: 0, stageFrame: zero, notchStyle: false)
    }()

    /// Placeholder motion until `hello` brings the core's (never drawn: the
    /// panel waits for it).
    static let unsetMotion = NotchData.Motion(
        hoverDwellMs: 0, closeDelayMs: 0, openResponse: 0.4, openDamping: 1, closeResponse: 0.4, closeDamping: 1,
        reducedDuration: 0.2, hoverResponse: 0.3, hoverDamping: 1, hoverScale: 1, hoverScaleY: 1, contentDelayMs: 0,
        contentIn: 0.2, contentOut: 0.2, contentScale: 1)
}
