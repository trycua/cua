import Foundation
@preconcurrency import NIOConcurrencyHelpers

/// Executes remote SSH commands via SwiftNIO SSH first and falls back to
/// Apple's `/usr/bin/ssh` (`SystemSSHClient`) when NIO cannot connect (for
/// example, when macOS Local Network privacy blocks direct sockets from an SSH
/// or tmux session).
///
/// Once the fallback transport succeeds on a command (`exitCode == 0`), this
/// instance remembers that preference so subsequent commands in the same
/// unattended setup run do not repeat the blocked NIO connection attempt.
final class FallbackSSHExecutor: Sendable {
    typealias ExecuteClosure = @Sendable (
        _ host: String,
        _ port: UInt16,
        _ user: String,
        _ password: String,
        _ command: String,
        _ standardInput: Data?,
        _ timeout: TimeInterval
    ) async throws -> SSHResult

    private let executeNIO: ExecuteClosure
    private let executeSystem: ExecuteClosure
    private let preferSystemSSH = NIOLockedValueBox(false)

    init(
        executeNIO: @escaping ExecuteClosure = FallbackSSHExecutor.defaultExecuteNIO,
        executeSystem: @escaping ExecuteClosure = FallbackSSHExecutor.defaultExecuteSystem
    ) {
        self.executeNIO = executeNIO
        self.executeSystem = executeSystem
    }

    var usesSystemSSH: Bool {
        preferSystemSSH.withLockedValue { $0 }
    }

    func execute(
        host: String,
        port: UInt16 = 22,
        user: String,
        password: String,
        command: String,
        standardInput: Data? = nil,
        timeout: TimeInterval,
        fallbackOnTimeout: Bool = false
    ) async throws -> SSHResult {
        if usesSystemSSH {
            return try await executeSystem(host, port, user, password, command, standardInput, timeout)
        }

        do {
            return try await executeNIO(host, port, user, password, command, standardInput, timeout)
        } catch let error as SSHError where Self.shouldFallback(for: error, fallbackOnTimeout: fallbackOnTimeout) {
            Logger.debug(
                "NIO SSH failed, falling back to system SSH",
                metadata: [
                    "host": host,
                    "reason": error.localizedDescription
                ]
            )
            let result = try await executeSystem(host, port, user, password, command, standardInput, timeout)
            if result.exitCode == 0 {
                preferSystemSSH.withLockedValue { $0 = true }
            }
            return result
        }
    }

    static func shouldFallback(for error: SSHError, fallbackOnTimeout: Bool) -> Bool {
        switch error {
        case .connectionFailed:
            return true
        case .timeout:
            return fallbackOnTimeout
        default:
            return false
        }
    }

    static func defaultExecuteNIO(
        host: String,
        port: UInt16,
        user: String,
        password: String,
        command: String,
        standardInput: Data?,
        timeout: TimeInterval
    ) async throws -> SSHResult {
        let connectTimeout = timeout > 0 && timeout.isFinite ? min(30, timeout) : 30
        let client = SSHClient(
            host: host,
            port: port,
            user: user,
            password: password,
            connectTimeout: connectTimeout
        )
        return try await client.execute(
            command: command, standardInput: standardInput, timeout: timeout)
    }

    static func defaultExecuteSystem(
        host: String,
        port: UInt16,
        user: String,
        password: String,
        command: String,
        standardInput: Data?,
        timeout: TimeInterval
    ) async throws -> SSHResult {
        let client = SystemSSHClient(
            host: host,
            port: port,
            user: user,
            password: password
        )
        return try await client.executeAsync(
            command: command, standardInput: standardInput, timeout: timeout)
    }
}
