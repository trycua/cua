import Foundation
@preconcurrency import NIOCore
@preconcurrency import NIOConcurrencyHelpers
@preconcurrency import NIOPosix
@preconcurrency import NIOSSH

/// Result of an SSH command execution
public struct SSHResult: Sendable {
    /// The most output (stdout and stderr together) one command may produce
    /// by default. The guest decides how much it sends, and all of it is held
    /// in this process's memory. As much as cua-vmm collects from a command.
    public static let defaultMaxOutputBytes = 64 << 20

    public let exitCode: Int32
    public let output: String

    public init(exitCode: Int32, output: String) {
        self.exitCode = exitCode
        self.output = output
    }
}

extension SSHError {
    static func outputLimitExceeded(_ limit: Int) -> SSHError {
        .commandFailed(exitCode: -1, message: "The command's output exceeded \(limit) bytes")
    }
}

/// SSH client using SwiftNIO SSH for typed, versioned API
public actor SSHClient {
    private let host: String
    private let port: Int
    private let user: String
    private let password: String
    private let connectTimeout: TimeInterval
    private let maxOutputBytes: Int

    /// Networking infrastructure has process lifetime, not client lifetime.
    private static let sharedEventLoopGroup = MultiThreadedEventLoopGroup.singleton

    public init(
        host: String,
        port: UInt16 = 22,
        user: String = "lume",
        password: String = "lume",
        connectTimeout: TimeInterval = 30,
        maxOutputBytes: Int = SSHResult.defaultMaxOutputBytes
    ) {
        self.host = host
        self.port = Int(port)
        self.user = user
        self.password = password
        self.connectTimeout = connectTimeout
        self.maxOutputBytes = maxOutputBytes
    }

    /// Execute a command on the remote host.
    /// `standardInput` is sent to the command; a secret belongs there, not in
    /// `command`, which every user of the remote host can read in the process list.
    /// Fails, and closes the connection, once the output passes `maxOutputBytes`.
    public func execute(
        command: String, standardInput: Data? = nil, timeout: TimeInterval = 60
    ) async throws -> SSHResult {
        let hasTimeout = timeout > 0 && timeout.isFinite
        let deadline: NIODeadline? = hasTimeout ? .now() + Self.timeAmount(for: timeout) : nil
        let effectiveConnectTimeout = Self.effectiveConnectTimeout(
            connectTimeout: connectTimeout,
            commandTimeout: timeout
        )
        let maxOutputBytes = self.maxOutputBytes
        let connectFuture = connectChannelFuture(timeout: effectiveConnectTimeout)
        let eventLoop = connectFuture.eventLoop

        // Create the result promise and schedule the timeout on NIO's event loop
        // before TCP connect / SSH handshake so cooperative-pool scheduling load
        // cannot delay timeout enforcement or leave a hung established socket open.
        let resultPromise = eventLoop.makePromise(of: SSHResult.self)
        let resultState = CommandResultState(promise: resultPromise)
        let channelState = NIOLockedValueBox<(finished: Bool, channel: Channel?)>((false, nil))

        let closeChannelIfAny: @Sendable () -> Void = {
            let channel = channelState.withLockedValue { state -> Channel? in
                state.finished = true
                let current = state.channel
                state.channel = nil
                return current
            }
            channel?.close(promise: nil)
        }

        var timeoutTask: Scheduled<Void>?
        if let deadline {
            let remaining = deadline - .now()
            if remaining <= .nanoseconds(0) {
                resultState.fail(SSHError.timeout)
                closeChannelIfAny()
                throw SSHError.timeout
            }
            timeoutTask = eventLoop.scheduleTask(in: remaining) {
                resultState.fail(SSHError.timeout)
                closeChannelIfAny()
            }
        }
        defer {
            timeoutTask?.cancel()
            closeChannelIfAny()
        }

        if let scheduledTimeout = timeoutTask {
            resultState.futureResult.whenComplete { _ in
                scheduledTimeout.cancel()
            }
        }

        connectFuture.whenComplete { connectResult in
            switch connectResult {
            case .failure(let error):
                resultState.fail(SSHError.connectionFailed(error.localizedDescription))
            case .success(let channel):
                let alreadyFinished = channelState.withLockedValue { state -> Bool in
                    if state.finished { return true }
                    state.channel = channel
                    return false
                }
                if alreadyFinished {
                    channel.close(promise: nil)
                    return
                }

                // Create the child promise only after locating NIOSSHHandler. If the
                // connection closes first, flatMap is skipped; a promise created outside
                // this closure would then be released unfulfilled and SwiftNIO traps in
                // EventLoopFuture.deinit.
                let childChannelFuture = Self.makeChildChannelFuture(
                    handlerFuture: channel.pipeline.handler(type: NIOSSHHandler.self),
                    eventLoop: channel.eventLoop
                ) { sshHandler, childChannelPromise in
                    sshHandler.createChannel(childChannelPromise) { childChannel, channelType in
                        guard channelType == .session else {
                            return channel.eventLoop.makeFailedFuture(
                                SSHError.connectionFailed("Invalid channel type")
                            )
                        }

                        return childChannel.eventLoop.makeCompletedFuture {
                            let execHandler = CommandExecHandler(
                                command: command,
                                standardInput: standardInput,
                                maxOutputBytes: maxOutputBytes,
                                resultState: resultState
                            )
                            try childChannel.pipeline.syncOperations.addHandler(execHandler)
                        }
                    }
                }

                childChannelFuture.whenFailure { error in
                    if let sshError = error as? SSHError {
                        resultState.fail(sshError)
                    } else if error is IOError
                        || error is NIOConnectionError
                        || error is ChannelError
                        || error is ChannelPipelineError
                    {
                        resultState.fail(SSHError.connectionFailed(String(describing: error)))
                    } else if let nioSSHError = error as? NIOSSHError,
                        nioSSHError.type == .tcpShutdown || nioSSHError.type == .creatingChannelAfterClosure
                    {
                        resultState.fail(SSHError.connectionFailed(String(describing: nioSSHError)))
                    } else {
                        resultState.fail(error)
                    }
                }

                channel.closeFuture.whenComplete { _ in
                    resultState.fail(SSHError.connectionFailed("SSH connection closed unexpectedly"))
                }
            }
        }

        return try await withTaskCancellationHandler {
            try await resultState.futureResult.get()
        } onCancel: {
            resultState.fail(CancellationError())
            closeChannelIfAny()
        }
    }

    /// Start an interactive SSH session
    public func interactive() async throws {
        let channel = try await connect(timeout: connectTimeout)

        // As in execute(), do not allocate the child promise until handler
        // lookup succeeds or a disconnect race can leak an unfulfilled promise.
        let sessionCompletePromise = channel.eventLoop.makePromise(of: Void.self)
        let childChannel: Channel
        do {
            childChannel = try await Self.makeChildChannelFuture(
                handlerFuture: channel.pipeline.handler(type: NIOSSHHandler.self),
                eventLoop: channel.eventLoop
            ) { sshHandler, childChannelPromise in
                sshHandler.createChannel(childChannelPromise) { childChannel, channelType in
                    guard channelType == .session else {
                        return channel.eventLoop.makeFailedFuture(
                            SSHError.connectionFailed("Invalid channel type")
                        )
                    }

                    return childChannel.eventLoop.makeCompletedFuture {
                        let interactiveHandler = InteractiveSessionHandler(
                            completePromise: sessionCompletePromise
                        )
                        try childChannel.pipeline.syncOperations.addHandler(interactiveHandler)
                    }
                }
            }.get()
        } catch {
            sessionCompletePromise.fail(error)
            try? await channel.close().get()
            throw error
        }

        // Wait for the session to complete
        try await sessionCompletePromise.futureResult.get()

        // Clean up
        try? await childChannel.closeFuture.get()
        try? await channel.close().get()
    }

    /// Creates the child promise only after handler lookup succeeds. SwiftNIO
    /// deliberately traps when an unfulfilled promise is deallocated, so callers
    /// must not allocate this promise before the prerequisite future completes.
    static func makeChildChannelFuture(
        handlerFuture: EventLoopFuture<NIOSSHHandler>,
        eventLoop: EventLoop,
        initialize: @escaping @Sendable (NIOSSHHandler, EventLoopPromise<Channel>) -> Void
    ) -> EventLoopFuture<Channel> {
        handlerFuture.flatMap { sshHandler in
            let childChannelPromise = eventLoop.makePromise(of: Channel.self)
            initialize(sshHandler, childChannelPromise)
            return childChannelPromise.futureResult
        }
    }

    /// Start connecting to the SSH server on NIO's event loop.
    private func connectChannelFuture(timeout: TimeInterval) -> EventLoopFuture<Channel> {
        let user = self.user
        let password = self.password
        let bootstrap = ClientBootstrap(group: Self.sharedEventLoopGroup)
            .channelInitializer { channel in
                channel.eventLoop.makeCompletedFuture {
                    let sshHandler = NIOSSHHandler(
                        role: .client(
                            .init(
                                userAuthDelegate: PasswordAuthDelegate(
                                    username: user,
                                    password: password
                                ),
                                serverAuthDelegate: AcceptAllHostKeysDelegate()
                            )
                        ),
                        allocator: channel.allocator,
                        inboundChildChannelInitializer: nil
                    )
                    try channel.pipeline.syncOperations.addHandler(sshHandler)
                    try channel.pipeline.syncOperations.addHandler(SSHErrorHandler())
                }
            }
            .channelOption(ChannelOptions.socket(SocketOptionLevel(SOL_SOCKET), SO_REUSEADDR), value: 1)
            .channelOption(ChannelOptions.socket(SocketOptionLevel(IPPROTO_TCP), TCP_NODELAY), value: 1)
            .connectTimeout(Self.timeAmount(for: Self.effectiveConnectTimeout(connectTimeout: timeout, commandTimeout: 0)))

        return bootstrap.connect(host: host, port: port)
    }

    /// Connect to the SSH server and return the channel
    private func connect(timeout: TimeInterval) async throws -> Channel {
        do {
            return try await connectChannelFuture(timeout: timeout).get()
        } catch {
            throw SSHError.connectionFailed(error.localizedDescription)
        }
    }

    static func effectiveConnectTimeout(
        connectTimeout: TimeInterval,
        commandTimeout: TimeInterval
    ) -> TimeInterval {
        let validConnect = connectTimeout > 0 && connectTimeout.isFinite ? connectTimeout : 30
        if commandTimeout > 0 && commandTimeout.isFinite {
            return min(validConnect, commandTimeout)
        }
        return validConnect
    }

    private static func timeAmount(for seconds: TimeInterval) -> TimeAmount {
        let maxNanoseconds = TimeInterval(Int64.max / 2)
        let clamped = min(max(seconds * 1_000_000_000, 1), maxNanoseconds)
        return .nanoseconds(Int64(clamped.rounded(.up)))
    }
}

