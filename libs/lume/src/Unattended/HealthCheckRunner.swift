import Foundation

/// A post-setup command that did not succeed. Names the command by position only:
/// its text and output may contain secrets.
struct PostSetupCommandError: Error, LocalizedError, Equatable {
    let index: Int
    let count: Int
    let reason: String

    var errorDescription: String? {
        "Post-setup command \(index)/\(count) failed: \(reason)"
    }
}

/// Runs health checks to verify unattended setup success
struct HealthCheckRunner: Sendable {
    typealias Log = @Sendable (_ message: String, _ metadata: Logger.Metadata) -> Void

    private let sshExecutor: FallbackSSHExecutor
    private let commandDelayNanoseconds: UInt64
    private let logCommand: Log

    init(
        sshExecutor: FallbackSSHExecutor = FallbackSSHExecutor(),
        commandDelayNanoseconds: UInt64 = 500_000_000,
        logCommand: @escaping Log = { Logger.info($0, metadata: $1) }
    ) {
        self.sshExecutor = sshExecutor
        self.commandDelayNanoseconds = commandDelayNanoseconds
        self.logCommand = logCommand
    }

    /// Run a health check against a VM
    /// - Parameters:
    ///   - check: The health check configuration
    ///   - vmIP: The IP address of the VM
    /// - Returns: True if the health check passed
    func run(check: HealthCheck, vmIP: String) async throws -> Bool {
        switch check.type.lowercased() {
        case "ssh":
            return try await runSSHCheck(check: check, vmIP: vmIP)
        default:
            Logger.error("Unknown health check type", metadata: ["type": check.type])
            return false
        }
    }

    /// Run an SSH health check
    private func runSSHCheck(check: HealthCheck, vmIP: String) async throws -> Bool {
        let user = check.user ?? "lume"
        let password = check.password ?? "lume"
        let timeout = check.timeout ?? 30
        let retries = check.retries ?? 3
        let retryDelay = check.retryDelay ?? 5

        guard retries > 0 else {
            return false
        }

        Logger.info("Running SSH health check", metadata: [
            "host": vmIP,
            "user": user,
            "timeout": "\(timeout)s",
            "retries": "\(retries)"
        ])

        for attempt in 1...retries {
            Logger.info("SSH health check attempt", metadata: ["attempt": "\(attempt)/\(retries)"])

            do {
                let result = try await sshExecutor.execute(
                    host: vmIP,
                    port: 22,
                    user: user,
                    password: password,
                    command: "echo health_check_ok",
                    timeout: TimeInterval(timeout),
                    fallbackOnTimeout: true
                )

                if result.exitCode == 0 && result.output.contains("health_check_ok") {
                    Logger.info("SSH health check passed", metadata: [
                        "host": vmIP,
                        "attempt": "\(attempt)"
                    ])
                    return true
                } else {
                    Logger.debug("SSH health check failed", metadata: [
                        "attempt": "\(attempt)",
                        "exitCode": "\(result.exitCode)",
                        "output": result.output.prefix(200).description
                    ])
                }
            } catch {
                Logger.debug("SSH health check error", metadata: [
                    "attempt": "\(attempt)",
                    "error": error.localizedDescription
                ])
            }

            // Wait before retry (unless this is the last attempt)
            if attempt < retries && retryDelay > 0 {
                Logger.info("Waiting before retry", metadata: ["delay": "\(retryDelay)s"])
                try await Task.sleep(nanoseconds: UInt64(retryDelay) * 1_000_000_000)
            }
        }

        Logger.error("SSH health check failed after all retries", metadata: [
            "host": vmIP,
            "retries": "\(retries)"
        ])
        return false
    }

    /// `sudo` as a command, by name or by its path in a `bin` directory. Not the
    /// end of another word (`visudo`) or of another path (`/etc/pam.d/sudo`).
    private static let sudoCommand = #"(?<![\w./-])((?:/(?:[\w.-]+/)*bin/)?sudo )"#

    /// How to run `command` so that each `sudo` in it gets the password.
    ///
    /// sudo asks a helper script for the password (`-A`), so its input stays the
    /// command's own: `echo x | sudo tee file` writes x. The script holds no
    /// secret, it prints a variable that only this command's processes get.
    ///
    /// The login shell reads the command from its input, because arguments show
    /// up in the process list. The braces make the shell read everything before
    /// it runs anything, and keep the rest of the input from the command.
    static func remoteCommand(_ command: String, password: String) -> (String, Data?) {
        guard command.range(of: sudoCommand, options: .regularExpression) != nil else {
            return (command, nil)
        }
        // One with its own `-S` reads the password from its input already.
        let asking = command.replacingOccurrences(
            of: "\(sudoCommand)(?!-S )", with: "$1-A ", options: .regularExpression)
        let script = """
            {
            SUDO_ASKPASS=$(mktemp /tmp/lume-askpass.XXXXXX) || exit 1
            trap 'rm -f "$SUDO_ASKPASS"' EXIT
            export SUDO_ASKPASS LUME_SUDO_PASSWORD=\(SSH.shellEscape(password))
            printf '%s\\n' '#!/bin/sh' 'printf "%s\\n" "$LUME_SUDO_PASSWORD"' >"$SUDO_ASKPASS"
            chmod 700 "$SUDO_ASKPASS"
            \(asking)
            } </dev/null

            """
        return ("exec \"$SHELL\" -s", Data(script.utf8))
    }

    /// Run post-setup commands via SSH
    /// These are more reliable than typing commands via VNC
    ///
    /// Stops at the first command that fails and throws `PostSetupCommandError`.
    func runPostSshCommands(commands: [String], vmIP: String, user: String, password: String) async throws {
        logCommand("Running post-SSH commands", [
            "host": vmIP,
            "user": user,
            "commandCount": "\(commands.count)"
        ])

        for (index, command) in commands.enumerated() {
            let position = "\(index + 1)/\(commands.count)"
            logCommand("Executing post-SSH command", ["index": position])

            let (remoteCommand, input) = Self.remoteCommand(command, password: password)

            let result: SSHResult
            do {
                result = try await sshExecutor.execute(
                    host: vmIP,
                    port: 22,
                    user: user,
                    password: password,
                    command: remoteCommand,
                    standardInput: input,
                    timeout: 60
                )
            } catch let error as CancellationError {
                throw error
            } catch {
                let reason = Self.safeReason(for: error)
                logCommand("Post-SSH command failed", ["index": position, "reason": reason])
                throw PostSetupCommandError(index: index + 1, count: commands.count, reason: reason)
            }

            logCommand("Post-SSH command finished", [
                "index": position,
                "exitCode": "\(result.exitCode)"
            ])
            guard result.exitCode == 0 else {
                throw PostSetupCommandError(
                    index: index + 1, count: commands.count, reason: "exit code \(result.exitCode)")
            }

            // Small delay between commands
            if index + 1 < commands.count && commandDelayNanoseconds > 0 {
                try await Task.sleep(nanoseconds: commandDelayNanoseconds)
            }
        }

        logCommand("Post-SSH commands completed", [:])
    }

    /// Describes an SSH failure without the free text some errors carry, which
    /// can repeat the command or its output.
    private static func safeReason(for error: Error) -> String {
        switch error as? SSHError {
        case .commandFailed(let exitCode, _):
            return "exit code \(exitCode)"
        case .connectionFailed:
            return "SSH connection failed"
        case .timeout:
            return "timed out"
        case .authenticationFailed:
            return "SSH authentication failed"
        default:
            return "SSH error (\(type(of: error)))"
        }
    }
}
