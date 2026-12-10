// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.
// CONTROL-03 second display: a CGVirtualDisplay kept alive for as long as this process runs, placed beside the main
// display, so a single-display macOS VM gets a real second WindowServer display (its own origin, which is negative
// when it sits to the left, and its own display id). This is test infrastructure for the two-display controls; the
// driver under test never creates it.
// usage: DisplayHelper [--width 1024] [--height 768] [--side right|left|above|below] [--hidpi] [--primary] [--mirror]
//                      [--ready PATH]
//   --hidpi    a 2x display (width x height points, twice that in pixels): the retina-beside-1x arrangement
//   --primary  the new display becomes the main display (origin 0,0, the menu bar and Dock move there)
//   --mirror   the new display mirrors the main display (one desktop on two screens)
// Prints (and writes to --ready) one JSON line once the display is placed:
//   {"id":N,"x":..,"y":..,"w":..,"h":..,"main":{"id":N,"x":..,"y":..,"w":..,"h":..},"displays":[...]}
// Private classes are reached by name through the Objective-C runtime (as the driver's own agent_display does) and
// every one is checked before use, so a macOS release that drops one fails with a message instead of a crash.
import AppKit
import CoreGraphics
import Foundation

var width = 1024
var height = 768
var side = "right"
var readyPath: String?
var hidpi = false
var makePrimary = false
var mirror = false
var args = CommandLine.arguments
var i = 1
while i < args.count {
    let next = i + 1 < args.count ? args[i + 1] : ""
    switch args[i] {
    case "--width": width = Int(next) ?? width; i += 1
    case "--height": height = Int(next) ?? height; i += 1
    case "--side": side = next; i += 1
    case "--ready": readyPath = next; i += 1
    case "--hidpi": hidpi = true
    case "--primary": makePrimary = true
    case "--mirror": mirror = true
    default: break
    }
    i += 1
}

func fail(_ msg: String) -> Never {
    FileHandle.standardError.write(Data((msg + "\n").utf8))
    print("{\"error\":\"\(msg)\"}")
    exit(2)
}

func rect(_ id: CGDirectDisplayID) -> [String: Any] {
    let b = CGDisplayBounds(id)
    return ["id": Int(id), "x": b.origin.x, "y": b.origin.y, "w": b.size.width, "h": b.size.height]
}

func allDisplays() -> [[String: Any]] {
    var ids = [CGDirectDisplayID](repeating: 0, count: 16)
    var n: UInt32 = 0
    CGGetOnlineDisplayList(16, &ids, &n)
    return ids.prefix(Int(n)).map { rect($0) }
}

guard let descClass = NSClassFromString("CGVirtualDisplayDescriptor") as? NSObject.Type,
    let settingsClass = NSClassFromString("CGVirtualDisplaySettings") as? NSObject.Type,
    let modeClass = NSClassFromString("CGVirtualDisplayMode") as? NSObject.Type,
    let displayClass = NSClassFromString("CGVirtualDisplay") as? NSObject.Type
else { fail("CGVirtualDisplay classes are not available") }

let mainId = CGMainDisplayID()
let desc = descClass.init()
let queue = DispatchQueue(label: "cdb.virtualdisplay")
desc.setValue("CDB Second Display", forKey: "name")
let scale = hidpi ? 2 : 1
desc.setValue(UInt32(width * scale), forKey: "maxPixelsWide")
desc.setValue(UInt32(height * scale), forKey: "maxPixelsHigh")
desc.setValue(NSValue(size: NSSize(width: 25.4 * Double(width) / 110.0, height: 25.4 * Double(height) / 110.0)), forKey: "sizeInMillimeters")
desc.setValue(NSValue(point: NSPoint(x: 0.3125, y: 0.3291)), forKey: "whitePoint")
desc.setValue(NSValue(point: NSPoint(x: 0.1494, y: 0.0557)), forKey: "bluePrimary")
desc.setValue(NSValue(point: NSPoint(x: 0.2559, y: 0.6983)), forKey: "greenPrimary")
desc.setValue(NSValue(point: NSPoint(x: 0.6797, y: 0.3203)), forKey: "redPrimary")
desc.setValue(UInt32(0x0C0A), forKey: "vendorID")
desc.setValue(UInt32(0x0D01), forKey: "productID")
desc.setValue(UInt32(0x7001), forKey: "serialNum")
desc.setValue(queue, forKey: "queue")

