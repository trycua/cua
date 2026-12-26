import AppKit
import Testing

@testable import lume

@MainActor
@Test("Linux desktop shortcuts send a balanced Control chord without requiring SSH or VNC")
func linuxDesktopClipboard() throws {
    for shortcut in [NativeClipboardShortcut.copy, .paste] {
        let events = try #require(shortcut.linuxEvents(terminal: false, held: [], windowNumber: 0))
        #expect(events.map(\.type) == [.flagsChanged, .keyDown, .keyUp, .flagsChanged])
        let key: UInt16 = shortcut == .copy ? 8 : 9
        #expect(events.map(\.keyCode) == [59, key, key, 59])
        #expect(events[1].modifierFlags.intersection(.deviceIndependentFlagsMask) == .control)
        #expect(events.last?.modifierFlags.isEmpty == true)
    }
}

@MainActor
@Test("Linux terminal shortcuts release and restore either Command key around Control-Shift")
func linuxTerminalClipboard() throws {
    for (mask, code) in [(NX_DEVICELCMDKEYMASK, 55), (NX_DEVICERCMDKEYMASK, 54)] {
        let held = NSEvent.ModifierFlags(rawValue: UInt(mask)).union(.command)
        let events = try #require(
            NativeClipboardShortcut.copy.linuxEvents(terminal: true, held: held, windowNumber: 0))
        #expect(events.map(\.keyCode) == [UInt16(code), 59, 56, 8, 8, 56, 59, UInt16(code)])
        #expect(events[0].modifierFlags.isEmpty)
        #expect(events[3].modifierFlags.intersection(.deviceIndependentFlagsMask) == [.control, .shift])
        #expect(events[6].modifierFlags.isEmpty)
        #expect(events[7].modifierFlags == held)
    }
}
