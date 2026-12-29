// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

#if canImport(AppKit)
import AppKit
import CoreVideo
import SwiftUI

/// SwiftUI wrapper around the live stream renderer.
///
/// Drop it anywhere a Space's screen should appear. It renders whatever
/// `session` currently has, aspect-fit and letterboxed, and — when
/// `isInteractive` — forwards mouse and key input to the Space.
public struct LiveStreamView: NSViewRepresentable {
    @ObservedObject public var session: LiveStreamSession
    public var isInteractive: Bool = true
    /// Draws a local cursor dot at the pointer. Its position comes from the
    /// *same* mapping as the coordinate being sent, so the two cannot disagree.
    public var showsCursorOverlay: Bool = true

    public init(session: LiveStreamSession, isInteractive: Bool = true,
                showsCursorOverlay: Bool = true) {
        _session = ObservedObject(wrappedValue: session)
        self.isInteractive = isInteractive
        self.showsCursorOverlay = showsCursorOverlay
    }

    public func makeNSView(context: Context) -> LiveStreamInputView {
        let view = LiveStreamInputView()
        bind(view)
        return view
    }

    /// Sends the view's input to this session, and reports the view to it.
    private func bind(_ view: LiveStreamInputView) {
        view.streamSession = session
        view.onInput = { [weak session] events in
            session?.send(events)
        }
        view.onPaste = { [weak session] events, text in session?.paste(events, text: text) }
        // FRICTION.md §18: the fact that a stream is *presented* is a
        // view-layer fact, and only the view can report it.
        session.presentation.viewDidAttach()
        view.onDetach = { [weak session] in session?.presentation.viewDidDetach() }
    }

    public func updateNSView(_ view: LiveStreamInputView, context: Context) {
        // SwiftUI keeps the view when only the session changes (another Space
        // picked in the same pane). Clicks, keys and pastes must go to the
        // Space on screen, never to the one that was there before.
        if view.streamSession !== session {
            view.endDragInPlace()
            view.onDetach?()
            bind(view)
        }
        view.isInteractive = isInteractive
        view.showsCursorOverlay = showsCursorOverlay
        view.surfaceSize = session.surfaceSize
        view.present(session.frame)
        // The keyboard comes back with the stream after a reconnect.
        if session.isReconnecting {
            view.streamDropped()
        } else if session.frame != nil {
            view.streamBack()
        }
        session.presentation.viewDidPresent(pixels: view.layerHasPixels,
                                            contentSize: view.geometry.contentRect.size,
                                            interactive: isInteractive)
    }

    public static func dismantleNSView(_ view: LiveStreamInputView, coordinator: ()) {
        view.onDetach?()
    }
}

/// The renderer and input surface.
///
/// One `CALayer` holding the decoded `CVPixelBuffer` as its `contents`. No
/// intermediate `NSImage`, no per-frame CGImage: the IOSurface-backed buffer
/// VideoToolbox produced is handed straight to Core Animation, which is what
/// keeps a 30 fps stream cheap enough to run two of them (in-app and PiP) at
/// once off one decode.
public final class LiveStreamInputView: NSView {
    public var onInput: (([InteractiveInputEvent]) -> Void)?
    /// A paste chord with this Mac's clipboard text (``isPasteChord``), empty
    /// when it holds none; without it a paste goes to `onInput` like any chord.
    public var onPaste: (([InteractiveInputEvent], String) -> Void)?
    /// This Mac's clipboard (a test sets its own).
    public var pasteboard: NSPasteboard = .general
    /// Called when SwiftUI tears this view down, so the presentation count
    /// falls back to zero (§18).
    public var onDetach: (() -> Void)?
    /// The session the callbacks above are bound to (``LiveStreamView``).
    fileprivate(set) weak var streamSession: LiveStreamSession?
    public var isInteractive = true
    /// Whether to take the keyboard back after a reconnect.
    public let keyboardReturn = KeyboardReturn()
    /// Where keys go while no viewer has them (a web page's view), so the
    /// keyboard being there still counts as free; nil: only the window.
    public weak var keyboardHome: NSResponder?
    public var showsCursorOverlay = true {
        didSet { cursorLayer.isHidden = !showsCursorOverlay || cursorPoint == nil }
    }

