import ArgumentParser
import Foundation
import NIOCore

struct SSH: AsyncParsableCommand {
    static let configuration = CommandConfiguration(
        commandName: "ssh",
        abstract: "Connect to a VM via SSH or execute commands remotely",
        discussion: """
            Connect to a running VM via SSH. Can be used for interactive sessions
            or to execute a single command.

            Use OpenSSH keys when the VM's SSH config maps its name to the guest IP
            or <name>.local, or sets HostKeyAlias to the VM name. Otherwise use
            password authentication (lume/lume for unattended VMs). An explicit
            password selects password authentication.

            Examples:
              lume ssh my-vm                       # Interactive shell
              lume ssh my-vm -u linux -i ~/.ssh/id_ed25519
              lume ssh my-vm "ls -la"              # Execute command
              lume ssh my-vm "cd /app && npm test" # Execute complex command
              lume ssh my-vm -- /usr/bin/test 'two words' = 'two words'

            A single command argument is passed to the remote shell unchanged, so it
            may use shell syntax (pipes, &&, redirection). Several arguments are run
            as one argv: each is shell-quoted so its boundaries survive the remote shell.
            """
    )

    @Argument(help: "Name of the virtual machine", completion: .custom(completeVMName))
    var name: String

    @Argument(parsing: .remaining, help: "Command to execute (omit for interactive shell)")
    var command: [String] = []

    @Option(name: [.short, .long], help: "SSH username (default: SSH config for keys, lume for passwords)")
    var user: String?

    @Option(name: [.short, .long], help: "SSH password (default: lume)")
    var password: String?

    @Option(name: [.short, .long], help: "Use an OpenSSH identity file")
    var identityFile: String?

    @Flag(help: "Use OpenSSH keys or the SSH agent")
    var sshAgent = false

    @Option(name: .customLong("storage"), help: "Storage location name or path")
    var storage: String?

    @Option(name: [.short, .long], help: "Command timeout in seconds (0 for no timeout, default: 60)")
    var timeout: Int = 60

    func validate() throws {
        if password != nil && (identityFile != nil || sshAgent) {
            throw ValidationError("--password cannot be combined with --identity-file or --ssh-agent")
        }
        guard timeout >= 0 else { throw ValidationError("--timeout must be nonnegative") }
    }

    func useOpenSSH(configured: @autoclosure () throws -> Bool) rethrows -> Bool {
        if password != nil { return false }
        if identityFile != nil || sshAgent { return true }
        return try configured()
    }

    @MainActor
    func run() async throws {
        // Record telemetry
        TelemetryClient.shared.record(event: "lume_ssh")

        let controller = LumeController()

        // Get VM details
        let vmDetails: VMDetails
        do {
            vmDetails = try controller.getDetails(name: name, storage: storage)
        } catch {
            throw SSHError.vmNotFound(name)
        }

        // Validate VM state
        guard vmDetails.status == "running" else {
            throw SSHError.vmNotRunning(name)
        }

        guard let ipAddress = vmDetails.ipAddress, !ipAddress.isEmpty else {
            throw SSHError.noIPAddress(name)
        }

        // OpenSSH can use a configured port and the short port-22 probe can
        // time out on a reachable guest. Let SSH report connection errors.
        let client = OpenSSH(name: name, address: ipAddress)
        if try useOpenSSH(configured: client.hasGuestConfiguration()) {
            let args = try client.arguments(user: user, identityFile: identityFile, command: command)
            try client.run(arguments: args, timeout: command.isEmpty ? 0 : timeout)
            return
        }

        guard vmDetails.sshAvailable == true else {
            throw SSHError.sshNotAvailable(name)
        }

        // Try NIO SSH first, fall back to system SSH on connection failure
        do {
            try await executeWithNIOSSH(host: ipAddress)
        } catch ChannelError.eof {
            throw SSHError.connectionFailed(
                "Guest closed the SSH connection. Check the username and password or use --identity-file or --ssh-agent for key authentication."
            )
        } catch let error as SSHError {
            // Only fall back on connection errors (not auth failures, timeouts, etc.)
            if case .connectionFailed = error {
                Logger.debug(
                    "NIO SSH connection failed, falling back to system SSH",
                    metadata: ["host": "\(ipAddress)"])
                try executeWithSystemSSH(host: ipAddress)
            } else {
                throw error
            }
        }
    }

    /// Execute using the built-in NIO SSH client
    @MainActor
    private func executeWithNIOSSH(host: String) async throws {
        let sshClient = SSHClient(
            host: host,
            port: 22,
            user: user ?? "lume",
            password: password ?? "lume"
        )

        if command.isEmpty {
            try await sshClient.interactive()
        } else {
            let fullCommand = formatRemoteCommand(command)
            let result = try await sshClient.execute(
                command: fullCommand,
                timeout: TimeInterval(timeout)
            )

            if !result.output.isEmpty {
                print(result.output)
            }

            if result.exitCode != 0 {
                throw ExitCode(result.exitCode)
            }
        }
    }

    /// Execute using the system /usr/bin/ssh binary (fallback for restricted environments)
    private func executeWithSystemSSH(host: String) throws {
        let systemClient = SystemSSHClient(
            host: host,
            port: 22,
            user: user ?? "lume",
            password: password ?? "lume"
        )

        if command.isEmpty {
            try systemClient.interactive()
        } else {
            let fullCommand = formatRemoteCommand(command)
            let result = try systemClient.execute(
                command: fullCommand,
                timeout: TimeInterval(timeout)
            )

            if !result.output.isEmpty {
                print(result.output)
            }

            if result.exitCode != 0 {
                throw ExitCode(result.exitCode)
            }
        }
    }

    /// Builds the command string the remote shell runs.
    ///
    /// A single argument is a complete shell command (`lume ssh vm "ls -la"`)
    /// and is passed through unchanged. Several arguments are an argv
    /// (`lume ssh vm -- /usr/bin/test 'two words' = 'two words'`): each one is
    /// quoted so a single remote-shell parse reconstructs the same arguments.
    static func formatRemoteCommand(_ args: [String]) -> String {
        if args.count == 1 {
            return args[0]
        }
        return args.map { shellEscape($0) }.joined(separator: " ")
    }

    /// Escape a single argument so that the remote shell interprets it literally
    static func shellEscape(_ arg: String) -> String {
        if arg.isEmpty {
            return "''"
        }
        // Safe characters that require no quoting
        let safeCharacters = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_./:=+,@")
        if arg.rangeOfCharacter(from: safeCharacters.inverted) == nil {
            return arg
        }
        // Wrap in single quotes, replacing internal ' with '\''
        return "'" + arg.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    private func formatRemoteCommand(_ args: [String]) -> String {
        Self.formatRemoteCommand(args)
    }
}