// MARK: - Host Key Validation Delegate

/// Accepts all host keys (for internal VM use only - not for production)
private final class AcceptAllHostKeysDelegate: NIOSSHClientServerAuthenticationDelegate, Sendable {
    func validateHostKey(
        hostKey: NIOSSHPublicKey,
        validationCompletePromise: EventLoopPromise<Void>
    ) {
        // Accept all host keys for internal VM connections
        // In production, you should validate against known hosts
        validationCompletePromise.succeed(())
    }
}

// MARK: - Password Authentication Delegate

/// Handles password-based authentication
private final class PasswordAuthDelegate: NIOSSHClientUserAuthenticationDelegate, Sendable {
    private let username: String
    private let password: String
    private let didAttempt: NIOLockedValueBox<Bool>

    init(username: String, password: String) {
        self.username = username
        self.password = password
        self.didAttempt = NIOLockedValueBox(false)
    }

    func nextAuthenticationType(
        availableMethods: NIOSSHAvailableUserAuthenticationMethods,
        nextChallengePromise: EventLoopPromise<NIOSSHUserAuthenticationOffer?>
    ) {
        // Only attempt password auth once
        let alreadyAttempted = didAttempt.withLockedValue { attempted in
            if attempted {
                return true
            }
            attempted = true
            return false
        }

        if alreadyAttempted {
            // We already tried, authentication failed
            nextChallengePromise.fail(SSHError.authenticationFailed)
            return
        }

        guard availableMethods.contains(.password) else {
            nextChallengePromise.fail(SSHError.authenticationFailed)
            return
        }

        nextChallengePromise.succeed(
            NIOSSHUserAuthenticationOffer(
                username: username,
                serviceName: "",
                offer: .password(.init(password: password))
            )
        )
    }
}

