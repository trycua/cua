import Foundation
@preconcurrency import NIOConcurrencyHelpers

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

private final class CommandTimeoutController: @unchecked Sendable {
    private let lock = NSLock()
    private let process: Process
    private let killGracePeriod: TimeInterval
    private var timeoutWorkItem: DispatchWorkItem?
    private var killWorkItem: DispatchWorkItem?
    private var finished = false
    private var didTimeOut = false

    init(process: Process, killGracePeriod: TimeInterval) {
        self.process = process
        self.killGracePeriod = killGracePeriod
    }

    func start(timeout: TimeInterval) {
        guard timeout > 0 && timeout.isFinite else { return }
        let workItem = DispatchWorkItem { [weak self] in
            self?.handleTimeout()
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

    private func handleTimeout() {
        lock.lock()
        guard !finished, process.isRunning else {
            lock.unlock()
            return
        }
        didTimeOut = true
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

/// SSH client that delegates to the system's /usr/bin/ssh binary.
/// Used as a fallback when NIO SSH cannot establish a direct TCP connection
/// (e.g., in sandboxed environments where only system-signed binaries can
/// access certain network interfaces like vmnet).
///
/// Uses SSH_ASKPASS to provide password authentication non-interactively.
public final class SystemSSHClient: Sendable {
    static let sshExecutablePath = "/usr/bin/ssh"
    static let scpExecutablePath = "/usr/bin/scp"
    static let defaultConnectTimeoutSeconds = 10

    private let host: String
    private let port: Int
    private let user: String
    private let password: String

    public init(
        host: String,
        port: UInt16 = 22,
        user: String = "lume",
        password: String = "lume"
    ) {
        self.host = host
        self.port = Int(port)
        self.user = user
        self.password = password
    }

    /// Execute a command on the remote host using Apple's `/usr/bin/ssh`.
    /// `standardInput` is sent to the command; a secret belongs there, not in
    /// `command`, which other users can read in the process list.
    public func execute(
        command: String, standardInput: Data? = nil, timeout: TimeInterval = 60
    ) throws -> SSHResult {
        let askpassPath = try createAskpassScript()
        defer { try? FileManager.default.removeItem(atPath: askpassPath) }

        let process = makeExecuteProcess(
            command: command,
            askpassPath: askpassPath,
            timeout: timeout
        )

        return try Self.runCommand(process, standardInput: standardInput, timeout: timeout)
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
            extraArgs: ["\(user)@\(host)", command],
            connectTimeout: Self.connectTimeoutSeconds(for: timeout)
        )

        var environment = ProcessInfo.processInfo.environment
        environment["SSH_ASKPASS"] = askpassPath
        environment["SSH_ASKPASS_REQUIRE"] = "force"
        environment["DISPLAY"] = ":0"
        process.environment = environment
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
    static func runCommand(
        _ process: Process,
        standardInput: Data? = nil,
        timeout: TimeInterval,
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

        let timeoutController = CommandTimeoutController(
            process: process,
            killGracePeriod: killGracePeriod
        )
        defer { timeoutController.finish() }

        let stdoutData = NIOLockedValueBox(Data())
        let stderrData = NIOLockedValueBox(Data())
        let stdoutError = NIOLockedValueBox<(any Error)?>(nil)
        let stderrError = NIOLockedValueBox<(any Error)?>(nil)
        let readers = DispatchGroup()

        readers.enter()
        DispatchQueue.global(qos: .userInitiated).async {
            defer { readers.leave() }
            do {
                let data = try stdoutHandle.readToEnd() ?? Data()
                stdoutData.withLockedValue { $0 = data }
            } catch {
                stdoutError.withLockedValue { $0 = error }
            }
        }

        readers.enter()
        DispatchQueue.global(qos: .userInitiated).async {
            defer { readers.leave() }
            do {
                let data = try stderrHandle.readToEnd() ?? Data()
                stderrData.withLockedValue { $0 = data }
            } catch {
                stderrError.withLockedValue { $0 = error }
            }
        }

        onLaunch?()
        let hasTimeout = timeout > 0 && timeout.isFinite
        let deadline: DispatchTime? = hasTimeout ? .now() + timeout : nil
        timeoutController.start(timeout: timeout)

        process.waitUntilExit()
        let timedOut = timeoutController.finish()

        let drainGrace =
            outputDrainGracePeriod > 0 && outputDrainGracePeriod.isFinite
            ? outputDrainGracePeriod
            : 0
        let closedEarlyForDrain: Bool
        if timedOut {
            closedEarlyForDrain = readers.wait(timeout: .now() + drainGrace) == .timedOut
        } else if let deadline {
            closedEarlyForDrain =
                readers.wait(timeout: max(deadline, .now() + drainGrace)) == .timedOut
        } else {
            readers.wait()
            closedEarlyForDrain = false
        }

        if closedEarlyForDrain {
            // Unblock readers if a grandchild kept a pipe descriptor open past the deadline.
            try? stdoutHandle.close()
            try? stderrHandle.close()
            _ = readers.wait(timeout: .now() + 1)
        } else if !timedOut {
            if let error = stdoutError.withLockedValue({ $0 }) {
                throw error
            }
            if let error = stderrError.withLockedValue({ $0 }) {
                throw error
            }
        }

        let rawStdout = stdoutData.withLockedValue { $0 }
        let rawStderr = stderrData.withLockedValue { $0 }
        let output = String(data: rawStdout, encoding: .utf8) ?? ""
        let errorOutput = String(data: rawStderr, encoding: .utf8) ?? ""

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
        let askpassPath = try createAskpassScript()
        defer { try? fileManager.removeItem(atPath: askpassPath) }

        let process = Process()
        process.executableURL = URL(fileURLWithPath: Self.scpExecutablePath)
        process.arguments = scpArguments(
            sourcePaths: urls.map(\.path),
            destinationDirectory: stagingDirectory
        )

        var environment = ProcessInfo.processInfo.environment
        environment["SSH_ASKPASS"] = askpassPath
        environment["SSH_ASKPASS_REQUIRE"] = "force"
        environment["DISPLAY"] = ":0"
        process.environment = environment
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
        let stderrData = stderrPipe.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        try controller.finish(process)

        guard process.terminationStatus == 0 else {
            let stderr = String(data: stderrData, encoding: .utf8)?
                .trimmingCharacters(in: .whitespacesAndNewlines)
            let message = stderr.flatMap { $0.isEmpty ? nil : $0 }
                ?? "SCP exited with code \(process.terminationStatus)"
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
    ///   - timeout: Seconds before the transfer is aborted (`0` for no timeout).
    public func copyFile(
        localPath: String,
        remotePath: String,
        upload: Bool,
        recursive: Bool,
        timeout: TimeInterval = 600
    ) throws {
        let remoteEndpoint = remoteScpEndpoint(path: remotePath)
        let sources: [String]
        let destination: String
        if upload {
            sources = [localPath]
            destination = remoteEndpoint
        } else {
            sources = [remoteEndpoint]
            destination = localPath
        }

        let askpassPath = try createAskpassScript()
        defer { try? FileManager.default.removeItem(atPath: askpassPath) }

        let process = Process()
        process.executableURL = URL(fileURLWithPath: Self.scpExecutablePath)
        process.arguments = fileCopyArguments(
            sources: sources,
            destination: destination,
            recursive: recursive
        )

        var environment = ProcessInfo.processInfo.environment
        environment["SSH_ASKPASS"] = askpassPath
        environment["SSH_ASKPASS_REQUIRE"] = "force"
        environment["DISPLAY"] = ":0"
        process.environment = environment
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = FileHandle.nullDevice

        let stderrPipe = Pipe()
        process.standardError = stderrPipe

        try process.run()

        if timeout > 0 {
            DispatchQueue.global().asyncAfter(deadline: .now() + timeout) {
                if process.isRunning {
                    process.terminate()
                }
            }
        }

        let stderrData = stderrPipe.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()

        guard process.terminationStatus == 0 else {
            let stderr = Self.filteredSSHOutput(stderrData)
            let message = stderr.isEmpty
                ? "scp exited with code \(process.terminationStatus)"
                : stderr
            throw SSHError.commandFailed(
                exitCode: process.terminationStatus,
                message: message
            )
        }
    }

    /// Build the `user@host:path` endpoint for scp, quoting the remote path so
    /// the guest shell preserves spaces and other special characters.
    func remoteScpEndpoint(path: String) -> String {
        "\(user)@\(host):\(Self.shellQuote(path))"
    }

    /// Build scp arguments for a general host ↔ guest file transfer.
    func fileCopyArguments(
        sources: [String],
        destination: String,
        recursive: Bool
    ) -> [String] {
        var args = [
            "-q",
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
        args.append(contentsOf: sources)
        args.append(destination)
        return args
    }

    /// Start an interactive SSH session using system ssh
    public func interactive() throws {
        let askpassPath = try createAskpassScript()
        defer { try? FileManager.default.removeItem(atPath: askpassPath) }

        let process = Process()
        process.executableURL = URL(fileURLWithPath: Self.sshExecutablePath)
        process.arguments = sshArguments(extraArgs: ["-t", "\(user)@\(host)"])

        var environment = ProcessInfo.processInfo.environment
        environment["SSH_ASKPASS"] = askpassPath
        environment["SSH_ASKPASS_REQUIRE"] = "force"
        environment["DISPLAY"] = ":0"
        process.environment = environment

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

    private func sshArguments(
        extraArgs: [String],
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

        args += extraArgs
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
        let askpassPath = try createAskpassScript()
        defer { try? FileManager.default.removeItem(atPath: askpassPath) }

        let process = Process()
        process.executableURL = URL(fileURLWithPath: Self.sshExecutablePath)
        process.arguments = sshArguments(extraArgs: ["\(user)@\(host)", command])

        var environment = ProcessInfo.processInfo.environment
        environment["SSH_ASKPASS"] = askpassPath
        environment["SSH_ASKPASS_REQUIRE"] = "force"
        environment["DISPLAY"] = ":0"
        process.environment = environment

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
        let outputData = outputPipe.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        try controller.finish(process)

        return SSHResult(
            exitCode: process.terminationStatus,
            output: Self.filteredSSHOutput(outputData)
        )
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
        let output = String(data: data, encoding: .utf8) ?? ""
        return output.components(separatedBy: "\n")
            .filter { line in
                !line.contains("Warning: Permanently added")
                    && !line.contains("known_hosts")
                    && !line.trimmingCharacters(in: .whitespaces).isEmpty
            }
            .joined(separator: "\n")
    }

    /// Creates a temporary script that outputs the password for SSH_ASKPASS
    private func createAskpassScript() throws -> String {
        let tempDir = FileManager.default.temporaryDirectory
        let scriptPath = tempDir.appendingPathComponent("lume-askpass-\(UUID().uuidString).sh").path

        let scriptContent = """
            #!/bin/sh
            echo '\(password.replacingOccurrences(of: "'", with: "'\\''"))'
            """

        guard FileManager.default.createFile(
            atPath: scriptPath,
            contents: scriptContent.data(using: .utf8),
            attributes: [.posixPermissions: 0o700]
        ) else {
            throw SSHError.connectionFailed("Failed to create askpass script")
        }

        return scriptPath
    }
}
