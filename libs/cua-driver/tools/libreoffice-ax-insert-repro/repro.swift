// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

// Minimal standalone repro: LibreOffice Calc on macOS aborts in
// ImpEditEngine::ImpInsertText when an accessibility client writes
// AXSelectedText into the formula bar's input line (trycua/cua#7552).
//
// Run with nothing but the Xcode command line tools:
//
//   swift repro.swift [--soffice PATH] [--iterations N] [--label TEXT]
//
// The terminal running it needs Accessibility permission (System Settings >
// Privacy & Security > Accessibility). The script starts a fresh Calc
// document, finds the input line, and repeats two writes through the public
// AX API: a plain insert, then a replace of the selected text. It never posts
// a key or mouse event. It exits 1 when soffice died, printing the newest
// soffice crash report; 0 when soffice survived every iteration with every
// focus, insert, whole-line selection and replace applied and read back; and
// 2 when a step was rejected or did not apply, so the abort was not exercised.

import ApplicationServices
import Foundation

func arg(_ name: String) -> String? {
    let args = CommandLine.arguments
    guard let i = args.firstIndex(of: name), i + 1 < args.count else { return nil }
    return args[i + 1]
}

let sofficePath = arg("--soffice") ?? "/Applications/LibreOffice.app/Contents/MacOS/soffice"
let iterations = Int(arg("--iterations") ?? "") ?? 20
let label = (arg("--label") ?? "Input line").lowercased()

func say(_ line: String) {
    print(line)
    fflush(stdout)
}

guard iterations > 0 else {
    say("--iterations must be a positive number.")
    exit(2)
}

guard AXIsProcessTrusted() else {
    say("This terminal has no Accessibility permission; grant it and run again.")
    exit(2)
}

func attr(_ el: AXUIElement, _ name: String) -> CFTypeRef? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(el, name as CFString, &value) == .success else {
        return nil
    }
    return value
}

func string(_ el: AXUIElement, _ name: String) -> String {
    (attr(el, name) as? String) ?? ""
}

func children(_ el: AXUIElement) -> [AXUIElement] {
    (attr(el, kAXChildrenAttribute) as? [AXUIElement]) ?? []
}

/// Depth-first search for the formula bar's input line: a text role whose
/// description, title or help names it.
func findInputLine(_ root: AXUIElement, depth: Int = 0) -> AXUIElement? {
    if depth > 25 { return nil }
    let role = string(root, kAXRoleAttribute)
    if role == kAXTextAreaRole || role == kAXTextFieldRole {
        let names = [kAXDescriptionAttribute, kAXTitleAttribute, kAXHelpAttribute]
            .map { string(root, $0).lowercased() }
        if names.contains(where: { $0.contains(label) }) { return root }
    }
    for child in children(root) {
        if let found = findInputLine(child, depth: depth + 1) { return found }
    }
    return nil
}

// A private profile keeps the run away from the user's LibreOffice settings
// and documents, and skips document recovery.
let profile = FileManager.default.temporaryDirectory
    .appendingPathComponent("lo-ax-repro-\(getpid())")
let soffice = Process()
soffice.executableURL = URL(fileURLWithPath: sofficePath)
soffice.arguments = [
    "-env:UserInstallation=\(profile.absoluteString)",
    "--calc", "--norestore", "--nologo", "--nofirststartwizard",
]
do {
    try soffice.run()
} catch {
    say("Could not start \(sofficePath): \(error)")
    exit(2)
}
let pid = soffice.processIdentifier
say("Started soffice, pid \(pid).")
let app = AXUIElementCreateApplication(pid)

// Wait for the Calc window and its input line.
var inputLine: AXUIElement?
for _ in 0..<120 where inputLine == nil {
    Thread.sleep(forTimeInterval: 0.5)
    for window in (attr(app, kAXWindowsAttribute) as? [AXUIElement]) ?? [] {
        if let found = findInputLine(window) {
            inputLine = found
            break
        }
    }
}
guard let field = inputLine else {
    say("No text element labelled \"\(label)\" appeared; pass --label to match your locale.")
    soffice.terminate()
    exit(2)
}
say("Found the input line: \(string(field, kAXRoleAttribute)).")

