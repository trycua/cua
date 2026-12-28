import ArgumentParser
import Darwin
import Foundation
import Testing

@testable import lume

@Suite("Daemon log files")
final class DaemonLogsTests {
    private let root: URL
    private let path: String

    init() throws {
        root = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-daemon-logs-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        path = root.appendingPathComponent("daemon.log").path
    }

    deinit { try? FileManager.default.removeItem(at: root) }

    private func write(_ text: String) throws { try write(Data(text.utf8)) }

    private func write(_ data: Data) throws { try data.write(to: URL(fileURLWithPath: path)) }

    private func append(_ data: Data) throws {
        let handle = try FileHandle(forWritingTo: URL(fileURLWithPath: path))
        defer { try? handle.close() }
        try handle.seekToEnd()
        try handle.write(contentsOf: data)
    }

    private func info(
        lines: Int? = nil, maxBytes: UInt64 = DaemonLogs.maxResponseBytes
    ) -> String? {
        DaemonLogs.response(
            type: "info", lines: lines, infoPath: path, errorPath: path, maxBytes: maxBytes)["info"]
    }

    // MARK: - Reading

    @Test("The last lines are counted like tail does")
    func lastLines() throws {
        try write("one\ntwo\nthree\n")
        #expect(info() == "one\ntwo\nthree\n")
        #expect(info(lines: 2) == "two\nthree\n")
        #expect(info(lines: 3) == "one\ntwo\nthree\n")
        #expect(info(lines: .max) == "one\ntwo\nthree\n")
        #expect(info(lines: 0) == "")
        #expect(info(lines: -1) == "")
        try write("")
        #expect(info(lines: 2) == "")
    }

    @Test("Lines longer than one read are found")
    func linesAcrossChunks() throws {
        let long = String(repeating: "x", count: LogFile.chunkSize * 2 + 7)
        try write("first\n\(long)\nlast\n")
        #expect(info(lines: 1) == "last\n")
        #expect(info(lines: 2) == "\(long)\nlast\n")
        #expect(info(lines: 3) == "first\n\(long)\nlast\n")
        try write(String(repeating: "x", count: LogFile.chunkSize - 1) + "\nab\n")
        #expect(info(lines: 1) == "ab\n")
    }

    @Test("A response carries a bounded end of the log, from a whole line on")
    func boundedResponse() throws {
        try write("dropped\ncut through\nkept\nlast\n")
        #expect(info(maxBytes: 15) == "kept\nlast\n")
        #expect(info(lines: 100, maxBytes: 15) == "kept\nlast\n")
        #expect(info(lines: 1, maxBytes: 15) == "last\n")
        try write("one single line\n")
        #expect(info(maxBytes: 5) == "line\n")

        try write(String(repeating: "0123456789abcde\n", count: 100_000))
        let content = try #require(info())
        #expect(content.utf8.count <= Int(DaemonLogs.maxResponseBytes))
        #expect(content.utf8.count > Int(DaemonLogs.maxResponseBytes) - 32)
    }

    @Test("A byte that is not UTF-8 does not hide the log")
    func invalidUTF8() throws {
        try write(Data("before\n".utf8) + [0xff] + Data("after\n".utf8))
        #expect(info() == "before\n\u{FFFD}after\n")
    }

    @Test("A symlink, FIFO or directory is refused without blocking")
    func notRegularFiles() throws {
        let secret = root.appendingPathComponent("secret")
        try Data("secret".utf8).write(to: secret)
        try FileManager.default.createSymbolicLink(
            atPath: path, withDestinationPath: secret.path)
        #expect(info()?.contains("is not a regular file") == true)
        #expect(info()?.contains("secret") == false)
        #expect(unlink(path) == 0)
        #expect(mkfifo(path, 0o600) == 0)
        #expect(info()?.contains("is not a regular file") == true)
        #expect(unlink(path) == 0)
        #expect(mkdir(path, 0o700) == 0)
        #expect(info()?.contains("is not a regular file") == true)
        #expect(rmdir(path) == 0)
        #expect(info() == "Info log file not found")
    }

    @Test("lume logs refuses a negative line count")
    func negativeLineOption() throws {
        for command in ["info", "error", "all"] {
            #expect(throws: (any Error).self) {
                try Logs.parseAsRoot([command, "--lines=-1"])
            }
            #expect(throws: Never.self) { try Logs.parseAsRoot([command, "--lines=0"]) }
        }
    }

    // MARK: - Following

    private func events(_ follower: inout LogFollower) throws -> [LogFollower.Event] {
        var events: [LogFollower.Event] = []
        try follower.poll { events.append($0) }
        return events
    }

    @Test("What is appended is delivered once, whatever its bytes")
    func followAppends() throws {
        try write("one\ntwo\n")
        var follower = try LogFollower(path: path, initialLines: 1)
        // Written between the start and the first poll.
        try append(Data("three\n".utf8))
        #expect(try events(&follower) == [.appended(Data("two\nthree\n".utf8))])
        #expect(try events(&follower) == [])

        // A character written in two halves.
        let character = Data("\u{e9}".utf8)
        try append(character.prefix(1))
        #expect(try events(&follower) == [.appended(character.prefix(1))])
        try append(character.suffix(1))
        #expect(try events(&follower) == [.appended(character.suffix(1))])
    }

    @Test("What is appended during a poll waits for the next one")
    func appendDuringPoll() throws {
        try write("one\n")
        var follower = try LogFollower(path: path, initialLines: 1)
        var seen: [LogFollower.Event] = []
        try follower.poll {
            seen.append($0)
            try append(Data("two\n".utf8))
        }
        #expect(seen == [.appended(Data("one\n".utf8))])
        #expect(try events(&follower) == [.appended(Data("two\n".utf8))])
        #expect(try events(&follower) == [])
    }

    @Test("A truncated log is followed from its start")
    func followTruncation() throws {
        try write("a long first line\n")
        var follower = try LogFollower(path: path, initialLines: 0)
        #expect(truncate(path, 0) == 0)
        try append(Data("new\n".utf8))
        #expect(try events(&follower) == [.rotated, .appended(Data("new\n".utf8))])
        #expect(try events(&follower) == [])
    }

    @Test("A replaced log is read to its end, then the new file is followed")
    func followReplacement() throws {
        try write("old\n")
        var follower = try LogFollower(path: path, initialLines: 0)
        try append(Data("last words\n".utf8))
        #expect(rename(path, path + ".1") == 0)
        // Longer than the old file, so its size alone shows no rotation.
        let new = Data("a new file that is longer than the old one\n".utf8)
        try write(new)
        #expect(
            try events(&follower)
                == [.appended(Data("last words\n".utf8)), .rotated, .appended(new)])
        #expect(try events(&follower) == [])
    }

    @Test("A log may be missing, appear, and be removed")
    func followMissing() throws {
        var follower = try LogFollower(path: path, initialLines: 10)
        #expect(!follower.exists)
        #expect(try events(&follower) == [])
        try write("one\n")
        #expect(try events(&follower) == [.appeared, .appended(Data("one\n".utf8))])
        #expect(unlink(path) == 0)
        #expect(try events(&follower) == [.removed])
        #expect(try events(&follower) == [])
    }
}
