import Foundation
@preconcurrency import NIOCore
@preconcurrency import NIOConcurrencyHelpers
@preconcurrency import NIOEmbedded
@preconcurrency import NIOPosix
@preconcurrency import NIOSSH
import Testing

@testable import lume

private enum SSHClientFutureTestError: Error {
    case handlerLookupFailed
}

@Test("SSH client teardown is safe on a NIO event loop")
func clientTeardownIsSafeOnEventLoop() async throws {
    let client = NIOLockedValueBox<SSHClient?>(SSHClient(host: "127.0.0.1"))

    try await MultiThreadedEventLoopGroup.singleton.next().submit {
        client.withLockedValue { $0 = nil }
    }.get()

    #expect(client.withLockedValue { $0 == nil })
}

@Test("SSH child promise is not created when handler lookup fails")
func childPromiseIsCreatedAfterHandlerLookup() throws {
    let eventLoop = EmbeddedEventLoop()
    let handlerFuture = eventLoop.makeFailedFuture(
        SSHClientFutureTestError.handlerLookupFailed
    ) as EventLoopFuture<NIOSSHHandler>
    let initializerCalled = NIOLockedValueBox(false)

    let childFuture = SSHClient.makeChildChannelFuture(
        handlerFuture: handlerFuture,
        eventLoop: eventLoop
    ) { _, promise in
        initializerCalled.withLockedValue { $0 = true }
        promise.fail(SSHClientFutureTestError.handlerLookupFailed)
    }

    #expect(throws: SSHClientFutureTestError.self) {
        try childFuture.wait()
    }
    #expect(!initializerCalled.withLockedValue { $0 })
}

@Test("An exit status the guest makes up is a failure, not a crash",
      arguments: [0, 37, 255, 0x7FFF_FFFF, 0x8000_0000, 0xFFFF_FFFF])
func guestChosenExitStatus(status: Int) throws {
    let channel = EmbeddedChannel()
    let promise = channel.eventLoop.makePromise(of: SSHResult.self)
    let handler = CommandExecHandler(
        command: "true", resultState: CommandResultState(promise: promise))
    try channel.pipeline.syncOperations.addHandler(handler)
    channel.pipeline.fireUserInboundEventTriggered(
        SSHChannelRequestEvent.ExitStatus(exitStatus: status))
    channel.pipeline.fireUserInboundEventTriggered(ChannelEvent.inputClosed)
    let result = try promise.futureResult.wait()
    #expect(UInt32(bitPattern: result.exitCode) == UInt32(status))
    #expect((result.exitCode == 0) == (status == 0))
}

@Test("SSH command escaping preserves spaces, empty strings, and special characters")
func sshCommandEscaping() {
    // Basic tokens that require no escaping
    #expect(SSH.shellEscape("echo") == "echo")
    #expect(SSH.shellEscape("arg_123-45.txt") == "arg_123-45.txt")

    // Empty string
    #expect(SSH.shellEscape("") == "''")

    // Arguments with spaces
    #expect(SSH.shellEscape("two words") == "'two words'")

    // Arguments with single quotes
    #expect(SSH.shellEscape("don't") == "'don'\\''t'")
}

@Test("A single lume ssh command argument reaches the remote shell unchanged")
func sshSingleArgumentPassthrough() throws {
    #expect(SSH.formatRemoteCommand(["ls -la"]) == "ls -la")
    #expect(SSH.formatRemoteCommand(["cd /app && npm test"]) == "cd /app && npm test")

    // The shape cua-vmm's LumeSshExec sends: one argument holding
    // `/bin/sh -c '<wrapper>'`, already quoted for the remote shell.
    let wrapper = """
        e=$(mktemp -t cua-exec) || exit 125; ( /bin/sh -c 'echo hi'\\''s' ) 2>"$e"; rc=$?; \
        printf '\\036CUA-EXEC-1\\036%d\\036' "$rc"; base64 < "$e"; rm -f "$e"; exit "$rc"
        """
    let quoted = "'" + wrapper.replacingOccurrences(of: "'", with: "'\\''") + "'"
    let cuaVmmCommand = "/bin/sh -c \(quoted)"
    #expect(SSH.formatRemoteCommand([cuaVmmCommand]) == cuaVmmCommand)

    let parsed = try SSH.parse(["guest", "--timeout", "0", cuaVmmCommand])
    #expect(SSH.formatRemoteCommand(parsed.command) == cuaVmmCommand)
}

@Test("Several lume ssh command arguments keep their boundaries (#3879)")
func sshMultipleArgumentsKeepBoundaries() throws {
    let testArgs = try SSH.parse(["guest", "--", "/usr/bin/test", "two words", "=", "two words"])
    #expect(
        SSH.formatRemoteCommand(testArgs.command)
            == "/usr/bin/test 'two words' = 'two words'")

    let bashArgs = try SSH.parse([
        "guest", "--", "/bin/bash", "-c", "test \"$1\" = \"two words\"", "argv0", "two words",
    ])
    #expect(
        SSH.formatRemoteCommand(bashArgs.command)
            == "/bin/bash -c 'test \"$1\" = \"two words\"' argv0 'two words'")

    #expect(SSH.formatRemoteCommand(["printf", "%s|", "", "a'b", "$HOME"]) == "printf '%s|' '' 'a'\\''b' '$HOME'")
}

