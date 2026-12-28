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
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-sudo-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let sudo = directory.appendingPathComponent("sudo")
        try Data("#!/bin/sh\nshift\nread -r line\necho \"[$line] $*\"\n".utf8).write(to: sudo)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: sudo.path)

        // `cat` must see the end of its input, not the rest of the script.
        let (command, input) = HealthCheckRunner.remoteCommand(
            "sudo one && sudo two; cat; (exit 3) # done", password: Self.password)
        #expect(!command.contains("ss"))
        let process = Process()
        process.executableURL = URL(fileURLWithPath: shell)
        process.arguments = ["-c", command]
        process.environment = ["SHELL": shell, "PATH": "\(directory.path):/usr/bin:/bin"]
        let result = try SystemSSHClient.runCommand(process, standardInput: input, timeout: 10)
        #expect(result.exitCode == 3)
        #expect(
            result.output.trimmingCharacters(in: .newlines)
                == "[\(Self.password)] one\n[\(Self.password)] two")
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
