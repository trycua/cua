// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.
// CONTROL-03 arrangement fixture: puts the target app's window into the states real users leave windows in, without
// the driver under test. Needs Accessibility for this binary (the VM setup grants it by path).
//   WindowHelper min <pid>            minimise the app's first window (AXMinimized)
//   WindowHelper unmin <pid>
//   WindowHelper fullscreen <pid>     the green button: the window moves into its own full-screen Space (AXFullScreen)
//   WindowHelper hide <pid>           Cmd-H (NSRunningApplication.hide)
//   WindowHelper unhide <pid>
//   WindowHelper move <pid> X Y       AXPosition of the first window (X, Y may be negative or off every display)
//   WindowHelper space-create         a new Space on the main display (SkyLight CGSSpaceCreate); prints its id
//   WindowHelper space-move WID SPACE move one window to that Space (SkyLight)
//   WindowHelper space-switch SPACE   show that Space on the main display (the target is now off-Space or on-Space)
//   WindowHelper mc-add               open Mission Control (ctrl+up), press the Dock "Add Desktop" button, close it (a real, managed Space)
//   WindowHelper spaces               list the display's Spaces (JSON)
// Private SkyLight symbols are resolved by name, and a missing one prints an error and exits 2.
import AppKit
import ApplicationServices
import Foundation

@_silgen_name("CGSMainConnectionID") func CGSMainConnectionID() -> Int32
@_silgen_name("CGSSpaceCreate") func CGSSpaceCreate(_ cid: Int32, _ flag: Int32, _ opts: CFDictionary?) -> UInt64
@_silgen_name("CGSMoveWindowsToManagedSpace") func CGSMoveWindowsToManagedSpace(_ cid: Int32, _ wins: CFArray, _ space: UInt64)
@_silgen_name("CGSManagedDisplaySetCurrentSpace") func CGSManagedDisplaySetCurrentSpace(_ cid: Int32, _ display: CFString, _ space: UInt64)
@_silgen_name("CGSCopyManagedDisplaySpaces") func CGSCopyManagedDisplaySpaces(_ cid: Int32) -> CFArray
@_silgen_name("CGSShowSpaces") func CGSShowSpaces(_ cid: Int32, _ spaces: CFArray)
@_silgen_name("CGSHideSpaces") func CGSHideSpaces(_ cid: Int32, _ spaces: CFArray)

func die(_ m: String) -> Never { FileHandle.standardError.write(Data((m + "\n").utf8)); exit(2) }

let a = CommandLine.arguments
guard a.count >= 2 else { die("usage: WindowHelper CMD ...") }

func firstWindow(_ pid: pid_t) -> AXUIElement {
    let app = AXUIElementCreateApplication(pid)
    var v: CFTypeRef?
    guard AXUIElementCopyAttributeValue(app, kAXWindowsAttribute as CFString, &v) == .success,
        let w = (v as? [AXUIElement])?.first
    else { die("no window for pid \(pid)") }
    return w
}

func setBool(_ w: AXUIElement, _ attr: String, _ on: Bool) {
    let r = AXUIElementSetAttributeValue(w, attr as CFString, on ? kCFBooleanTrue : kCFBooleanFalse)
    if r != .success { die("set \(attr) failed: \(r.rawValue)") }
}

func spaces() -> [[String: Any]] { (CGSCopyManagedDisplaySpaces(CGSMainConnectionID()) as? [[String: Any]]) ?? [] }

switch a[1] {
case "min", "unmin": setBool(firstWindow(pid_t(a[2])!), kAXMinimizedAttribute, a[1] == "min")
case "fullscreen": setBool(firstWindow(pid_t(a[2])!), "AXFullScreen", true)
case "hide", "unhide":
    guard let app = NSRunningApplication(processIdentifier: pid_t(a[2])!) else { die("no app") }
    _ = a[1] == "hide" ? app.hide() : app.unhide()
case "move":
    var p = CGPoint(x: Double(a[3])!, y: Double(a[4])!)
    let v = AXValueCreate(.cgPoint, &p)!
    let r = AXUIElementSetAttributeValue(firstWindow(pid_t(a[2])!), kAXPositionAttribute as CFString, v)
    if r != .success { die("move failed: \(r.rawValue)") }
case "space-create":
    print(CGSSpaceCreate(CGSMainConnectionID(), 1, nil))
case "space-move":
    CGSMoveWindowsToManagedSpace(CGSMainConnectionID(), [NSNumber(value: Int(a[2])!)] as CFArray, UInt64(a[3])!)
case "space-switch":
    guard let d = spaces().first, let uuid = d["Display Identifier"] as? String else { die("no display") }
    CGSManagedDisplaySetCurrentSpace(CGSMainConnectionID(), uuid as CFString, UInt64(a[2])!)
case "spaces":
    let d = try! JSONSerialization.data(withJSONObject: spaces().map { s in
        ["display": s["Display Identifier"] ?? "", "current": (s["Current Space"] as? [String: Any])?["ManagedSpaceID"] ?? 0,
         "spaces": ((s["Spaces"] as? [[String: Any]]) ?? []).map { ["id": $0["ManagedSpaceID"] ?? 0, "type": $0["type"] ?? 0] }]
    }, options: [.sortedKeys])
    print(String(data: d, encoding: .utf8)!)
case "mc-add":
    func key(_ code: CGKeyCode, _ down: Bool, _ flags: CGEventFlags = []) {
        let e = CGEvent(keyboardEventSource: CGEventSource(stateID: .hidSystemState), virtualKey: code, keyDown: down)
        e?.flags = flags
        e?.post(tap: .cghidEventTap)
    }
    key(126, true, .maskControl); key(126, false, .maskControl)
    Thread.sleep(forTimeInterval: 2.0)
    func find(_ e: AXUIElement, _ depth: Int) -> AXUIElement? {
        var d: CFTypeRef?
        AXUIElementCopyAttributeValue(e, kAXDescriptionAttribute as CFString, &d)
        if let s = d as? String, s.contains("Add Desktop") { return e }
        if depth > 8 { return nil }
        var c: CFTypeRef?
        guard AXUIElementCopyAttributeValue(e, kAXChildrenAttribute as CFString, &c) == .success, let kids = c as? [AXUIElement] else { return nil }
        for k in kids { if let f = find(k, depth + 1) { return f } }
        return nil
    }
    guard let dock = NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.dock").first else { die("no dock") }
    if let btn = find(AXUIElementCreateApplication(dock.processIdentifier), 0) {
        AXUIElementPerformAction(btn, kAXPressAction as CFString)
        Thread.sleep(forTimeInterval: 1.0)
    } else { key(53, true); key(53, false); die("Add Desktop button not found") }
    key(53, true); key(53, false)
    Thread.sleep(forTimeInterval: 1.0)
default: die("unknown command \(a[1])")
}