@Test("SSHClient.effectiveConnectTimeout clamps connect timeout to command timeout")
func sshEffectiveConnectTimeout() {
    #expect(SSHClient.effectiveConnectTimeout(connectTimeout: 30, commandTimeout: 5) == 5)
    #expect(SSHClient.effectiveConnectTimeout(connectTimeout: 3, commandTimeout: 10) == 3)
    #expect(SSHClient.effectiveConnectTimeout(connectTimeout: 30, commandTimeout: 0.25) == 0.25)
    #expect(SSHClient.effectiveConnectTimeout(connectTimeout: 30, commandTimeout: 0) == 30)
    #expect(SSHClient.effectiveConnectTimeout(connectTimeout: 30, commandTimeout: .infinity) == 30)
    #expect(SSHClient.effectiveConnectTimeout(connectTimeout: .nan, commandTimeout: 0) == 30)
}

@Test("SSHClient.execute times out on an established TCP connection that stalls before SSH handshake")
func executeTimesOutOnHungEstablishedConnection() async throws {
    let accepted = NIOLockedValueBox<[Channel]>([])
    let peerClosedPromise = MultiThreadedEventLoopGroup.singleton.next().makePromise(of: Double.self)
    defer {
        peerClosedPromise.fail(CancellationError())
    }
    let server = try await ServerBootstrap(group: MultiThreadedEventLoopGroup.singleton)
        .serverChannelOption(ChannelOptions.socketOption(.so_reuseaddr), value: 1)
        .childChannelInitializer { channel in
            let acceptedAt = NIODeadline.now()
            accepted.withLockedValue { $0.append(channel) }
            channel.closeFuture.whenComplete { _ in
                let elapsed = Double((NIODeadline.now() - acceptedAt).nanoseconds) / 1_000_000_000
                peerClosedPromise.succeed(elapsed)
            }
            return channel.eventLoop.makeSucceededVoidFuture()
        }
        .bind(host: "127.0.0.1", port: 0)
        .get()
    defer {
        for channel in accepted.withLockedValue({ $0 }) {
            channel.close(promise: nil)
        }
        server.close(promise: nil)
    }

    let port = try #require(server.localAddress?.port)
    let client = SSHClient(host: "127.0.0.1", port: UInt16(port), connectTimeout: 30)

    do {
        _ = try await client.execute(command: "echo hi", timeout: 0.3)
        Issue.record("Expected SSHError.timeout on hung established connection")
    } catch SSHError.timeout {
        // Expected
    }

    // Measure timeout enforcement on NIO's dedicated event loop rather than
    // wall-clock async resumption time, which can be delayed under heavy
    // parallel test load when other tests saturate Swift's cooperative pool.
    let closeElapsed = try await peerClosedPromise.futureResult.get()
    #expect(closeElapsed < 5)
    #expect(accepted.withLockedValue { !$0.isEmpty })
}

@Test("SSHClient.execute fails promptly when peer closes right after TCP accept")
func executeFailsWhenPeerClosesBeforeHandshake() async throws {
    let server = try await ServerBootstrap(group: MultiThreadedEventLoopGroup.singleton)
        .serverChannelOption(ChannelOptions.socketOption(.so_reuseaddr), value: 1)
        .childChannelInitializer { channel in
            channel.close()
        }
        .bind(host: "127.0.0.1", port: 0)
        .get()
    defer {
        server.close(promise: nil)
    }

    let port = try #require(server.localAddress?.port)
    let client = SSHClient(host: "127.0.0.1", port: UInt16(port), connectTimeout: 5)

    do {
        _ = try await client.execute(command: "echo hi", timeout: 5)
        Issue.record("Expected connection failure when peer closes immediately")
    } catch let error as SSHError {
        guard case .connectionFailed = error else {
            Issue.record("Expected SSHError.connectionFailed, got \(error)")
            return
        }
    }
}

@Test("Input that ended is reported once instead of keeping a CPU busy", .timeLimit(.minutes(5)))
func endedInputStopsTheSource() async throws {
    var fds: [Int32] = [-1, -1]
    try #require(pipe(&fds) == 0)
    defer { close(fds[0]) }
    let received = NIOLockedValueBox(Data())
    let ends = NIOLockedValueBox(0)
    let queueLabel = NIOLockedValueBox("")
    let (stopped, stop) = AsyncStream.makeStream(of: Void.self)
    let source = SSHInput.forward(
        fds[0],
        onData: { data in received.withLockedValue { $0.append(data) } },
        onEnd: {
            queueLabel.withLockedValue { $0 = String(cString: __dispatch_queue_get_label(nil)) }
            let count = ends.withLockedValue { $0 += 1; return $0 }
            if count > 1 { stop.finish() }
        })
    // Runs once the source has stopped for good, so every end was counted by then.
    source.setCancelHandler { stop.finish() }
    defer { source.cancel() }

    #expect(write(fds[1], "exit\n", 5) == 5)
    close(fds[1])
    // No deadline of its own: a busy machine may take long to get here.
    for await _ in stopped {}

    #expect(ends.withLockedValue { $0 } == 1)
    #expect(received.withLockedValue { $0 } == Data("exit\n".utf8))
    // Blocked work on the shared global queues would hold up the input.
    #expect(!queueLabel.withLockedValue { $0 }.hasPrefix("com.apple.root."))
}