func newestCrashReport(after start: Date) -> URL? {
    let dir = FileManager.default.homeDirectoryForCurrentUser
        .appendingPathComponent("Library/Logs/DiagnosticReports")
    let files = (try? FileManager.default.contentsOfDirectory(
        at: dir, includingPropertiesForKeys: [.contentModificationDateKey])) ?? []
    return files
        .filter { $0.lastPathComponent.lowercased().hasPrefix("soffice") }
        .compactMap { url -> (URL, Date)? in
            let date = (try? url.resourceValues(forKeys: [.contentModificationDateKey]))?
                .contentModificationDate
            return date.flatMap { $0 >= start ? (url, $0) : nil }
        }
        .max { $0.1 < $1.1 }?.0
}

func died(_ step: String, started: Date) -> Never {
    say("soffice died after \(step) (exit status \(soffice.terminationStatus)).")
    // ReportCrash writes the report a few seconds after the process dies.
    for _ in 0..<20 {
        if let report = newestCrashReport(after: started) {
            say("Crash report: \(report.path)")
            exit(1)
        }
        Thread.sleep(forTimeInterval: 0.5)
    }
    say("No soffice crash report appeared in ~/Library/Logs/DiagnosticReports.")
    exit(1)
}

/// The AX request did not do what the repro needs, and soffice is still
/// running: the run proves nothing, so it is a setup failure, not a pass.
func setupFailed(_ step: String) -> Never {
    say("Setup failed: \(step). The abort was not exercised.")
    soffice.terminate()
    exit(2)
}

/// Check death first: a write that kills soffice often also returns an error.
func check(_ err: AXError, _ step: String, started: Date) {
    Thread.sleep(forTimeInterval: 0.3)
    if !soffice.isRunning { died(step, started: started) }
    if err != .success { setupFailed("\(step) returned AXError \(err.rawValue)") }
}

let started = Date()
for i in 1...iterations {
    let focus = AXUIElementSetAttributeValue(
        field, kAXFocusedAttribute as CFString, kCFBooleanTrue)
    check(focus, "focusing the input line in iteration \(i)", started: started)

    // 1. Plain insert at the caret.
    let insert = AXUIElementSetAttributeValue(
        field, kAXSelectedTextAttribute as CFString, "repro\(i)" as CFString)
    check(insert, "the plain insert of iteration \(i)", started: started)
    let value = string(field, kAXValueAttribute)
    say("[\(i)] insert done, value \"\(value)\"")
    if !value.contains("repro\(i)") {
        setupFailed("the plain insert of iteration \(i) did not show in the input line")
    }

    // 2. Select everything in the line, then replace the selection.
    let length = (value as NSString).length
    var range = CFRange(location: 0, length: length)
    guard let rangeValue = AXValueCreate(.cfRange, &range) else {
        setupFailed("could not build the selection range")
    }
    let select = AXUIElementSetAttributeValue(
        field, kAXSelectedTextRangeAttribute as CFString, rangeValue)
    check(select, "selecting the line in iteration \(i)", started: started)
    let selected = string(field, kAXSelectedTextAttribute)
    if selected.isEmpty || selected != value {
        setupFailed("the selection in iteration \(i) does not cover the whole line")
    }
    let replacement = "replaced\(i)"
    let replace = AXUIElementSetAttributeValue(
        field, kAXSelectedTextAttribute as CFString, replacement as CFString)
    check(replace, "the replace of iteration \(i)", started: started)
    let after = string(field, kAXValueAttribute)
    if after != replacement {
        setupFailed("the replace of iteration \(i) left \"\(after)\", not \"\(replacement)\"")
    }
    say("[\(i)] replaced the whole line (\((selected as NSString).length) chars)")
}

say("soffice survived \(iterations) iterations of insert and replace; the abort did not reproduce.")
soffice.terminate()
exit(0)