// MARK: - Command Execution Handler

final class CommandResultState: @unchecked Sendable {
    private let promise: EventLoopPromise<SSHResult>
    private let completed = NIOLockedValueBox(false)

    init(promise: EventLoopPromise<SSHResult>) {
        self.promise = promise
    }

    var futureResult: EventLoopFuture<SSHResult> { promise.futureResult }

    func succeed(_ result: SSHResult) {
        guard claimCompletion() else { return }
        promise.succeed(result)
    }

    func fail(_ error: Error) {
        guard claimCompletion() else { return }
        promise.fail(error)
    }

    private func claimCompletion() -> Bool {
        completed.withLockedValue { completed in
            guard !completed else { return false }
            completed = true
            return true
        }
    }
}

/// Handles command execution on an SSH channel
/// Note: @unchecked Sendable is safe because this handler is only used on a single event loop
final class CommandExecHandler: ChannelDuplexHandler, @unchecked Sendable {
    typealias InboundIn = SSHChannelData
    typealias InboundOut = ByteBuffer
    typealias OutboundIn = ByteBuffer
    typealias OutboundOut = SSHChannelData

    private let command: String
    private let standardInput: Data?
    private let maxOutputBytes: Int
    private let resultState: CommandResultState
    private var outputBuffer: ByteBuffer
    private var limitExceeded = false
    private var exitStatus: Int32?
    private var channelClosed = false

