// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.
// CONTROL-01 disturber: put a foreign normal-layer window over the user's window WITHOUT activating its app.
// An accessory-policy app orders a titled window front regardless of activation, so key focus and the active app
// do not change; only the window stack does (what A22 `window_raised` is meant to see).
// usage: RaiseHelper --ms N [--frame X,Y,W,H]   (top-left screen coordinates; default over the registered user window)
import AppKit

var ms = 3000.0
var frame = NSRect(x: 520, y: 400, width: 400, height: 240)
var i = 1
let a = CommandLine.arguments
while i < a.count {
    if a[i] == "--ms", i + 1 < a.count { ms = Double(a[i + 1]) ?? ms; i += 1 }
    if a[i] == "--frame", i + 1 < a.count {
        let v = a[i + 1].split(separator: ",").compactMap { Double($0) }
        if v.count == 4 { frame = NSRect(x: v[0], y: v[1], width: v[2], height: v[3]) }
        i += 1
    }
    i += 1
}
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let screenH = NSScreen.screens.first?.frame.height ?? 768
let w = NSWindow(contentRect: NSRect(x: 0, y: 0, width: frame.width, height: frame.height),
                 styleMask: [.titled], backing: .buffered, defer: false)
w.title = "CONTROL-01 foreign window"
w.setFrame(NSRect(x: frame.minX, y: screenH - frame.minY - frame.height, width: frame.width, height: frame.height), display: true)
w.level = .normal
w.orderFrontRegardless()
DispatchQueue.main.asyncAfter(deadline: .now() + ms / 1000.0) { w.close(); exit(0) }
app.run()
