import Foundation
import NIOCore
import NIOPosix
import NIOSSH
import Testing

@testable import lume

/// The guest password must not be in the arguments of any process: every user
/// of the guest, and with the system ssh of the host, can list those.
struct SSHStandardInputTests {
    private static let password = "pa'ss $(id)"

    @MainActor
    @Test("guest finalization sends the password only as input")
    func finalization() async throws {
        let check: FallbackSSHExecutor.ExecuteClosure = { _, _, _, _, command, input, _ in
            #expect(command.hasPrefix("/usr/bin/sudo -S "))
            #expect(!command.contains("pa'ss") && !command.contains("ss $(id)"))
            #expect(input == Data("\(Self.password)\n".utf8))
            return SSHResult(exitCode: 0, output: "MARKER_OWNER=0:0\nDIAGNOSTICS_MARKER_OWNER=0:0\n")
        }
        for blockNIO in [false, true] {
            let executor = FallbackSSHExecutor(
                executeNIO: { host, port, user, password, command, input, timeout in
                    if blockNIO { throw SSHError.connectionFailed("blocked") }
                    return try await check(host, port, user, password, command, input, timeout)
                },
                executeSystem: check)
            try await UnattendedInstaller(sshExecutor: executor).finalizeGuestSystemSetup(
                vmIP: "192.168.64.9", user: "lume", password: Self.password)
        }
    }

    @Test("the arguments of the system ssh hold no password")
    func systemSSHArguments() {
        let (command, _) = HealthCheckRunner.remoteCommand("sudo id", password: Self.password)
        let process = SystemSSHClient(host: "192.168.64.9", password: Self.password)
            .makeExecuteProcess(command: command, askpassPath: "/tmp/askpass.sh")
        #expect(process.arguments?.contains { $0.contains("ss $(id)") } == false)
    }

    @Test("a post-setup command gets the password for each sudo and keeps its exit status",
          arguments: ["/bin/zsh", "/bin/bash", "/bin/sh"])
    func postSetupCommand(shell: String) throws {
        let directory = try Self.makeSudo("echo \"[$line] $*\"")
        defer { try? FileManager.default.removeItem(at: directory) }

        // `cat` must see the end of its input, not the rest of the script.
        let (command, input) = HealthCheckRunner.remoteCommand(
            "sudo one && sudo two; cat; (exit 3) # done", password: Self.password)
        #expect(!command.contains("ss"))
        let result = try Self.run(command, input, shell: shell, sudoIn: directory)
        #expect(result.exitCode == 3)
        #expect(
            result.output.trimmingCharacters(in: .newlines)
                == "[\(Self.password)] one\n[\(Self.password)] two")
    }

    /// A directory with a `sudo` that gets the password as `line`, from the
    /// askpass program (`-A`) or its input (`-S`), and then runs `body`.
    private static func makeSudo(_ body: String) throws -> URL {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-sudo-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let sudo = directory.appendingPathComponent("sudo")
        let script = """
            #!/bin/sh
            case "$1" in
              -A) line=$("$SUDO_ASKPASS") ;;
              -S) [ -n "$SUDO_CACHED" ] || read -r line ;;
              *) exit 9 ;;
            esac
            shift
            \(body)

            """
        try Data(script.utf8).write(to: sudo)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: sudo.path)
        return directory
    }

    private static func run(
        _ command: String, _ input: Data?, shell: String, sudoIn directory: URL,
        environment: [String: String] = [:]
    ) throws -> SSHResult {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: shell)
        process.arguments = ["-c", command]
        process.environment = environment.merging([
            "SHELL": shell, "PATH": "\(directory.path):/usr/bin:/bin",
        ]) { $1 }
        return try SystemSSHClient.runCommand(process, standardInput: input, timeout: 10)
    }

    /// A sudo that remembers an earlier password does not read it again, and
    /// the command would then find it in its input.
    @Test("a command under sudo gets the input meant for it, never the password",
          arguments: ["/bin/zsh", "/bin/bash", "/bin/sh"], ["", "1"])
    func sudoInput(shell: String, cached: String) throws {
        let directory = try Self.makeSudo("exec \"$@\"")
        defer { try? FileManager.default.removeItem(at: directory) }
        let (command, input) = HealthCheckRunner.remoteCommand(
            "echo kept | sudo tee \(directory.path)/file; echo \"$SUDO_ASKPASS\" >\(directory.path)/askpass",
            password: Self.password)
        let result = try Self.run(
            command, input, shell: shell, sudoIn: directory, environment: ["SUDO_CACHED": cached])
        #expect(result.exitCode == 0)
        let read = { try String(contentsOf: directory.appendingPathComponent($0), encoding: .utf8) }
        #expect(try read("file") == "kept\n")
        let askpass = try read("askpass").trimmingCharacters(in: .newlines)
        #expect(!askpass.isEmpty && !FileManager.default.fileExists(atPath: askpass))
    }

    @Test("a sudo that reads its password from its input keeps doing so")
    func ownPasswordInput() throws {
        let directory = try Self.makeSudo("echo \"[$line] $*\"")
        defer { try? FileManager.default.removeItem(at: directory) }
        let (command, input) = HealthCheckRunner.remoteCommand(
            "echo own | sudo -S one", password: Self.password)
        let result = try Self.run(command, input, shell: "/bin/zsh", sudoIn: directory)
        #expect(result.output == "[own] one\n")
    }

    @Test("words that only end in sudo are left alone", arguments: [
        "visudo -cf /tmp/rules", "cat /etc/pam.d/sudo | head -1", "/usr/sbin/visudo -c",
    ])
    func otherWords(text: String) throws {
        let (plain, noInput) = HealthCheckRunner.remoteCommand(text, password: "x")
        #expect(plain == text)
        #expect(noInput == nil)

        let (_, input) = HealthCheckRunner.remoteCommand(
            "sudo one; /usr/bin/sudo two; \(text)", password: "x")
        let script = String(decoding: try #require(input), as: UTF8.self)
        #expect(script.contains("\nsudo -A one; /usr/bin/sudo -A two; \(text)\n"))
    }

    @Test("a command without sudo runs unchanged")
    func plainCommand() {
        let (command, input) = HealthCheckRunner.remoteCommand("touch /tmp/a", password: "x")
        #expect(command == "touch /tmp/a")
        #expect(input == nil)
    }

    @Test("the SSH client sends the input and then its end", arguments: ["secret\n", nil])
    func clientInput(input: String?) async throws {
        let server = try await ServerBootstrap(group: MultiThreadedEventLoopGroup.singleton)
            .childChannelInitializer { channel in
                channel.eventLoop.makeCompletedFuture {
                    try channel.pipeline.syncOperations.addHandler(
                        NIOSSHHandler(
                            role: .server(
                                .init(
                                    hostKeys: [.init(ed25519Key: .init())],
                                    userAuthDelegate: AcceptPassword())),
                            allocator: channel.allocator,
                            inboundChildChannelInitializer: { child, _ in
                                child.eventLoop.makeCompletedFuture {
                                    try child.pipeline.syncOperations.addHandler(EchoCommand())
                                }
                            }))
                }
            }
            .bind(host: "127.0.0.1", port: 0).get()
        let port = try #require(server.localAddress?.port)
        let client = SSHClient(host: "127.0.0.1", port: UInt16(port))
        let result = try await client.execute(
            command: "cmd", standardInput: input.map { Data($0.utf8) }, timeout: 10)
        try await server.close()
        #expect(result.exitCode == 0)
        #expect(result.output == (input.map { "cmd<\($0)" } ?? "cmd"))
    }
}