    init(
        command: String, standardInput: Data? = nil,
        maxOutputBytes: Int = SSHResult.defaultMaxOutputBytes, resultState: CommandResultState
    ) {
        self.command = command
        self.maxOutputBytes = maxOutputBytes
        self.standardInput = standardInput
        self.resultState = resultState
        self.outputBuffer = ByteBuffer()
    }

    func handlerAdded(context: ChannelHandlerContext) {
        // nonisolated(unsafe) is safe here because we're on the channel's event loop
        nonisolated(unsafe) let ctx = context
        context.channel.setOption(ChannelOptions.allowRemoteHalfClosure, value: true).whenFailure { error in
            ctx.fireErrorCaught(error)
        }
    }

    func channelActive(context: ChannelHandlerContext) {
        // Send exec request
        // nonisolated(unsafe) is safe here because we're on the channel's event loop
        nonisolated(unsafe) let ctx = context
        let execRequest = SSHChannelRequestEvent.ExecRequest(command: command, wantReply: true)
        context.triggerUserOutboundEvent(execRequest).whenFailure { [weak self] error in
            self?.failWithError(error, context: ctx)
        }
        guard let standardInput else { return }
        // A command may end without reading its input, so a failed write is no
        // error: its exit status tells how it went.
        let input = SSHChannelData(
            type: .channel, data: .byteBuffer(context.channel.allocator.buffer(data: standardInput)))
        context.writeAndFlush(wrapOutboundOut(input), promise: nil)
        context.close(mode: .output, promise: nil)
    }

    func channelRead(context: ChannelHandlerContext, data: NIOAny) {
        let channelData = unwrapInboundIn(data)

        switch channelData.data {
        case .byteBuffer(let buffer):
            // Data may still arrive while the channel closes.
            guard !limitExceeded else { return }
            guard outputBuffer.readableBytes + buffer.readableBytes <= maxOutputBytes else {
                limitExceeded = true
                outputBuffer = ByteBuffer()
                failWithError(SSHError.outputLimitExceeded(maxOutputBytes), context: context)
                return
            }
            // Collect all output (stdout and stderr)
            var mutableBuffer = buffer
            outputBuffer.writeBuffer(&mutableBuffer)
        case .fileRegion:
            // Not expected, ignore
            break
        }
    }

