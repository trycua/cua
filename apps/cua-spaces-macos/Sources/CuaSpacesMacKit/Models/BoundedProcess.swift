// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import Darwin
import Foundation

/// What a child process prints, read without ever waiting for it.
///
/// Reading to the end of a pipe waits for every process that holds its write
/// end, not just the child: a background process the child left behind (a
/// daemon it started) keeps it open for as long as it lives. So `drain` only
/// takes what has arrived. Called while the child runs, a full pipe never
/// blocks it; called once it exited, everything it wrote is there.
final class PipeDrain: @unchecked Sendable {
    let pipe = Pipe()
    private let limit: Int
    private let lock = NSLock()
    private var data = Data()

    /// Keeps the first `limit` bytes; the rest is read and dropped.
    init(limit: Int = BoundedProcess.outputLimit) {
        self.limit = limit
        let fd = pipe.fileHandleForReading.fileDescriptor
        _ = fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK)
    }

    /// Takes what has arrived. True when there was something.
    @discardableResult
    func drain() -> Bool {
        lock.withLock {
            let fd = pipe.fileHandleForReading.fileDescriptor
            var chunk = [UInt8](repeating: 0, count: 1 << 16)
            var took = 0
            // Bounded, so a child that never stops printing cannot hold the
            // caller here past its deadline.
            while took < 1 << 22 {
                let n = read(fd, &chunk, chunk.count)
                if n < 0, errno == EINTR { continue }
                guard n > 0 else { break }
                took += n
                let room = limit - data.count
                if room > 0 { data.append(contentsOf: chunk.prefix(min(n, room))) }
            }
            return took > 0
        }
    }

    var text: String { lock.withLock { String(decoding: data, as: UTF8.self) } }
}

/// Runs a command that always ends: by itself, or stopped at its timeout
/// (SIGTERM, then SIGKILL). Its output is bounded, and neither a process it
/// leaves behind nor one that ignores its input can hold the caller.
enum BoundedProcess {
    static let outputLimit = 1 << 20
    /// How long a stopped command has to end by itself.
    static let grace: TimeInterval = 2

    struct Output: Sendable {
        /// The exit status; -1 when it did not start or had to be stopped.
        var status: Int32 = -1
        var stdout = ""
        var stderr = ""
        var timedOut = false
        /// Why it could not start.
        var launchFailure: String?
    }

    /// Blocks until the command ended: call off the main thread. `input` goes
    /// to its standard input, which is empty without one.
    static func run(_ executable: String, _ arguments: [String], input: Data? = nil,
                    timeout: TimeInterval, outputLimit: Int = outputLimit) -> Output {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: executable)
        process.arguments = arguments
        let out = PipeDrain(limit: outputLimit), err = PipeDrain(limit: outputLimit)
        process.standardOutput = out.pipe
        process.standardError = err.pipe
        let stdin = input.map { _ in Pipe() }
        process.standardInput = stdin ?? FileHandle.nullDevice
        let done = DispatchSemaphore(value: 0)
        process.terminationHandler = { _ in done.signal() }
        do { try process.run() } catch { return Output(launchFailure: error.localizedDescription) }

        var writer = stdin.map { Writer($0.fileHandleForWriting, input ?? Data()) }
        var result = Output()
        /// Feeds and drains until it ended or `seconds` passed.
        func ended(within seconds: TimeInterval) -> Bool {
            let deadline = DispatchTime.now() + seconds
            while true {
                writer?.write()
                if writer?.isDone == true { writer = nil }
                let read = out.drain()
                let busy = err.drain() || read
                if done.wait(timeout: min(deadline, .now() + (busy ? 0.001 : 0.01))) == .success { return true }
                if DispatchTime.now() >= deadline { return false }
            }
        }
        if !ended(within: timeout) {
            result.timedOut = true
            process.terminate()
            if !ended(within: grace), process.isRunning {
                kill(process.processIdentifier, SIGKILL)
                _ = ended(within: grace)
            }
        }
        out.drain()
        err.drain()
        // Ended by itself; a stopped one has no status of its own.
        if !result.timedOut { result.status = process.terminationStatus }
        result.stdout = out.text
        result.stderr = err.text
        return result
    }

    /// `run` for async callers, on a thread that may block.
    static func result(_ executable: String, _ arguments: [String], input: Data? = nil,
                       timeout: TimeInterval, outputLimit: Int = outputLimit) async -> Output {
        await withCheckedContinuation { done in
            DispatchQueue.global(qos: .userInitiated).async {
                done.resume(returning: run(executable, arguments, input: input, timeout: timeout,
                                           outputLimit: outputLimit))
            }
        }
    }

    /// Hands a command its input as it takes it, then ends it.
    private struct Writer {
        private let handle: FileHandle
        private var left: Data
        private(set) var isDone = false

        init(_ handle: FileHandle, _ data: Data) {
            self.handle = handle
            left = data
            let fd = handle.fileDescriptor
            _ = fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK)
            // A command that exits without reading is an error here, never a
            // SIGPIPE that ends the app.
            _ = fcntl(fd, F_SETNOSIGPIPE, 1)
        }

        mutating func write() {
            while !left.isEmpty {
                let n = left.withUnsafeBytes { Darwin.write(handle.fileDescriptor, $0.baseAddress, $0.count) }
                if n < 0, errno == EINTR { continue }
                if n < 0, errno == EAGAIN { return }
                guard n > 0 else { break }
                left = Data(left.dropFirst(n))
            }
            try? handle.close()
            isDone = true
        }
    }
}
