import Foundation

/// Runs health checks to verify unattended setup success
struct HealthCheckRunner: Sendable {
    private let sshExecutor: FallbackSSHExecutor
    private let commandDelayNanoseconds: UInt64

    init(
        sshExecutor: FallbackSSHExecutor = FallbackSSHExecutor(),
        commandDelayNanoseconds: UInt64 = 500_000_000
    ) {
        self.sshExecutor = sshExecutor
        self.commandDelayNanoseconds = commandDelayNanoseconds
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

    /// How to run `command` so that each `sudo` in it gets the password.
    ///
    /// The login shell reads the command from its input, because arguments show
    /// up in the process list. `printf` is part of the shell, so the password is
    /// in no process's arguments. The braces make the shell read everything
    /// before it runs anything, and keep the rest of the input from the command.
    static func remoteCommand(_ command: String, password: String) -> (String, Data?) {
        guard command.contains("sudo ") else { return (command, nil) }
        let withPassword = command.replacingOccurrences(
            of: "sudo ", with: "printf '%s\\n' \(SSH.shellEscape(password)) | sudo -S ")
        return ("exec \"$SHELL\" -s", Data("{\n\(withPassword)\n} </dev/null\n".utf8))
    }

    /// Run post-setup commands via SSH
    /// These are more reliable than typing commands via VNC
    func runPostSshCommands(commands: [String], vmIP: String, user: String, password: String) async throws {
        Logger.info("Running post-SSH commands", metadata: [
            "host": vmIP,
            "user": user,
            "commandCount": "\(commands.count)"
        ])

        for (index, command) in commands.enumerated() {
            Logger.info("Executing SSH command", metadata: [
                "index": "\(index + 1)/\(commands.count)",
                "command": command.prefix(50).description
            ])

            let (remoteCommand, input) = Self.remoteCommand(command, password: password)

            do {
                let result = try await sshExecutor.execute(
                    host: vmIP,
                    port: 22,
                    user: user,
                    password: password,
                    command: remoteCommand,
                    standardInput: input,
                    timeout: 60
                )

                if result.exitCode != 0 {
                    Logger.info("SSH command returned non-zero exit code", metadata: [
                        "command": command.prefix(50).description,
                        "exitCode": "\(result.exitCode)",
                        "output": result.output.prefix(200).description
                    ])
                    // Continue with other commands even if one fails
                }
            } catch {
                Logger.info("SSH command failed", metadata: [
                    "command": command.prefix(50).description,
                    "error": error.localizedDescription
                ])
                // Continue with other commands even if one fails
            }

            // Small delay between commands
            if index + 1 < commands.count && commandDelayNanoseconds > 0 {
                try await Task.sleep(nanoseconds: commandDelayNanoseconds)
            }
        }

        Logger.info("Post-SSH commands completed")
    }
}
