// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

// Run only on a temporary display allocated by the opt-in native test.
import AppKit

let app = NSApplication.shared
let display = UInt32(CommandLine.arguments[1])!

// AppKit can learn about the new display after CoreGraphics reports it active.
func testScreen() -> NSScreen? {
    let deadline = ProcessInfo.processInfo.systemUptime + 5
    repeat {
        if let screen = NSScreen.screens.first(where: {
            ($0.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber)?.uint32Value == display
        }), screen != NSScreen.main, screen.frame.size == NSSize(width: 900, height: 660) {
            return screen
        }
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.02))
    } while ProcessInfo.processInfo.systemUptime < deadline
    return nil
}
guard let screen = testScreen() else { exit(2) }

app.setActivationPolicy(.accessory)
app.finishLaunching()
let previous = NSWorkspace.shared.frontmostApplication
var windows: [NSWindow] = []

final class Sentinel: NSView {
    var color = NSColor.clear
    override func draw(_ dirtyRect: NSRect) {
        color.setFill()
        dirtyRect.fill()
    }
}

func show(_ color: NSColor, x: CGFloat, title: String, width: CGFloat = 220) -> NSWindow {
    let rect = NSRect(x: screen.frame.minX + x, y: screen.frame.minY + 160, width: width, height: 160)
    let window = NSWindow(contentRect: rect, styleMask: [.titled], backing: .buffered, defer: false)
    window.animationBehavior = .none
    window.title = title
    window.backgroundColor = color
    window.hasShadow = false
    window.isOpaque = true
    window.isReleasedWhenClosed = false
    window.setFrameOrigin(rect.origin)
    let content = Sentinel(frame: window.contentView!.bounds)
    content.color = color
    window.contentView = content
    let field = NSTextField(labelWithString: title)
    field.frame = NSRect(x: 8, y: 8, width: 200, height: 20)
    window.contentView!.addSubview(field)
    window.orderFrontRegardless()
    window.display()
    windows.append(window)
    return window
}
let control = CommandLine.arguments[2] == "control"
if control {
    _ = show(.blue, x: 580, title: "Visible control")
    // Cover the full target from behind, even on an otherwise empty desktop.
    _ = show(.gray, x: 20, title: "Backdrop", width: 520)
} else {
    _ = show(.green, x: 310, title: "Sibling")
    let target = show(.magenta, x: 40, title: "Private sentinel")
    target.representedURL = URL(fileURLWithPath: "/tmp/visibility-fixture")
    target.makeKeyAndOrderFront(nil)
    app.activate(ignoringOtherApps: true)
}
// An optional transparent canvas of this process's own views lets the
// geometry test run independently of permission to read a display.
if CommandLine.arguments.count == 4 {
    let canvas = NSBitmapImageRep(
        bitmapDataPlanes: nil, pixelsWide: Int(screen.frame.width), pixelsHigh: Int(screen.frame.height),
        bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
        bytesPerRow: 0, bitsPerPixel: 0)!
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: canvas)
    NSColor.clear.setFill()
    NSRect(origin: .zero, size: screen.frame.size).fill(using: .copy)
    for window in windows {
        let view = window.contentView!
        let content = window.convertToScreen(view.bounds)
        let rect = content.offsetBy(dx: -screen.frame.minX, dy: -screen.frame.minY)
        let snapshot = view.bitmapImageRepForCachingDisplay(in: view.bounds)!
        view.cacheDisplay(in: view.bounds, to: snapshot)
        snapshot.draw(in: rect)
    }
    NSGraphicsContext.restoreGraphicsState()
    let png = canvas.representation(using: .png, properties: [:])!
    try png.write(to: URL(fileURLWithPath: CommandLine.arguments[3]))
}

func finish() {
    for window in windows { window.close() }
    if !control && app.isActive { _ = previous?.activate(options: []) }
    app.terminate(nil)
}
FileHandle.standardInput.readabilityHandler = { handle in
    if handle.availableData.isEmpty {
        handle.readabilityHandler = nil
        DispatchQueue.main.async { finish() }
    }
}
DispatchQueue.main.asyncAfter(deadline: .now() + 90) { finish() }
let ids = windows.map { String($0.windowNumber) }.joined(separator: " ")
print(ids)
fflush(stdout)
app.run()
