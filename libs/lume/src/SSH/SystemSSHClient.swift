import Foundation

enum RemoteDesktopCopyError: Error, LocalizedError {
    case noFilesSelected
    case unavailableItem
    case duplicateNames
    case destinationExists
    case preparationFailed(String?)
    case transferFailed(String?)
    case commitFailed(String?)
    case timedOut

    var errorDescription: String? {
        switch self {
        case .noFilesSelected:
            return "No files were selected"
        case .unavailableItem:
            return "A dropped item is no longer available"
        case .duplicateNames:
            return "Dropped items must have unique names"
        case .destinationExists:
            return "An item with the same name already exists on the VM Desktop"
        case .preparationFailed(let detail):
            return detail.map { "Could not prepare the VM Desktop — \($0)" }
                ?? "Could not prepare the VM Desktop"
        case .transferFailed(let detail):
            return detail.map { "Could not copy the dropped items — \($0)" }
                ?? "Could not copy the dropped items"
        case .commitFailed(let detail):
            return detail.map { "Could not place the dropped items on the VM Desktop — \($0)" }
                ?? "Could not place the dropped items on the VM Desktop"
        case .timedOut:
            return "File copy timed out"
        }
    }
}

final class CopyProcessController: @unchecked Sendable {
    private enum StopReason {
        case cancelled
        case timedOut
    }

    private let lock = NSLock()
    private var process: Process?
    private var stopReason: StopReason?
    private var timeoutWorkItem: DispatchWorkItem?

    func register(_ process: Process) throws {
        lock.lock()
        defer { lock.unlock() }
        if stopReason == .cancelled {
            throw CancellationError()
        }
        if stopReason == .timedOut {
            throw RemoteDesktopCopyError.timedOut
        }
        self.process = process
    }

    func processDidStart(_ process: Process) {
        lock.lock()
        let shouldTerminate = self.process === process && stopReason != nil
        lock.unlock()
        if shouldTerminate, process.isRunning {
            process.terminate()
        }
    }

    func cancel() {
        requestStop(.cancelled, process: nil)
    }

    func timeOut(_ process: Process) {
        requestStop(.timedOut, process: process)
    }

    func scheduleTimeout(for process: Process, deadline: Date) {
        let remaining = deadline.timeIntervalSinceNow
        guard remaining > 0 else {
            timeOut(process)
            return
        }
        let workItem = DispatchWorkItem { [weak self, weak process] in
            guard let self, let process else { return }
            self.timeOut(process)
        }
        lock.lock()
        timeoutWorkItem?.cancel()
        timeoutWorkItem = workItem
        lock.unlock()
        DispatchQueue.global().asyncAfter(deadline: .now() + remaining, execute: workItem)
    }

    func finish(_ process: Process) throws {
        lock.lock()
        let reason = self.process === process ? stopReason : nil
        if self.process === process {
            self.process = nil
        }
        timeoutWorkItem?.cancel()
        timeoutWorkItem = nil
        lock.unlock()

        switch reason {
        case .cancelled:
            throw CancellationError()
        case .timedOut:
            throw RemoteDesktopCopyError.timedOut
        case nil:
            return
        }
    }

    private func requestStop(_ reason: StopReason, process expectedProcess: Process?) {
        lock.lock()
        guard expectedProcess == nil || process === expectedProcess else {
            lock.unlock()
            return
        }
        if expectedProcess != nil, process?.isRunning != true {
            lock.unlock()
            return
        }
        if stopReason == nil {
            stopReason = reason
        }
        let activeProcess = process
        lock.unlock()

        if let activeProcess, activeProcess.isRunning {
            activeProcess.terminate()
            let processIdentifier = activeProcess.processIdentifier
            DispatchQueue.global().asyncAfter(deadline: .now() + 2) {
                if activeProcess.isRunning {
                    kill(processIdentifier, SIGKILL)
                }
            }
        }
    }
}

/// Stops a command on its timeout or on request: SIGTERM, then SIGKILL after
/// the grace period.
private final class CommandStopController: @unchecked Sendable {
    private let lock = NSLock()
    private let process: Process
    private let killGracePeriod: TimeInterval
    private var timeoutWorkItem: DispatchWorkItem?
    private var killWorkItem: DispatchWorkItem?
    private var finished = false
    private var stopping = false
    private var didTimeOut = false