let initSel = NSSelectorFromString("initWithDescriptor:")
guard displayClass.instancesRespond(to: initSel) else { fail("CGVirtualDisplay lacks initWithDescriptor:") }
let display = displayClass.init()  // placeholder, replaced below via alloc/init
_ = display
let allocated = displayClass.perform(NSSelectorFromString("alloc"))!.takeUnretainedValue() as! NSObject
guard let made = allocated.perform(initSel, with: desc)?.takeUnretainedValue() as? NSObject else {
    fail("CGVirtualDisplay initWithDescriptor: returned nil")
}

let settings = settingsClass.init()
settings.setValue(UInt32(hidpi ? 1 : 0), forKey: "hiDPI")
let modeAlloc = modeClass.perform(NSSelectorFromString("alloc"))!.takeUnretainedValue() as! NSObject
typealias ModeInit = @convention(c) (AnyObject, Selector, UInt32, UInt32, Double) -> AnyObject
let modeSel = NSSelectorFromString("initWithWidth:height:refreshRate:")
guard modeClass.instancesRespond(to: modeSel) else { fail("CGVirtualDisplayMode lacks initWithWidth:height:refreshRate:") }
let modeInit = unsafeBitCast(modeAlloc.method(for: modeSel), to: ModeInit.self)
let mode = modeInit(modeAlloc, modeSel, UInt32(width), UInt32(height), 60.0)
settings.setValue([mode], forKey: "modes")
typealias Apply = @convention(c) (AnyObject, Selector, AnyObject) -> Bool
let applySel = NSSelectorFromString("applySettings:")
guard made.responds(to: applySel) else { fail("CGVirtualDisplay lacks applySettings:") }
let apply = unsafeBitCast(made.method(for: applySel), to: Apply.self)
guard apply(made, applySel, settings) else { fail("CGVirtualDisplay applySettings: failed") }
guard let idNumber = made.value(forKey: "displayID") as? UInt32, idNumber != 0 else { fail("displayID is 0") }
let newId = CGDirectDisplayID(idNumber)

// Let WindowServer publish the display, then place it beside the main one.
Thread.sleep(forTimeInterval: 1.5)
let mainBounds = CGDisplayBounds(mainId)
var cfg: CGDisplayConfigRef?
if CGBeginDisplayConfiguration(&cfg) == .success, let cfg = cfg {
    if mirror {
        CGConfigureDisplayMirrorOfDisplay(cfg, newId, mainId)
    } else if makePrimary {
        CGConfigureDisplayOrigin(cfg, newId, 0, 0)
        CGConfigureDisplayOrigin(cfg, mainId, Int32(width), 0)
    } else {
        var ox = Int(mainBounds.size.width), oy = 0
        if side == "left" { ox = -Int(width) }
        if side == "above" { ox = 0; oy = -Int(height) }
        if side == "below" { ox = 0; oy = Int(mainBounds.size.height) }
        CGConfigureDisplayOrigin(cfg, newId, Int32(ox), Int32(oy))
    }
    if CGCompleteDisplayConfiguration(cfg, .forSession) != .success { CGCancelDisplayConfiguration(cfg) }
}
Thread.sleep(forTimeInterval: 1.0)

var out = rect(newId)
out["scale"] = Int(CGDisplayPixelsWide(newId)) / max(1, Int(CGDisplayBounds(newId).size.width))
out["main"] = rect(mainId)
out["displays"] = allDisplays()
let data = try! JSONSerialization.data(withJSONObject: out, options: [.sortedKeys])
let line = String(data: data, encoding: .utf8)! + "\n"
print(line, terminator: "")
fflush(stdout)
if let p = readyPath { try? line.write(toFile: p, atomically: true, encoding: .utf8) }
withExtendedLifetime(made) { RunLoop.main.run() }
