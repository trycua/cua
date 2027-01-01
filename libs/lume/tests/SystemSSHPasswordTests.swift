import Foundation
@preconcurrency import NIOConcurrencyHelpers
@preconcurrency import NIOCore
@preconcurrency import NIOPosix
@preconcurrency import NIOSSH
import Testing

@testable import lume

/// A password that a shell or `echo` would change if it were not quoted.
private let trickyPassword = "pa'ss \\n $(id) \"%s\" `x`"

@Suite("Password and output of SSH commands against a real server")
struct SystemSSHPasswordTests {
    /// An SSH server that takes one password and answers each command with
    /// `output` bytes and exit status 0.
    private func withServer(
        output: Int = 2, answers: Bool = true, _ body: (UInt16) async throws -> Void
    ) async throws {
        let server = try await ServerBootstrap(group: MultiThreadedEventLoopGroup.singleton)
            .childChannelInitializer { channel in
                channel.eventLoop.makeCompletedFuture {
                    try channel.pipeline.syncOperations.addHandler(
                        NIOSSHHandler(
                            role: .server(
                                .init(
                                    hostKeys: [.init(ed25519Key: .init())],
                                    userAuthDelegate: CheckPassword())),
                            allocator: channel.allocator,
                            inboundChildChannelInitializer: { child, _ in
                                child.eventLoop.makeCompletedFuture {
                                    try child.pipeline.syncOperations.addHandler(
                                        AnswerCommand(output: output, answers: answers))
                                }
                            }))
                }
            }
            .bind(host: "127.0.0.1", port: 0).get()
        do {
            try await body(UInt16(try #require(server.localAddress?.port)))
        } catch {
            try? await server.close()
            throw error
        }
        try await server.close()
    }

    @Test("The askpass script on disk does not hold the password")
    func scriptHoldsNoPassword() throws {
        let path = try SystemSSHClient.createAskpassScript()
        defer { try? FileManager.default.removeItem(atPath: path) }
        let script = try String(contentsOfFile: path, encoding: .utf8)
        #expect(script == "#!/bin/sh\nprintf '%s\\n' \"$LUME_SSH_ASKPASS_PASSWORD\"\n")

        // Run as ssh runs it: with the environment and the prompt.
        let ssh = SystemSSHClient(host: "192.168.64.9", password: trickyPassword)
            .makeExecuteProcess(command: "true", askpassPath: path)
        #expect(ssh.arguments?.contains { $0.contains(trickyPassword) } == false)
        let askpass = Process()
        askpass.executableURL = URL(fileURLWithPath: path)
        askpass.arguments = ["lume@192.168.64.9's password: "]
        askpass.environment = ssh.environment
        let result = try SystemSSHClient.runCommand(askpass, timeout: 10)
        #expect(result.exitCode == 0)
        #expect(result.output == trickyPassword + "\n")
    }

    @Test("Apple's ssh authenticates with the password from the askpass script")
    func systemSSHAuthenticates() async throws {
        try await withServer { port in
            let result = try await SystemSSHClient(
                host: "127.0.0.1", port: port, password: trickyPassword
            ).executeAsync(command: "cmd", timeout: 20)
            #expect(result.exitCode == 0)
            #expect(result.output == "xx")

            let rejected = try await SystemSSHClient(
                host: "127.0.0.1", port: port, password: "wrong"
            ).executeAsync(command: "cmd", timeout: 20)
            #expect(rejected.exitCode == 255)
        }
    }

    @Test("A command the guest never finishes is a timeout")
    func systemSSHTimeout() async throws {
        try await withServer(answers: false) { port in
            let client = SystemSSHClient(host: "127.0.0.1", port: port, password: trickyPassword)
            do {
                let result = try await client.executeAsync(command: "cmd", timeout: 2)
                Issue.record("Expected SSHError.timeout, got exit code \(result.exitCode)")
            } catch SSHError.timeout {}
        }
    }

    @Test("Both clients fail a command whose output passes the limit")
    func outputLimit() async throws {
        try await withServer(output: 300_000) { port in
            let nio = SSHClient(
                host: "127.0.0.1", port: port, password: trickyPassword, maxOutputBytes: 299_999)
            await expectLimit { try await nio.execute(command: "cmd", timeout: 20) }
            let system = SystemSSHClient(
                host: "127.0.0.1", port: port, password: trickyPassword, maxOutputBytes: 299_999)
            await expectLimit { try await system.executeAsync(command: "cmd", timeout: 20) }

            let exact = SSHClient(
                host: "127.0.0.1", port: port, password: trickyPassword, maxOutputBytes: 300_000)
            let result = try await exact.execute(command: "cmd", timeout: 20)
            #expect(result.output.utf8.count == 300_000)
        }
    }

    private func expectLimit(_ body: () async throws -> SSHResult) async {
        do {
            _ = try await body()
            Issue.record("Expected the output limit to fail the command")
        } catch SSHError.commandFailed(let exitCode, let message) {
            #expect(exitCode == -1)
            #expect(message.contains("exceeded 299999 bytes"))
        } catch {
            Issue.record("Expected the output limit, got \(error)")
        }
    }
}

private struct CheckPassword: NIOSSHServerUserAuthenticationDelegate {
    let supportedAuthenticationMethods: NIOSSHAvailableUserAuthenticationMethods = .password
    func requestReceived(
        request: NIOSSHUserAuthenticationRequest,
        responsePromise: EventLoopPromise<NIOSSHUserAuthenticationOutcome>
    ) {
        if case .password(let offer) = request.request, offer.password == trickyPassword {
            responsePromise.succeed(.success)
        } else {
            responsePromise.succeed(.failure)
        }
    }
}

private final class AnswerCommand: ChannelInboundHandler, @unchecked Sendable {
    typealias InboundIn = SSHChannelData
    typealias OutboundOut = SSHChannelData
    private let output: Int
    private let answers: Bool

    init(output: Int, answers: Bool) {
        self.output = output
        self.answers = answers
    }

    func handlerAdded(context: ChannelHandlerContext) {
        context.channel.setOption(ChannelOptions.allowRemoteHalfClosure, value: true)
            .assumeIsolated().whenFailure { _ in }
    }

    func userInboundEventTriggered(context: ChannelHandlerContext, event: Any) {
        guard let request = event as? SSHChannelRequestEvent.ExecRequest else { return }
        if request.wantReply {
            context.triggerUserOutboundEvent(ChannelSuccessEvent(), promise: nil)
        }
        guard answers else { return }
        let bytes = ByteBuffer(repeating: UInt8(ascii: "x"), count: output)
        context.writeAndFlush(
            wrapOutboundOut(SSHChannelData(type: .channel, data: .byteBuffer(bytes))), promise: nil)
        context.triggerUserOutboundEvent(
            SSHChannelRequestEvent.ExitStatus(exitStatus: 0), promise: nil)
        context.close(promise: nil)
    }
}