    func userInboundEventTriggered(context: ChannelHandlerContext, event: Any) {
        switch event {
        case let status as SSHChannelRequestEvent.ExitStatus:
            // The guest picks this 32-bit value; one above Int32.max must not trap.
            exitStatus = Int32(truncatingIfNeeded: status.exitStatus)
            checkCompletion(context: context)

        case let channelEvent as ChannelEvent where channelEvent == .inputClosed:
            channelClosed = true
            checkCompletion(context: context)

        default:
            context.fireUserInboundEventTriggered(event)
        }
    }

    func channelInactive(context: ChannelHandlerContext) {
        channelClosed = true
        if exitStatus == nil {
            failForMissingExitStatus()
        } else {
            checkCompletion(context: context)
        }
    }

    func errorCaught(context: ChannelHandlerContext, error: Error) {
        failWithError(error, context: context)
    }

    func handlerRemoved(context: ChannelHandlerContext) {
        if exitStatus == nil {
            failForMissingExitStatus()
        } else {
            checkCompletion(context: context)
        }
    }

    private func checkCompletion(context: ChannelHandlerContext) {
        if let status = exitStatus, channelClosed {
            let output = outputBuffer.readString(length: outputBuffer.readableBytes) ?? ""
            resultState.succeed(SSHResult(exitCode: status, output: output))
        }
    }

    private func failForMissingExitStatus() {
        resultState.fail(
            SSHError.commandFailed(
                exitCode: -1,
                message: "SSH channel closed without an exit status"
            )
        )
    }

    private func failWithError(_ error: Error, context: ChannelHandlerContext) {
        if let sshError = error as? SSHError {
            resultState.fail(sshError)
        } else {
            resultState.fail(SSHError.commandFailed(exitCode: -1, message: String(describing: error)))
        }
        context.close(promise: nil)
    }
}

// MARK: - Interactive Session Handler

enum SSHInput {
    /// Hands what `fd` delivers to `onData`, then calls `onEnd` once when it ends
    /// or fails. A descriptor at its end stays readable, so the source has to stop
    /// there: it would otherwise fire without pause for the rest of the session.
    ///
    /// The source has its own serial queue. The global queues share a limited set
    /// of threads, so blocked work elsewhere in the process held up input there.
    static func forward(
        _ fd: Int32,
        onData: @escaping @Sendable (Data) -> Void,
        onEnd: @escaping @Sendable () -> Void
    ) -> DispatchSourceRead {
        let queue = DispatchQueue(label: "com.trycua.lume.ssh-input", qos: .userInitiated)
        let source = DispatchSource.makeReadSource(fileDescriptor: fd, queue: queue)
        source.setEventHandler { [weak source] in
            var buffer = [UInt8](repeating: 0, count: 1024)
            let bytesRead = Darwin.read(fd, &buffer, buffer.count)
            if bytesRead > 0 {
                onData(Data(buffer[0..<bytesRead]))
            } else if bytesRead == 0 || (errno != EINTR && errno != EAGAIN) {
                source?.cancel()
                onEnd()
            }
        }
        source.resume()
        return source
    }
}

/// Handles interactive SSH sessions with stdin/stdout passthrough
/// Note: @unchecked Sendable is safe because this handler is only used on a single event loop
private final class InteractiveSessionHandler: ChannelDuplexHandler, @unchecked Sendable {
    typealias InboundIn = SSHChannelData
    typealias InboundOut = ByteBuffer
    typealias OutboundIn = ByteBuffer
    typealias OutboundOut = SSHChannelData

    private var completePromise: EventLoopPromise<Void>?
    private var stdinSource: DispatchSourceRead?
    private var originalTermios: termios?
    private let stdinFD = FileHandle.standardInput.fileDescriptor

    init(completePromise: EventLoopPromise<Void>) {
        self.completePromise = completePromise
    }

    func handlerAdded(context: ChannelHandlerContext) {
        // nonisolated(unsafe) is safe here because we're on the channel's event loop
        nonisolated(unsafe) let ctx = context
        context.channel.setOption(ChannelOptions.allowRemoteHalfClosure, value: true).whenFailure { error in
            ctx.fireErrorCaught(error)
        }
    }

