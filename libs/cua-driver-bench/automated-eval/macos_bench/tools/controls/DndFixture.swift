// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.
// A window with a native drag-and-drop source ("Drag me", left) and a drop target ("Drop here", right). A background drag
// from one to the other starts a macOS drag-and-drop session, which the system tracks with the real pointer: the case the
// driver's brief foreground step exists for. Every drop is written to --state as {"fields": {"dropped": N, ...}}.
//
// usage: DndFixture --state PATH [--x X --y Y]   (window 600x300 at X,Y; source centre at window (150,150), target at (450,150))
import AppKit

var statePath = ""
var wx = 100.0, wy = 100.0
var it = CommandLine.arguments.dropFirst().makeIterator()
while let a = it.next() {
    switch a {
    case "--state": statePath = it.next() ?? ""
    case "--x": wx = Double(it.next() ?? "") ?? wx
    case "--y": wy = Double(it.next() ?? "") ?? wy
    default: break
    }
}

var dropped = 0
var started = 0
func writeState() {
    let json = "{\"fields\":{\"dropped\":\(dropped),\"drag_started\":\(started)}}"
    try? json.write(toFile: statePath, atomically: true, encoding: .utf8)
}

final class Source: NSView, NSDraggingSource {
    override func draw(_ r: NSRect) {
        NSColor.systemBlue.setFill(); bounds.fill()
        ("Drag me" as NSString).draw(at: NSPoint(x: 20, y: 20), withAttributes: [.foregroundColor: NSColor.white])
    }
    override func mouseDown(with e: NSEvent) {
        let item = NSDraggingItem(pasteboardWriter: "payload" as NSString)
        item.setDraggingFrame(NSRect(x: 0, y: 0, width: 60, height: 30), contents: NSImage(size: NSSize(width: 60, height: 30)))
        started += 1; writeState()
        beginDraggingSession(with: [item], event: e, source: self)
    }
    func draggingSession(_ s: NSDraggingSession, sourceOperationMaskFor c: NSDraggingContext) -> NSDragOperation { .copy }
}

final class Target: NSView {
    override init(frame: NSRect) { super.init(frame: frame); registerForDraggedTypes([.string]) }
    required init?(coder: NSCoder) { fatalError() }
    override func draw(_ r: NSRect) {
        NSColor.systemGreen.setFill(); bounds.fill()
        ("Drop here" as NSString).draw(at: NSPoint(x: 20, y: 20), withAttributes: [.foregroundColor: NSColor.white])
    }
    override func draggingEntered(_ s: NSDraggingInfo) -> NSDragOperation { .copy }
    override func performDragOperation(_ s: NSDraggingInfo) -> Bool { dropped += 1; writeState(); return true }
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let win = NSWindow(contentRect: NSRect(x: wx, y: wy, width: 600, height: 300), styleMask: [.titled, .closable], backing: .buffered, defer: false)
win.title = "DndFixture"
let content = NSView(frame: NSRect(x: 0, y: 0, width: 600, height: 300))
content.addSubview(Source(frame: NSRect(x: 100, y: 100, width: 100, height: 100)))
content.addSubview(Target(frame: NSRect(x: 400, y: 100, width: 100, height: 100)))
win.contentView = content
win.makeKeyAndOrderFront(nil)
writeState()
app.run()