    init(process: Process, killGracePeriod: TimeInterval) {
        self.process = process
        self.killGracePeriod = killGracePeriod
    }

    func start(timeout: TimeInterval) {
        guard timeout > 0 && timeout.isFinite else { return }
        let workItem = DispatchWorkItem { [weak self] in
            self?.stop(timedOut: true)
        }
        lock.lock()
        guard !finished else {
            lock.unlock()
            return
        }
        timeoutWorkItem?.cancel()
        timeoutWorkItem = workItem
        lock.unlock()
        DispatchQueue.global(qos: .userInitiated).asyncAfter(
            deadline: .now() + timeout,
            execute: workItem
        )
    }

    /// Returns whether the command was stopped because it timed out.
    @discardableResult
    func finish() -> Bool {
        lock.lock()
        finished = true
        timeoutWorkItem?.cancel()
        timeoutWorkItem = nil
        killWorkItem?.cancel()
        killWorkItem = nil
        let timedOut = didTimeOut
        lock.unlock()
        return timedOut
    }

    func stop(timedOut: Bool = false) {
        lock.lock()
        guard !finished, !stopping, process.isRunning else {
            lock.unlock()
            return
        }
        stopping = true
        didTimeOut = timedOut
        let gracePeriod =
            killGracePeriod > 0 && killGracePeriod.isFinite ? killGracePeriod : 0
        let killItem: DispatchWorkItem?
        if gracePeriod > 0 {
            let item = DispatchWorkItem { [weak self] in
                self?.escalateKill()
            }
            killWorkItem = item
            killItem = item
        } else {
            killItem = nil
        }
        lock.unlock()

        if process.isRunning {
            process.terminate()
        }
        if let killItem {
            DispatchQueue.global(qos: .userInitiated).asyncAfter(
                deadline: .now() + gracePeriod,
                execute: killItem
            )
        } else {
            escalateKill()
        }
    }

    private func escalateKill() {
        lock.lock()
        defer { lock.unlock() }
        guard !finished else { return }
        let pid = process.processIdentifier
        if pid > 1 && process.isRunning {
            _ = kill(pid, SIGKILL)
        }
    }
}

/// Collects a command's stdout and stderr, up to `limit` bytes together.
private final class CommandOutputCollector: @unchecked Sendable {
    enum Stream { case stdout, stderr }

    private let limit: Int
    private let onLimit: @Sendable () -> Void
    private let lock = NSLock()
    private var stdout = Data()
    private var stderr = Data()
    private var stopped = false
    private var exceeded = false
    private var error: (any Error)?

    init(limit: Int, onLimit: @escaping @Sendable () -> Void) {
        self.limit = limit
        self.onLimit = onLimit
    }

    /// Reads `fd` until its end, an error, the limit or `stop`. Polls, so that
    /// `stop` works while a process outliving the command holds the pipe open,
    /// and the descriptor is never closed under a blocked read.
    func read(_ fd: Int32, into stream: Stream) {
        var buffer = [UInt8](repeating: 0, count: 64 * 1024)
        while !isStopped {
            var p = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
            let ready = poll(&p, 1, 100)
            if ready == 0 || (ready < 0 && errno == EINTR) { continue }
            let n = ready < 0 ? -1 : Darwin.read(fd, &buffer, buffer.count)
            if n < 0 {
                if errno == EINTR { continue }
                fail(POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO))
                return
            }
            if n == 0 { return }
            guard append(buffer[0..<n], to: stream) else {
                onLimit()
                return
            }
        }
    }

    func stop() {
        lock.lock()
        stopped = true
        lock.unlock()
    }

    func result() throws -> (stdout: Data, stderr: Data) {
        lock.lock()
        defer { lock.unlock() }
        if exceeded { throw SSHError.outputLimitExceeded(limit) }
        if let error { throw error }
        return (stdout, stderr)
    }

    private var isStopped: Bool {
        lock.lock()
        defer { lock.unlock() }
        return stopped
    }

    private func append(_ bytes: ArraySlice<UInt8>, to stream: Stream) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard !exceeded else { return false }
        guard stdout.count + stderr.count + bytes.count <= limit else {
            exceeded = true
            stopped = true
            stdout = Data()
            stderr = Data()
            return false
        }
        switch stream {
        case .stdout: stdout.append(contentsOf: bytes)
        case .stderr: stderr.append(contentsOf: bytes)
        }
        return true
    }

    private func fail(_ error: any Error) {
        lock.lock()
        defer { lock.unlock() }
        if self.error == nil { self.error = error }
    }
}

