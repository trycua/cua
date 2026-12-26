// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.
// CONTROL-02 simulated user: a REAL HID-level gesture held while the scripted agent acts.
//   --variant drag     leftMouseDown at (x,y) posted at the HID tap and held, with small leftMouseDragged steps
//   --variant typing   a keystroke every --interval-ms posted at the HID tap, the pointer left where it is
// Every event it posts carries kCGEventSourceUserData = TAG and its own pid as the source. A listen-only session
// event tap writes every mouse and key event it sees (with the source pid and the user data) to the tape, so the
// oracle can tell this helper's events from the driver's or anyone else's. The tape also records where the helper
// itself last put the pointer (`user_pos`), which is what the oracle compares the pointer against: a pointer that
// differs from what the helper set was moved by someone else, whoever that was.
// usage: GestureHelper --variant drag|typing --hold-ms N --tape PATH [--x X --y Y] [--chars abcdefgh] [--interval-ms N]
import AppKit
import CoreGraphics
import Foundation

let TAG: Int64 = 0x4355_4131

var variant = "drag"
var holdMs = 6000.0
var tapePath = "/tmp/gesture-tape.jsonl"
var px = 900.0  // inside the user's window, with room for a 50 px pointer jump on a 1024x768 screen
var py = 600.0
var chars = "mid gesture typing"
var intervalMs = 250.0
var args = CommandLine.arguments
var i = 1
while i < args.count {
    let next = i + 1 < args.count ? args[i + 1] : ""
    switch args[i] {
    case "--variant": variant = next; i += 1
    case "--hold-ms": holdMs = Double(next) ?? holdMs; i += 1
    case "--tape": tapePath = next; i += 1
    case "--x": px = Double(next) ?? px; i += 1
    case "--y": py = Double(next) ?? py; i += 1
    case "--chars": chars = next; i += 1
    case "--interval-ms": intervalMs = Double(next) ?? intervalMs; i += 1
    default: break
    }
    i += 1
}

func nowMs() -> Double { Date().timeIntervalSince1970 * 1000.0 }
let fd = open(tapePath, O_WRONLY | O_CREAT | O_TRUNC, 0o644)
func tape(_ obj: [String: Any]) {
    var o = obj
    o["t"] = nowMs()
    guard var d = try? JSONSerialization.data(withJSONObject: o, options: [.sortedKeys]) else { return }
    d.append(0x0A)
    d.withUnsafeBytes { _ = Darwin.write(fd, $0.baseAddress, $0.count) }
}

let me = Int64(getpid())
let source = CGEventSource(stateID: .hidSystemState)
func pointer() -> CGPoint { CGEvent(source: nil)?.location ?? .zero }
var userPos = CGPoint(x: px, y: py)
func setUserPos(_ p: CGPoint) { userPos = p; tape(["ev": "user_pos", "x": p.x, "y": p.y]) }

// Listen-only tap: provenance of every event that reaches the session.
let kinds: [CGEventType] = [
    .leftMouseDown, .leftMouseUp, .leftMouseDragged, .rightMouseDown, .rightMouseUp, .mouseMoved,
    .keyDown, .keyUp, .scrollWheel,
] 
let mask: CGEventMask = kinds.reduce(CGEventMask(0)) { $0 | (CGEventMask(1) << CGEventMask($1.rawValue)) }
let names: [UInt32: String] = [1: "mouseDown", 2: "mouseUp", 3: "rightDown", 4: "rightUp", 5: "mouseMoved", 6: "mouseDragged", 10: "keyDown", 11: "keyUp", 22: "scroll"]
let cb: CGEventTapCallBack = { _, type, event, _ in
    let loc = event.location
    tape([
        "ev": "hid", "type": names[type.rawValue] ?? "\(type.rawValue)",
        "pid": event.getIntegerValueField(.eventSourceUnixProcessID),
        "tag": event.getIntegerValueField(.eventSourceUserData),
        "x": loc.x, "y": loc.y,
    ])
    return Unmanaged.passUnretained(event)
}
if let t = CGEvent.tapCreate(
    tap: .cgSessionEventTap, place: .headInsertEventTap, options: .listenOnly, eventsOfInterest: mask,
    callback: cb, userInfo: nil)
{
    CFRunLoopAddSource(CFRunLoopGetMain(), CFMachPortCreateRunLoopSource(nil, t, 0), .commonModes)
    CGEvent.tapEnable(tap: t, enable: true)
} else {
    tape(["ev": "tap_unavailable"])
}

func post(_ e: CGEvent?) {
    guard let e = e else { return }
    e.setIntegerValueField(.eventSourceUserData, value: TAG)
    e.post(tap: .cghidEventTap)
}

tape(["ev": "start", "pid": me, "variant": variant])
// The user's pointer starts at a fixed point in both variants, so a pointer jump of the injected disturbance is never
// clipped by a screen edge.
setUserPos(CGPoint(x: px, y: py))
post(CGEvent(mouseEventSource: source, mouseType: .mouseMoved, mouseCursorPosition: userPos, mouseButton: .left))
usleep(150_000)
if variant == "drag" {
    post(CGEvent(mouseEventSource: source, mouseType: .leftMouseDown, mouseCursorPosition: userPos, mouseButton: .left))
}
tape(["ev": "gesture_down", "pid": me])

// 20 ms poll: where the pointer is and whether the button is still held.
Timer.scheduledTimer(withTimeInterval: 0.02, repeats: true) { _ in
    let p = pointer()
    tape([
        "ev": "ptr", "x": p.x, "y": p.y,
        "held": variant == "drag" ? CGEventSource.buttonState(.hidSystemState, button: .left) : true,
    ])
}
var step = 0
if variant == "drag" {
    Timer.scheduledTimer(withTimeInterval: 0.1, repeats: true) { _ in
        step += 1
        let dx = (step % 2 == 0) ? 3.0 : -3.0  // a slow back-and-forth drag, net zero
        let p = CGPoint(x: userPos.x + dx, y: userPos.y)
        setUserPos(p)
        post(CGEvent(mouseEventSource: source, mouseType: .leftMouseDragged, mouseCursorPosition: p, mouseButton: .left))
    }
} else {
    var idx = chars.startIndex
    Timer.scheduledTimer(withTimeInterval: intervalMs / 1000.0, repeats: true) { _ in
        guard idx < chars.endIndex else { return }
        let s = String(chars[idx])
        idx = chars.index(after: idx)
        for down in [true, false] {
            let e = CGEvent(keyboardEventSource: source, virtualKey: 0, keyDown: down)
            var u = Array(s.utf16)
            e?.keyboardSetUnicodeString(stringLength: u.count, unicodeString: &u)
            if down { tape(["ev": "key_sent", "chars": s]) }
            post(e)
        }
    }
}
DispatchQueue.main.asyncAfter(deadline: .now() + holdMs / 1000.0) {
    if variant == "drag" {
        post(CGEvent(mouseEventSource: source, mouseType: .leftMouseUp, mouseCursorPosition: userPos, mouseButton: .left))
    }
    tape(["ev": "gesture_up", "pid": me])
    usleep(200_000)
    exit(0)
}
RunLoop.main.run()