private struct AcceptPassword: NIOSSHServerUserAuthenticationDelegate {
    let supportedAuthenticationMethods: NIOSSHAvailableUserAuthenticationMethods = .password
    func requestReceived(
        request: NIOSSHUserAuthenticationRequest,
        responsePromise: EventLoopPromise<NIOSSHUserAuthenticationOutcome>
    ) {
        responsePromise.succeed(.success)
    }
}

/// Answers `command<input` once the client ended its input, or `command` when
/// no input arrives.
private final class EchoCommand: ChannelInboundHandler, @unchecked Sendable {
    typealias InboundIn = SSHChannelData
    typealias OutboundOut = SSHChannelData
    private var command = ""
    private var input = ""
    private var answered = false

    func handlerAdded(context: ChannelHandlerContext) {
        context.channel.setOption(ChannelOptions.allowRemoteHalfClosure, value: true)
            .assumeIsolated().whenFailure { _ in }
    }

    func channelRead(context: ChannelHandlerContext, data: NIOAny) {
        guard case .byteBuffer(let buffer) = unwrapInboundIn(data).data else { return }
        input += String(buffer: buffer)
    }

    func userInboundEventTriggered(context: ChannelHandlerContext, event: Any) {
        if let exec = event as? SSHChannelRequestEvent.ExecRequest {
            command = exec.command
            let loopBound = NIOLoopBound(context, eventLoop: context.eventLoop)
            context.eventLoop.scheduleTask(in: .milliseconds(300)) {
                if self.input.isEmpty { self.answer(self.command, loopBound.value) }
            }
        } else if (event as? ChannelEvent) == .inputClosed {
            answer("\(command)<\(input)", context)
        }
    }

    private func answer(_ text: String, _ context: ChannelHandlerContext) {
        guard !answered else { return }
        answered = true
        // Closing drops what is not flushed.
        context.writeAndFlush(
            wrapOutboundOut(
                SSHChannelData(type: .channel, data: .byteBuffer(ByteBuffer(string: text)))),
            promise: nil)
        context.triggerUserOutboundEvent(
            SSHChannelRequestEvent.ExitStatus(exitStatus: 0), promise: nil)
        context.close(promise: nil)
    }
}