/// SSH client that delegates to the system's /usr/bin/ssh binary.
/// Used as a fallback when NIO SSH cannot establish a direct TCP connection
/// (e.g., in sandboxed environments where only system-signed binaries can
/// access certain network interfaces like vmnet).
///
/// Uses SSH_ASKPASS to provide password authentication non-interactively. The
/// askpass script holds no secret: it prints an environment variable that only
/// the ssh or scp process gets, so nothing secret is left on disk when Lume is
/// killed. No other user can read that environment, and with System Integrity
/// Protection on nor can this user's other processes. (An inherited pipe
/// cannot carry the password: ssh closes every descriptor above stderr when it
/// starts, and its standard input belongs to the command.)
public final class SystemSSHClient: Sendable {
    static let sshExecutablePath = "/usr/bin/ssh"
    static let scpExecutablePath = "/usr/bin/scp"
    static let defaultConnectTimeoutSeconds = 10
    static let passwordVariable = "LUME_SSH_ASKPASS_PASSWORD"

    private let host: String
    private let port: Int
    private let user: String
    private let password: String
    private let maxOutputBytes: Int

    public init(
        host: String,
        port: UInt16 = 22,
        user: String = "lume",
        password: String = "lume",
        maxOutputBytes: Int = SSHResult.defaultMaxOutputBytes
    ) {
        self.host = host
        self.port = Int(port)
        self.user = user
        self.password = password
        self.maxOutputBytes = maxOutputBytes
    }

    /// Execute a command on the remote host using Apple's `/usr/bin/ssh`.
    /// `standardInput` is sent to the command; a secret belongs there, not in
    /// `command`, which other users can read in the process list.
    /// Throws `SSHError.timeout` when the command is stopped by `timeout`, and
    /// `SSHError.commandFailed` when its output passes `maxOutputBytes`.
    public func execute(
        command: String, standardInput: Data? = nil, timeout: TimeInterval = 60
    ) throws -> SSHResult {
        let askpassPath = try Self.createAskpassScript()
        defer { try? FileManager.default.removeItem(atPath: askpassPath) }

        let process = makeExecuteProcess(
            command: command,
            askpassPath: askpassPath,
            timeout: timeout
        )

        return try Self.runCommand(
            process, standardInput: standardInput, timeout: timeout, maxOutputBytes: maxOutputBytes)
    }

