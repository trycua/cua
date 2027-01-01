import Foundation
import Testing

@testable import lume

@Test("Guest copy wait command succeeds only after the pasteboard changes")
func guestClipboardWaitCommandDetectsChange() throws {
    let command = ClipboardWatcher.guestClipboardWaitCommand(
        after: 41,
        attempts: 3,
        changeCountExpression: "42"
    )
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/bin/sh")
    process.arguments = ["-c", command]
    process.standardOutput = Pipe()
    process.standardError = Pipe()
    try process.run()
    process.waitUntilExit()

    #expect(process.terminationStatus == 0)
}

@Test("Guest copy wait command reports a distinct timeout")
func guestClipboardWaitCommandTimesOut() throws {
    let command = ClipboardWatcher.guestClipboardWaitCommand(
        after: 41,
        attempts: 1,
        changeCountExpression: "41"
    )
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/bin/sh")
    process.arguments = ["-c", command]
    try process.run()
    process.waitUntilExit()

    #expect(process.terminationStatus == 75)
}

/// Runs `command` as the guest's sshd does, without a locale, with stand-ins
/// for `pbcopy` and `pbpaste` that, like the real ones, take text for UTF-8
/// only in a UTF-8 locale.
private func runAsGuest(_ command: String) throws -> String {
    let bin = FileManager.default.temporaryDirectory
        .appendingPathComponent("lume-clipboard-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: bin, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: bin) }
    let locale = #"case "$LC_ALL" in *.UTF-8) ;; *) echo garbled; exit 0;; esac"#
    for (name, body) in [("pbcopy", "cat"), ("pbpaste", "printf 'h\\303\\251'")] {
        let tool = bin.appendingPathComponent(name)
        try Data("#!/bin/sh\n\(locale)\n\(body)\n".utf8).write(to: tool)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: tool.path)
    }
    let output = Pipe()
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/bin/sh")
    process.arguments = ["-c", command]
    process.environment = ["PATH": "\(bin.path):/usr/bin:/bin"]
    process.standardOutput = output
    try process.run()
    let data = output.fileHandleForReading.readDataToEndOfFile()
    process.waitUntilExit()
    return String(decoding: data, as: UTF8.self)
}

@Test("Text beyond ASCII is sent to the guest as UTF-8", arguments: [1, 40_000])
func guestTextWriteIsUTF8(repeats: Int) throws {
    let text = String(repeating: "h\u{e9}", count: repeats)
    let output = try runAsGuest(ClipboardWatcher.guestTextWriteCommand(Data(text.utf8)))
    #expect(output == text)
}

@Test("Text beyond ASCII is read from the guest as UTF-8")
func guestTextReadIsUTF8() throws {
    // No image on the clipboard, whatever this Mac's holds.
    let command = ClipboardWatcher.guestReadCommand()
        .replacingOccurrences(of: "/usr/bin/osascript", with: "/usr/bin/false")
    let lines = try runAsGuest(command).split(separator: "\n")
    #expect(lines.first == "TEXT")
    let data = try #require(lines.last.flatMap { Data(base64Encoded: String($0)) })
    #expect(String(decoding: data, as: UTF8.self) == "h\u{e9}")
}

/// A guest whose clipboard changed once, and whose reads end as told.
private actor FakeGuestClipboard {
    private var reads: [Result<SSHResult, SSHError>]
    private(set) var readCount = 0
    private var countQueries = 0

    init(reads: [Result<SSHResult, SSHError>]) { self.reads = reads }

    func run(_ command: String) throws -> SSHResult {
        if command.contains("changeCount") {
            countQueries += 1
            return SSHResult(exitCode: 0, output: countQueries == 1 ? "1" : "2")
        }
        readCount += 1
        return try reads.removeFirst().get()
    }
}

@Test("A copy in the guest is read again after a failed read, but not after an answer")
func failedGuestReadIsRetried() async {
    let empty = SSHResult(exitCode: 0, output: "TEXT\n")
    let guest = FakeGuestClipboard(reads: [
        .failure(.connectionFailed("reset")), .failure(.timeout), .success(empty),
    ])
    let watcher = ClipboardWatcher(
        vmName: "vm", storage: nil, macAddress: nil,
        guestCommand: { command, _ in try await guest.run(command) })
    await watcher.initializeState()
    await watcher.syncBidirectional()
    #expect(await guest.readCount == 0)
    for expected in [1, 2, 3, 3, 3] {
        await watcher.syncBidirectional()
        #expect(await guest.readCount == expected)
    }
}

@Test("A guest clipboard too large to transfer is not read over and over")
func oversizedGuestReadIsNotRetried() async {
    let guest = FakeGuestClipboard(reads: [.failure(.outputLimitExceeded(1))])
    let watcher = ClipboardWatcher(
        vmName: "vm", storage: nil, macAddress: nil,
        guestCommand: { command, _ in try await guest.run(command) })
    await watcher.initializeState()
    for _ in 0..<4 { await watcher.syncBidirectional() }
    #expect(await guest.readCount == 1)
}

/// A guest that fails to answer while `isReachable` is false, as one does
/// until it has booted, and whose clipboard never changes.
private actor UnreliableGuest {
    var isReachable = false

    func setReachable(_ reachable: Bool) { isReachable = reachable }

    func run() throws -> SSHResult {
        guard isReachable else { throw SSHError.connectionFailed("refused") }
        return SSHResult(exitCode: 0, output: "1")
    }
}

@Test("Polling slows down while the guest fails, and speeds up once it answers")
func pollingRecoversWithoutACopy() async {
    let guest = UnreliableGuest()
    let watcher = ClipboardWatcher(
        vmName: "vm", storage: nil, macAddress: nil,
        guestCommand: { _, _ in try await guest.run() })
    await watcher.initializeState()
    let normal = await watcher.currentPollInterval()

    // Before the first answer (the guest boots), then after it (a reboot).
    for _ in 0..<2 {
        await guest.setReachable(false)
        for _ in 0..<3 { await watcher.syncBidirectional() }
        #expect(await watcher.currentPollInterval() > normal)

        await guest.setReachable(true)
        await watcher.syncBidirectional()
        #expect(await watcher.currentPollInterval() == normal)
    }
}

@Test("Failures with answers in between do not slow polling down")
func isolatedFailuresDoNotAddUp() async {
    let guest = UnreliableGuest()
    let watcher = ClipboardWatcher(
        vmName: "vm", storage: nil, macAddress: nil,
        guestCommand: { _, _ in try await guest.run() })
    await watcher.initializeState()
    let normal = await watcher.currentPollInterval()

    for _ in 0..<4 {
        await guest.setReachable(false)
        await watcher.syncBidirectional()
        await guest.setReachable(true)
        await watcher.syncBidirectional()
    }
    #expect(await watcher.currentPollInterval() == normal)
}