    func channelActive(context: ChannelHandlerContext) {
        // nonisolated(unsafe) is safe here because we're on the channel's event loop
        nonisolated(unsafe) let ctx = context

        // Request a pseudo-terminal
        let ptyRequest = SSHChannelRequestEvent.PseudoTerminalRequest(
            wantReply: true,
            term: "xterm-256color",
            terminalCharacterWidth: 80,
            terminalRowHeight: 24,
            terminalPixelWidth: 0,
            terminalPixelHeight: 0,
            terminalModes: .init([:])
        )

        context.triggerUserOutboundEvent(ptyRequest).flatMap {
            // Request a shell
            let shellRequest = SSHChannelRequestEvent.ShellRequest(wantReply: true)
            return ctx.triggerUserOutboundEvent(shellRequest)
        }.whenComplete { [weak self] result in
            // Ensure we're on the event loop for NIOLoopBound creation
            guard let self = self else { return }
            ctx.eventLoop.execute { [weak self] in
                switch result {
                case .success:
                    self?.setupTerminalAndStdin(context: ctx)
                case .failure(let error):
                    self?.failWithError(error, context: ctx)
                }
            }
        }
    }

    private func setupTerminalAndStdin(context: ChannelHandlerContext) {
        // The session may have ended meanwhile, and nothing would clean up after it.
        guard completePromise != nil else { return }

        // Save and set raw terminal mode
        var rawTermios = termios()
        if tcgetattr(stdinFD, &rawTermios) == 0 {
            originalTermios = rawTermios
            cfmakeraw(&rawTermios)
            tcsetattr(stdinFD, TCSANOW, &rawTermios)
        }

        // Capture channel and eventLoop directly (both are Sendable)
        // Don't use NIOLoopBound as accessing .value requires being on the event loop
        let channel = context.channel
        let eventLoop = context.eventLoop
        stdinSource = SSHInput.forward(
            stdinFD,
            onData: { data in
                eventLoop.execute {
                    let channelData = SSHChannelData(
                        type: .channel, data: .byteBuffer(channel.allocator.buffer(data: data)))
                    channel.writeAndFlush(NIOAny(channelData), promise: nil)
                }
            },
            onEnd: {
                eventLoop.execute {
                    channel.close(mode: .output, promise: nil)
                }
            })
    }

    func channelRead(context: ChannelHandlerContext, data: NIOAny) {
        let channelData = unwrapInboundIn(data)

        switch channelData.data {
        case .byteBuffer(let buffer):
            // Write to stdout
            let stdoutFD = FileHandle.standardOutput.fileDescriptor
            buffer.withUnsafeReadableBytes { ptr in
                _ = Darwin.write(stdoutFD, ptr.baseAddress, ptr.count)
            }
        case .fileRegion:
            break
        }
    }

    func userInboundEventTriggered(context: ChannelHandlerContext, event: Any) {
        if let channelEvent = event as? ChannelEvent, channelEvent == .inputClosed {
            complete(context: context)
        } else {
            context.fireUserInboundEventTriggered(event)
        }
    }

    func channelInactive(context: ChannelHandlerContext) {
        complete(context: context)
    }

    func errorCaught(context: ChannelHandlerContext, error: Error) {
        failWithError(error, context: context)
    }

    func handlerRemoved(context: ChannelHandlerContext) {
        cleanup()
    }

    private func complete(context: ChannelHandlerContext) {
        cleanup()
        if let promise = completePromise {
            completePromise = nil
            promise.succeed(())
        }
    }

    private func failWithError(_ error: Error, context: ChannelHandlerContext) {
        cleanup()
        if let promise = completePromise {
            completePromise = nil
            promise.fail(error)
        }
        context.close(promise: nil)
    }

    private func cleanup() {
        stdinSource?.cancel()
        stdinSource = nil
        restoreTerminal()
    }

    private func restoreTerminal() {
        if var original = originalTermios {
            tcsetattr(stdinFD, TCSANOW, &original)
            originalTermios = nil
        }
    }
}

// MARK: - Error Handler

/// Handles errors in the SSH pipeline
/// Note: @unchecked Sendable is safe because this handler is only used on a single event loop
private final class SSHErrorHandler: ChannelInboundHandler, @unchecked Sendable {
    typealias InboundIn = Any

    func errorCaught(context: ChannelHandlerContext, error: Error) {
        // Log or handle the error appropriately
        context.close(promise: nil)
    }
}