    /// Size of the surface being shown. Setting it re-lays-out the content rect
    /// and therefore also the input mapping — one value drives both.
    public var surfaceSize: CGSize = .zero {
        didSet { if surfaceSize != oldValue { layoutContent() } }
    }

    private let videoLayer = CALayer()
    private let cursorLayer = CAShapeLayer()
    private var cursorPoint: CGPoint?
    private var trackingArea: NSTrackingArea?
    private var isDragging = false
    private var dragButton: PointerButton = .left
    /// The last in-frame point seen during a drag. A drag that wanders outside
    /// the frame keeps reporting this rather than dropping samples, so the
    /// button-up still lands somewhere the user pointed at — and never at a
    /// sentinel.
    private var lastInFramePoint: CGPoint?
    /// Claims Command chords for the Space before the app's menus see them
    /// (``KeyCapture``); installed while the view is in a window.
    private var keyMonitor: Any?
    private var keyCapture = KeyCapture()

    /// The single source of the view↔surface mapping.
    public var geometry: StreamGeometry {
        StreamGeometry(surfaceSize: surfaceSize, viewSize: bounds.size)
    }

    private var encoder: InputEncoder { InputEncoder(geometry: geometry) }

    public override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        configure()
    }

    public required init?(coder: NSCoder) {
        super.init(coder: coder)
        configure()
    }

    private func configure() {
        wantsLayer = true
        layer?.backgroundColor = NSColor.black.cgColor
        videoLayer.contentsGravity = .resize
        videoLayer.magnificationFilter = .trilinear
        videoLayer.minificationFilter = .trilinear
        videoLayer.isOpaque = true
        layer?.addSublayer(videoLayer)

        cursorLayer.path = CGPath(ellipseIn: CGRect(x: -5, y: -5, width: 10, height: 10), transform: nil)
        cursorLayer.fillColor = NSColor.systemBlue.withAlphaComponent(0.55).cgColor
        cursorLayer.strokeColor = NSColor.white.cgColor
        cursorLayer.lineWidth = 1.5
        cursorLayer.isHidden = true
        layer?.addSublayer(cursorLayer)
    }

    /// `true` so view coordinates are top-left origin, matching the surface's
    /// own origin and RCDP's normalized space. Getting this wrong flips every
    /// click vertically, which reads as "input lands, but in the wrong place".
    public override var isFlipped: Bool { true }

    public override func layout() {
        super.layout()
        layoutContent()
    }

    private func layoutContent() {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        videoLayer.frame = geometry.contentRect
        if let cursorPoint {
            cursorLayer.position = cursorPoint
        }
        CATransaction.commit()
    }

    /// Whether the renderer's layer currently holds a frame. This is the fact
    /// the live-tier harness had to walk the view tree for (§18).
    public var layerHasPixels: Bool { videoLayer.contents != nil }

    public func present(_ buffer: CVPixelBuffer?) {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        videoLayer.contents = buffer
        videoLayer.frame = geometry.contentRect
        CATransaction.commit()
    }

    // MARK: - Tracking

    public override func updateTrackingAreas() {
        super.updateTrackingAreas()
        if let trackingArea { removeTrackingArea(trackingArea) }
        let area = NSTrackingArea(rect: bounds,
                                  options: [.activeInKeyWindow, .mouseMoved, .mouseEnteredAndExited, .inVisibleRect],
                                  owner: self, userInfo: nil)
        addTrackingArea(area)
        trackingArea = area
    }

    public override var acceptsFirstResponder: Bool { isInteractive }
    public override func acceptsFirstMouse(for event: NSEvent?) -> Bool { isInteractive }

    private func viewPoint(for event: NSEvent) -> CGPoint {
        convert(event.locationInWindow, from: nil)
    }

    /// Place the overlay. The position is *derived from the mapping that
    /// produces the wire coordinate*, never computed separately — so if the two
    /// scales ever diverged, the cursor would visibly stop tracking the pointer
    /// instead of silently clicking elsewhere.
    private func updateOverlay(_ point: CGPoint) {
        guard showsCursorOverlay, let overlay = encoder.overlayPoint(for: point) else {
            cursorPoint = nil
            cursorLayer.isHidden = true
            return
        }
        cursorPoint = overlay
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        cursorLayer.position = overlay
        CATransaction.commit()
        cursorLayer.isHidden = false
    }

    // MARK: - Mouse

    public override func mouseMoved(with event: NSEvent) {
        guard isInteractive else { return }
        let point = viewPoint(for: event)
        updateOverlay(point)
        if let move = encoder.pointerMove(at: point, modifiers: InputEncoder.modifiers(from: event.modifierFlags)) {
            lastInFramePoint = point
            onInput?([move])
        }
    }

    public override func mouseExited(with event: NSEvent) {
        cursorPoint = nil
        cursorLayer.isHidden = true
        // Deliberately no event: there is no "pointer left" in the normalized
        // space, and the sentinel position that would express it is the exact
        // thing that breaks GHOST-style apps.
    }

    public override func mouseDown(with event: NSEvent) { beginDrag(event, button: .left) }
    public override func rightMouseDown(with event: NSEvent) { beginDrag(event, button: .right) }
    public override func otherMouseDown(with event: NSEvent) { beginDrag(event, button: .middle) }

    private func beginDrag(with event: NSEvent, button: PointerButton) { beginDrag(event, button: button) }

    private func beginDrag(_ event: NSEvent, button: PointerButton) {
        guard isInteractive else { return }
        window?.makeFirstResponder(self)
        let point = viewPoint(for: event)
        updateOverlay(point)
        let events = encoder.pointerDown(at: point, button: button,
                                         modifiers: InputEncoder.modifiers(from: event.modifierFlags))
        guard !events.isEmpty else { return }
        isDragging = true
        dragButton = button
        lastInFramePoint = point
        onInput?(events)
    }

    public override func mouseDragged(with event: NSEvent) { continueDrag(event) }
    public override func rightMouseDragged(with event: NSEvent) { continueDrag(event) }
    public override func otherMouseDragged(with event: NSEvent) { continueDrag(event) }

    private func continueDrag(_ event: NSEvent) {
        guard isInteractive, isDragging else { return }
        let point = viewPoint(for: event)
        updateOverlay(point)
        if let drag = encoder.drag(to: point, modifiers: InputEncoder.modifiers(from: event.modifierFlags)) {
            lastInFramePoint = point
            onInput?([drag])
        }
    }

    public override func mouseUp(with event: NSEvent) { endDrag(event) }
    public override func rightMouseUp(with event: NSEvent) { endDrag(event) }
    public override func otherMouseUp(with event: NSEvent) { endDrag(event) }

    private func endDrag(_ event: NSEvent) {
        guard isInteractive, isDragging else { return }
        isDragging = false
        let point = viewPoint(for: event)
        let modifiers = InputEncoder.modifiers(from: event.modifierFlags)
        // Release where the pointer actually is; if that is outside the frame,
        // release at the last point inside it. Never at a synthesized sentinel.
        if let up = encoder.pointerUp(at: point, button: dragButton, modifiers: modifiers) {
            onInput?([up])
        } else if let fallback = lastInFramePoint,
                  let up = encoder.pointerUp(at: fallback, button: dragButton, modifiers: modifiers) {
            onInput?([up])
        }
    }

    /// Releases a button still held, where the pointer last was: the view is
    /// about to show another Space, and the one it leaves would keep the
    /// button down.
    fileprivate func endDragInPlace() {
        guard isDragging else { return }
        isDragging = false
        if let point = lastInFramePoint,
           let up = encoder.pointerUp(at: point, button: dragButton, modifiers: []) {
            onInput?([up])
        }
        lastInFramePoint = nil
    }

    public override func scrollWheel(with event: NSEvent) {
        guard isInteractive else { return }
        let point = viewPoint(for: event)
        updateOverlay(point)
        let phase: GesturePhase
        switch event.phase {
        case .began: phase = .began
        case .changed: phase = .changed
        case .ended: phase = .ended
        case .cancelled: phase = .cancelled
        case .mayBegin: phase = .mayBegin
        default: phase = .none
        }
        let momentum: GesturePhase
        switch event.momentumPhase {
        case .began: momentum = .began
        case .changed: momentum = .changed
        case .ended: momentum = .ended
        case .cancelled: momentum = .cancelled
        default: momentum = .none
        }
        if let scroll = encoder.scroll(at: point,
                                       deltaX: Double(event.scrollingDeltaX),
                                       deltaY: Double(event.scrollingDeltaY),
                                       phase: phase, momentum: momentum,
                                       precise: event.hasPreciseScrollingDeltas) {
            onInput?([scroll])
        }
    }

    // MARK: - Keyboard

    /// Nobody has taken the keyboard: the window, its home, or this view.
    public var keyboardIsFree: Bool {
        guard let window else { return false }
        let responder = window.firstResponder
        return responder == nil || responder === window || responder === self
            || (keyboardHome != nil && responder === keyboardHome)
    }

    /// The stream dropped: remember whether this view had the keyboard.
    public func streamDropped() {
        keyboardReturn.dropped(hadKeyboard: window?.firstResponder === self)
    }

    /// The stream is back: take the keyboard again if it was ours and is
    /// free. True when it did.
    @discardableResult
    public func streamBack() -> Bool {
        guard keyboardReturn.back(keyboardIsFree: keyboardIsFree), isInteractive, !isHiddenOrHasHiddenAncestor,
              let window else { return false }
        return window.firstResponder === self || window.makeFirstResponder(self)
    }

    public override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if window == nil {
            if let keyMonitor { NSEvent.removeMonitor(keyMonitor) }
            keyMonitor = nil
        } else if keyMonitor == nil {
            // A local monitor runs before AppKit dispatches the event, so it
            // wins over the main menu and SwiftUI shortcuts, in a
            // non-activating panel too.
            keyMonitor = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .flagsChanged]) { [weak self] event in
                MainActor.assumeIsolated { self?.capture(event) ?? false } ? nil : event
            }
        }
    }

    /// Whether the event was claimed for the Space (``KeyCapture``); the
    /// view's key monitor asks for every key-down and modifier change.
    public func capture(_ event: NSEvent) -> Bool {
        // A key for another window is not ours; one with no window counts as
        // this window's, as in the web host's key monitor.
        let focused = isInteractive && window != nil && (event.window.map { $0 === window } ?? true)
            && window?.firstResponder === self
        switch keyCapture.route(event.type, flags: event.modifierFlags, focused: focused) {
        case .app:
            return false
        case .guest:
            sendChord(event)
            return true
        case .release:
            // Back to where keys go while no viewer has them (the page's
            // view in the web UI), else the window.
            window?.makeFirstResponder(keyboardHome)
            return false
        }
    }

    /// AppKit does not reliably send the key-up of a Command chord to the
    /// view, and a press with no release is a stuck key on the Space: send
    /// the chord whole. A late real key-up is a harmless repeat.
    private func sendChord(_ event: NSEvent) {
        let chord = encoder.keyEvents(for: event, down: true) + encoder.keyEvents(for: event, down: false)
        if let onPaste, Self.isPasteChord(characters: event.charactersIgnoringModifiers, flags: event.modifierFlags) {
            onPaste(chord, pasteboard.string(forType: .string) ?? "")
        } else {
            onInput?(chord)
        }
    }

    /// ⌘V, or ⌘⇧V (a Linux terminal's paste once ⌘ goes as Control).
    public static func isPasteChord(characters: String?, flags: NSEvent.ModifierFlags) -> Bool {
        let held = flags.intersection([.command, .shift, .option, .control])
        return characters?.lowercased() == "v" && (held == .command || held == [.command, .shift])
    }

    public override func keyDown(with event: NSEvent) {
        guard isInteractive else { return super.keyDown(with: event) }
        onInput?(encoder.keyEvents(for: event, down: true))
    }

    public override func keyUp(with event: NSEvent) {
        guard isInteractive else { return super.keyUp(with: event) }
        onInput?(encoder.keyEvents(for: event, down: false))
    }

    /// Swallow the command chords AppKit would otherwise eat, so ⌘C in the
    /// stream reaches the Space rather than the host app (the key monitor
    /// usually claims them first).
    public override func performKeyEquivalent(with event: NSEvent) -> Bool {
        guard isInteractive, window?.firstResponder === self else { return false }
        sendChord(event)
        return true
    }
}
#endif