    /// Execute a command on the remote host using `/usr/bin/ssh` without blocking
    /// the caller's executor.
    public func executeAsync(
        command: String, standardInput: Data? = nil, timeout: TimeInterval = 60
    ) async throws -> SSHResult {
        try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                do {
                    let result = try self.execute(
                        command: command, standardInput: standardInput, timeout: timeout)
                    continuation.resume(returning: result)
                } catch {
                    continuation.resume(throwing: error)
                }
            }
        }
    }

    func makeExecuteProcess(
        command: String,
        askpassPath: String,
        timeout: TimeInterval = 60
    ) -> Process {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: Self.sshExecutablePath)
        process.arguments = sshArguments(
            command: command,
            connectTimeout: Self.connectTimeoutSeconds(for: timeout)
        )

        process.environment = askpassEnvironment(askpassPath)
        return process
    }

    static func connectTimeoutSeconds(for timeout: TimeInterval) -> Int {
        guard timeout > 0 && timeout.isFinite else {
            return defaultConnectTimeoutSeconds
        }
        let roundedUp = Int(min(timeout.rounded(.up), TimeInterval(defaultConnectTimeoutSeconds)))
        return max(1, roundedUp)
    }

    /// Capture both streams while the child runs: either pipe can fill before it exits.
    /// Throws `SSHError.timeout` when `timeout` stopped the child, and
    /// `SSHError.commandFailed` when its output passed `maxOutputBytes`.
    static func runCommand(
        _ process: Process,
        standardInput: Data? = nil,
        timeout: TimeInterval,
        maxOutputBytes: Int = SSHResult.defaultMaxOutputBytes,
        killGracePeriod: TimeInterval = 2,
        outputDrainGracePeriod: TimeInterval = 0.5,
        onLaunch: (() -> Void)? = nil
    ) throws -> SSHResult {
        let stdoutPipe = Pipe()
        let stderrPipe = Pipe()
        let stdoutHandle = stdoutPipe.fileHandleForReading
        let stderrHandle = stderrPipe.fileHandleForReading
        defer {
            try? stdoutHandle.close()
            try? stderrHandle.close()
        }

        process.standardOutput = stdoutPipe
        process.standardError = stderrPipe
        // Detach from controlling terminal so SSH_ASKPASS is used
        let input = standardInput.map { _ in Pipe() }
        if let input {
            // A child that exits without reading must not raise SIGPIPE here.
            _ = fcntl(input.fileHandleForWriting.fileDescriptor, F_SETNOSIGPIPE, 1)
            process.standardInput = input
        } else {
            process.standardInput = FileHandle.nullDevice
        }

        try process.run()
        if let standardInput, let input {
            DispatchQueue.global(qos: .userInitiated).async {
                try? input.fileHandleForWriting.write(contentsOf: standardInput)
                try? input.fileHandleForWriting.close()
            }
        }

        let stopController = CommandStopController(
            process: process,
            killGracePeriod: killGracePeriod
        )
        defer { stopController.finish() }

        let collector = CommandOutputCollector(limit: maxOutputBytes) { stopController.stop() }
        let readers = DispatchGroup()
        for (handle, stream) in [
            (stdoutHandle, CommandOutputCollector.Stream.stdout), (stderrHandle, .stderr),
        ] {
            let fd = handle.fileDescriptor
            DispatchQueue.global(qos: .userInitiated).async(group: readers) {
                collector.read(fd, into: stream)
            }
        }

        onLaunch?()
        let hasTimeout = timeout > 0 && timeout.isFinite
        let deadline: DispatchTime? = hasTimeout ? .now() + timeout : nil
        stopController.start(timeout: timeout)

        process.waitUntilExit()
        let timedOut = stopController.finish()

        if timedOut {
            collector.stop()
        } else if let deadline {
            // A grandchild may keep a pipe open past the deadline.
            let drainGrace =
                outputDrainGracePeriod > 0 && outputDrainGracePeriod.isFinite
                ? outputDrainGracePeriod
                : 0
            _ = readers.wait(timeout: max(deadline, .now() + drainGrace))
            collector.stop()
        }
        // The readers are done, stopped, or (without a timeout) still draining.
        readers.wait()

        if timedOut { throw SSHError.timeout }
        let collected = try collector.result()
        // Commands may print any bytes: one that is not UTF-8 must not cost the rest.
        let output = String(decoding: collected.stdout, as: UTF8.self)
        let errorOutput = String(decoding: collected.stderr, as: UTF8.self)

        // Filter out SSH warnings from stderr (known_hosts, etc.)
        let filteredError = errorOutput.components(separatedBy: "\n")
            .filter { line in
                !line.contains("Warning: Permanently added") &&
                !line.contains("known_hosts") &&
                !line.trimmingCharacters(in: .whitespaces).isEmpty
            }
            .joined(separator: "\n")

        let combinedOutput = filteredError.isEmpty ? output : output + filteredError

        return SSHResult(
            exitCode: process.terminationStatus,
            output: combinedOutput
        )
    }

    /// Copy host files or directories to the guest user's Desktop using system scp.
    public func copyToRemoteDesktop(
        _ urls: [URL],
        timeout: TimeInterval = 600
    ) async throws {
        let controller = CopyProcessController()
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                DispatchQueue.global(qos: .userInitiated).async {
                    do {
                        try self.copyToRemoteDesktopBlocking(
                            urls,
                            timeout: timeout,
                            controller: controller
                        )
                        continuation.resume()
                    } catch {
                        continuation.resume(throwing: error)
                    }
                }
            }
        } onCancel: {
            controller.cancel()
        }
    }

    private func copyToRemoteDesktopBlocking(
        _ urls: [URL],
        timeout: TimeInterval,
        controller: CopyProcessController
    ) throws {
        guard !urls.isEmpty else {
            throw RemoteDesktopCopyError.noFilesSelected
        }

        let fileManager = FileManager.default
        for url in urls {
            guard url.isFileURL, fileManager.fileExists(atPath: url.path) else {
                throw RemoteDesktopCopyError.unavailableItem
            }
        }

        let itemNames = urls.map(\.lastPathComponent)
        guard Swift.Set(itemNames.map { $0.lowercased() }).count == itemNames.count else {
            throw RemoteDesktopCopyError.duplicateNames
        }

        let deadline = Date().addingTimeInterval(timeout)
        let stagingDirectory = ".lume-drop-\(UUID().uuidString)"
        var stagingNeedsCleanup = true
        defer {
            if stagingNeedsCleanup {
                cleanupStagingDirectory(stagingDirectory)
            }
        }
        let preparation = try executeCopyCommand(
            desktopPreparationCommand(
                itemNames: itemNames,
                stagingDirectory: stagingDirectory
            ),
            deadline: deadline,
            controller: controller
        )
        guard preparation.exitCode == 0 else {
            if preparation.exitCode == 73 {
                stagingNeedsCleanup = false
                throw RemoteDesktopCopyError.destinationExists
            }
            throw RemoteDesktopCopyError.preparationFailed(
                preparation.output.isEmpty ? nil : preparation.output
            )
        }
        let askpassPath = try Self.createAskpassScript()
        defer { try? fileManager.removeItem(atPath: askpassPath) }

        let process = Process()
        process.executableURL = URL(fileURLWithPath: Self.scpExecutablePath)
        process.arguments = scpArguments(
            sourcePaths: urls.map(\.path),
            destinationDirectory: stagingDirectory
        )

        process.environment = askpassEnvironment(askpassPath)
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = FileHandle.nullDevice

        let stderrPipe = Pipe()
        process.standardError = stderrPipe

        try controller.register(process)
        do {
            try process.run()
        } catch {
            try? controller.finish(process)
            throw error
        }
        controller.processDidStart(process)
        controller.scheduleTimeout(for: process, deadline: deadline)
        let stderrData = try readOutput(of: process, from: stderrPipe, controller: controller)

        guard process.terminationStatus == 0 else {
            let stderr = String(decoding: stderrData, as: UTF8.self)
                .trimmingCharacters(in: .whitespacesAndNewlines)
            let message =
                stderr.isEmpty ? "SCP exited with code \(process.terminationStatus)" : stderr
            throw RemoteDesktopCopyError.transferFailed(message)
        }

        let commit = try executeCopyCommand(
            desktopCommitCommand(
                itemNames: itemNames,
                stagingDirectory: stagingDirectory
            ),
            deadline: deadline,
            controller: controller
        )
        guard commit.exitCode == 0 else {
            if commit.exitCode == 73 {
                throw RemoteDesktopCopyError.destinationExists
            }
            throw RemoteDesktopCopyError.commitFailed(
                commit.output.isEmpty ? nil : commit.output
            )
        }
        stagingNeedsCleanup = false
    }

    /// Copy a single file or directory between the host and the guest using system scp.
    ///
    /// - Parameters:
    ///   - localPath: Path on the host.
    ///   - remotePath: Path inside the guest.
    ///   - upload: `true` to copy host → guest, `false` to copy guest → host.
    ///   - recursive: Pass `-r` so directories are copied recursively.
    ///   - timeout: Seconds before the transfer is aborted with
    ///     `SSHError.timeout` (`0` for no timeout).
    public func copyFile(
        localPath: String,
        remotePath: String,
        upload: Bool,
        recursive: Bool,
        timeout: TimeInterval = 600
    ) throws {
        let askpassPath = try Self.createAskpassScript()
        defer { try? FileManager.default.removeItem(atPath: askpassPath) }

        let process = Process()
        process.executableURL = URL(fileURLWithPath: Self.scpExecutablePath)
        process.arguments = fileCopyArguments(
            localPath: localPath, remotePath: remotePath, upload: upload, recursive: recursive)

        process.environment = askpassEnvironment(askpassPath)

        let result = try Self.runCommand(process, timeout: timeout, maxOutputBytes: maxOutputBytes)
        guard result.exitCode == 0 else {
            throw SSHError.commandFailed(
                exitCode: result.exitCode,
                message: result.output.isEmpty
                    ? "scp exited with code \(result.exitCode)" : result.output
            )
        }
    }

    /// Build scp arguments for a general host ↔ guest file transfer.
    ///
    /// `-s` selects the SFTP protocol, where no guest shell reads the remote
    /// path: quotes would become part of the file's name. scp itself expands
    /// patterns in a remote source, but not in a remote destination.
    func fileCopyArguments(
        localPath: String,
        remotePath: String,
        upload: Bool,
        recursive: Bool
    ) -> [String] {
        let endpoint =
            "\(user)@\(host):" + (upload ? remotePath : Self.escapingPattern(remotePath))
        var args = [
            "-q", "-s",
            "-o", "StrictHostKeyChecking=no",
            "-o", "UserKnownHostsFile=/dev/null",
            "-o", "LogLevel=ERROR",
            "-o", "ConnectTimeout=10",
            "-o", "ServerAliveInterval=15",
            "-o", "ServerAliveCountMax=4",
        ]

        if recursive {
            args.append("-r")
        }

        if port != 22 {
            args += ["-P", "\(port)"]
        }

        args.append("--")
        args += upload ? [localPath, endpoint] : [endpoint, localPath]
        return args
    }

    /// `path` as an scp pattern that matches only `path` itself.
    private static func escapingPattern(_ path: String) -> String {
        path.reduce(into: "") { pattern, character in
            if "\\*?[]".contains(character) { pattern.append("\\") }
            pattern.append(character)
        }
    }

    /// Start an interactive SSH session using system ssh
    public func interactive() throws {
        let askpassPath = try Self.createAskpassScript()
        defer { try? FileManager.default.removeItem(atPath: askpassPath) }

        let process = Process()
        process.executableURL = URL(fileURLWithPath: Self.sshExecutablePath)
        process.arguments = sshArguments(options: ["-t"])

        process.environment = askpassEnvironment(askpassPath)

        // For interactive mode, pass through stdin/stdout/stderr
        process.standardInput = FileHandle.standardInput
        process.standardOutput = FileHandle.standardOutput
        process.standardError = FileHandle.standardError

        try process.run()
        process.waitUntilExit()

        if process.terminationStatus != 0 {
            throw SSHError.connectionFailed(
                "System SSH exited with code \(process.terminationStatus)"
            )
        }
    }

    // MARK: - Private

    /// The arguments that run `command` on the guest, or a login shell without one.
    /// The user name can come from a setup file or a request: `--` keeps ssh from
    /// reading one such as `-oProxyCommand=...` as an option that runs on the host.
    func sshArguments(
        options: [String] = [],
        command: String? = nil,
        connectTimeout: Int = defaultConnectTimeoutSeconds
    ) -> [String] {
        var args = [
            "-o", "StrictHostKeyChecking=no",
            "-o", "UserKnownHostsFile=/dev/null",
            "-o", "LogLevel=ERROR",
            "-o", "ConnectTimeout=\(max(1, connectTimeout))",
        ]

        if port != 22 {
            args += ["-p", "\(port)"]
        }

        args += options + ["--", "\(user)@\(host)"]
        if let command { args.append(command) }
        return args
    }

    func desktopPreparationCommand(
        itemNames: [String],
        stagingDirectory: String
    ) -> String {
        let checks = itemNames.map {
            "if [ -e \"$HOME/Desktop/\"\(Self.shellQuote($0)) ]; then exit 73; fi"
        }
        return (
            ["set -e", "mkdir -p \"$HOME/Desktop\""] + checks
                + ["mkdir \"$HOME/\(stagingDirectory)\""]
        ).joined(separator: "; ")
    }

    func desktopCommitCommand(itemNames: [String], stagingDirectory: String) -> String {
        let rollback = itemNames.map {
            let source = "\"$HOME/\(stagingDirectory)/\"\(Self.shellQuote($0))"
            let destination = "\"$HOME/Desktop/\"\(Self.shellQuote($0))"
            return "if [ ! -e \(source) ] && [ -e \(destination) ]; then "
                + "mv -n \(destination) \"$HOME/\(stagingDirectory)/\"; fi"
        }.joined(separator: "; ")
        let moves = itemNames.flatMap {
            let source = "\"$HOME/\(stagingDirectory)/\"\(Self.shellQuote($0))"
            let destination = "\"$HOME/Desktop/\"\(Self.shellQuote($0))"
            return [
                "if [ -e \(destination) ]; then exit 73; fi",
                "mv -n \(source) \"$HOME/Desktop/\"",
                "if [ -e \(source) ]; then exit 73; fi",
            ]
        }
        return (
            ["set -e", "rollback() { \(rollback); }", "trap rollback EXIT"] + moves
                + ["rmdir \"$HOME/\(stagingDirectory)\"", "trap - EXIT"]
        )
            .joined(separator: "; ")
    }

    func scpArguments(
        sourcePaths: [String],
        destinationDirectory: String
    ) -> [String] {
        var args = [
            "-q", "-r",
            "-o", "StrictHostKeyChecking=no",
            "-o", "UserKnownHostsFile=/dev/null",
            "-o", "LogLevel=ERROR",
            "-o", "ConnectTimeout=10",
            "-o", "ServerAliveInterval=15",
            "-o", "ServerAliveCountMax=4",
        ]

        if port != 22 {
            args += ["-P", "\(port)"]
        }

        args.append("--")
        args.append(contentsOf: sourcePaths)
        args.append("\(user)@\(host):\(destinationDirectory)/")
        return args
    }

    private func executeCopyCommand(
        _ command: String,
        deadline: Date,
        controller: CopyProcessController
    ) throws -> SSHResult {
        let askpassPath = try Self.createAskpassScript()
        defer { try? FileManager.default.removeItem(atPath: askpassPath) }

        let process = Process()
        process.executableURL = URL(fileURLWithPath: Self.sshExecutablePath)
        process.arguments = sshArguments(command: command)

        process.environment = askpassEnvironment(askpassPath)

        let outputPipe = Pipe()
        process.standardOutput = outputPipe
        process.standardError = outputPipe
        process.standardInput = FileHandle.nullDevice

        try controller.register(process)
        do {
            try process.run()
        } catch {
            try? controller.finish(process)
            throw error
        }
        controller.processDidStart(process)
        controller.scheduleTimeout(for: process, deadline: deadline)
        let outputData = try readOutput(of: process, from: outputPipe, controller: controller)

        return SSHResult(
            exitCode: process.terminationStatus,
            output: Self.filteredSSHOutput(outputData)
        )
    }

    /// Everything `process` writes to `pipe`, once it exited. Stops it when
    /// that passes `maxOutputBytes`.
    private func readOutput(
        of process: Process, from pipe: Pipe, controller: CopyProcessController
    ) throws -> Data {
        let collector = CommandOutputCollector(limit: maxOutputBytes) { process.terminate() }
        collector.read(pipe.fileHandleForReading.fileDescriptor, into: .stdout)
        process.waitUntilExit()
        try controller.finish(process)
        return try collector.result().stdout
    }

    private func cleanupStagingDirectory(_ stagingDirectory: String) {
        let command = """
            if [ -d "$HOME/\(stagingDirectory)" ]; then \
            find "$HOME/\(stagingDirectory)" -depth -delete; \
            fi
            """
        _ = try? execute(command: command, timeout: 15)
    }

    private static func shellQuote(_ value: String) -> String {
        "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    private static func filteredSSHOutput(_ data: Data) -> String {
        let output = String(decoding: data, as: UTF8.self)
        return output.components(separatedBy: "\n")
            .filter { line in
                !line.contains("Warning: Permanently added")
                    && !line.contains("known_hosts")
                    && !line.trimmingCharacters(in: .whitespaces).isEmpty
            }
            .joined(separator: "\n")
    }

    /// The environment that makes ssh and scp ask the script at `askpassPath`
    /// for the password.
    private func askpassEnvironment(_ askpassPath: String) -> [String: String] {
        var environment = ProcessInfo.processInfo.environment
        environment["SSH_ASKPASS"] = askpassPath
        environment["SSH_ASKPASS_REQUIRE"] = "force"
        environment["DISPLAY"] = ":0"
        environment[Self.passwordVariable] = password
        return environment
    }

    /// Creates a temporary SSH_ASKPASS script. ssh runs a program by path, so
    /// there has to be a file; it only names the variable with the password.
    static func createAskpassScript() throws -> String {
        let scriptPath = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-askpass-\(UUID().uuidString).sh").path
        // `printf` is a shell builtin: the password is in no process's arguments.
        let script = "#!/bin/sh\nprintf '%s\\n' \"$\(passwordVariable)\"\n"
        guard FileManager.default.createFile(
            atPath: scriptPath,
            contents: Data(script.utf8),
            attributes: [.posixPermissions: 0o700]
        ) else {
            throw SSHError.connectionFailed("Failed to create askpass script")
        }
        return scriptPath
    }
}
