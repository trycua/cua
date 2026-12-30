import Foundation
import NIOConcurrencyHelpers
import NIOCore
import NIOHTTP1

/// What one client, or all of them together, may hold of the server. Every
/// limit applies before the API token is checked, so any local process can
/// run into them.
struct HTTPLimits: Sendable {
    /// Requests are small JSON documents; the largest carries a setup YAML.
    var maxBodyBytes = 1 << 20
    /// The request line and headers together, and likewise anything else the
    /// parser holds back, such as chunk extensions and trailers.
    var maxHeadBytes = 64 << 10
    /// Below the 256 descriptors launchd gives a process, which the VMs share.
    var maxConnections = 128
    /// For a new connection to send its first request head, and for any
    /// request to arrive in full after its head.
    var requestTimeout: TimeAmount = .seconds(30)
    /// For the next request on a kept connection. Longer than the 90 seconds
    /// common HTTP client pools keep one, so the client closes first.
    var idleTimeout: TimeAmount = .seconds(120)
    /// For the client to read a response.
    var responseTimeout: TimeAmount = .seconds(60)
}

/// Counts the open connections of one server.
final class HTTPConnectionCounter: Sendable {
    private let open = NIOLockedValueBox(0)
    private let limit: Int

    init(limit: Int) { self.limit = limit }

    func acquire() -> Bool {
        open.withLockedValue { open in
            guard open < limit else { return false }
            open += 1
            return true
        }
    }

    func release() { open.withLockedValue { $0 -= 1 } }
}

/// Closes a connection that sends more than `limit` bytes from which the HTTP
/// parser produces nothing. NIOHTTP1 caps each header field, not their number.
final class HTTPUnparsedBytesLimiter: ChannelInboundHandler {
    typealias InboundIn = ByteBuffer
    typealias OutboundOut = ByteBuffer

    private let limit: Int
    private var unparsed = 0
    /// Off while a request is answered: the pipeline then holds back parsed
    /// parts, and stops reading.
    var isCounting = true { didSet { unparsed = 0 } }
    private var isClosed = false

    init(limit: Int) { self.limit = limit }

    /// The parser produced a part of a request.
    func parsedPart() { unparsed = 0 }

    func channelRead(context: ChannelHandlerContext, data: NIOAny) {
        guard !isClosed else { return }
        if isCounting { unparsed += unwrapInboundIn(data).readableBytes }
        context.fireChannelRead(data)
        guard isCounting, unparsed > limit else { return }
        isClosed = true
        var refusal = context.channel.allocator.buffer(capacity: 128)
        refusal.writeString(
            "HTTP/1.1 431 Request Header Fields Too Large\r\n"
                + "Connection: close\r\nContent-Length: 0\r\n\r\n")
        context.writeAndFlush(wrapOutboundOut(refusal), promise: nil)
        context.close(promise: nil)
    }
}

/// Collects the request parts of one connection from NIOHTTP1's decoder and
/// answers each complete request with `respond`, within `HTTPLimits`.
final class HTTPChannelHandler: ChannelInboundHandler {
    typealias InboundIn = HTTPServerRequestPart
    typealias OutboundOut = HTTPServerResponsePart
    typealias Responder = @Sendable (HTTPRequest) async -> HTTPResponse

    private enum State {
        case awaitingHead
        case receiving(HTTPRequestHead)
        case responding
        /// Answered before its body arrived; the rest of it is dropped.
        case refused
    }

    private let limits: HTTPLimits
    private let connections: HTTPConnectionCounter
    private let unparsedBytes: HTTPUnparsedBytesLimiter
    private let respond: Responder
    private var state = State.awaitingHead
    /// The body received so far. Not part of `state`: matching on that would
    /// share the buffer, and every part appended would copy all of it.
    private var body = ByteBuffer()
    private var isCounted = false
    private var deadline: Scheduled<Void>?

    private init(
        limits: HTTPLimits, connections: HTTPConnectionCounter,
        unparsedBytes: HTTPUnparsedBytesLimiter, respond: @escaping Responder
    ) {
        self.limits = limits
        self.connections = connections
        self.unparsedBytes = unparsedBytes
        self.respond = respond
    }

    /// Sets up an accepted connection. Call on the channel's event loop.
    static func configure(
        _ channel: any Channel, limits: HTTPLimits, connections: HTTPConnectionCounter,
        respond: @escaping Responder
    ) throws {
        let unparsedBytes = HTTPUnparsedBytesLimiter(limit: limits.maxHeadBytes)
        try channel.pipeline.syncOperations.addHandler(unparsedBytes)
        try channel.pipeline.syncOperations.configureHTTPServerPipeline()
        try channel.pipeline.syncOperations.addHandler(
            HTTPChannelHandler(
                limits: limits, connections: connections, unparsedBytes: unparsedBytes,
                respond: respond))
    }

    func channelActive(context: ChannelHandlerContext) {
        isCounted = connections.acquire()
        guard isCounted else {
            context.close(promise: nil)
            return
        }
        setDeadline(limits.requestTimeout, context)
        context.fireChannelActive()
    }

    func channelInactive(context: ChannelHandlerContext) {
        deadline?.cancel()
        if isCounted {
            isCounted = false
            connections.release()
        }
        context.fireChannelInactive()
    }

    func channelRead(context: ChannelHandlerContext, data: NIOAny) {
        unparsedBytes.parsedPart()
        switch (unwrapInboundIn(data), state) {
        case (.head(let head), .awaitingHead):
            setDeadline(limits.requestTimeout, context)
            let declared = head.headers.first(name: "Content-Length").flatMap { Int($0) } ?? 0
            if declared > limits.maxBodyBytes {
                refuseBody(of: head, context)
            } else {
                state = .receiving(head)
            }
        case (.body(var part), .receiving(let head)):
            if part.readableBytes > limits.maxBodyBytes - body.readableBytes {
                refuseBody(of: head, context)
            } else {
                body.writeBuffer(&part)
            }
        case (.end, .receiving(let head)):
            state = .responding
            deadline?.cancel()
            unparsedBytes.isCounting = false
            answer(head, context)
        case (.end, .refused):
            context.close(promise: nil)
        default:
            break
        }
    }

    func errorCaught(context: ChannelHandlerContext, error: Error) {
        Logger.error("Channel error", metadata: ["error": error.localizedDescription])
        context.close(promise: nil)
    }

    private func refuseBody(of head: HTTPRequestHead, _ context: ChannelHandlerContext) {
        state = .refused
        body = ByteBuffer()
        // The deadline set at the head still ends the connection.
        write(
            HTTPResponse(
                statusCode: .payloadTooLarge,
                headers: ["Content-Type": "application/json"],
                body: try? JSONEncoder().encode(
                    APIError(
                        message: "The request body exceeds \(limits.maxBodyBytes) bytes"))),
            to: head, keepAlive: false, context)
    }

    private func answer(_ head: HTTPRequestHead, _ context: ChannelHandlerContext) {
        var headers: [String: String] = [:]
        for (name, value) in head.headers {
            headers[name] = headers[name].map { "\($0), \(value)" } ?? value
        }
        let request = HTTPRequest(
            method: head.method.rawValue,
            path: head.uri,
            headers: headers,
            body: body.readableBytes > 0 ? Data(body.readableBytesView) : nil
        )
        body = ByteBuffer()
        // The promise brings the response back to the event loop, the only
        // place the handler and its context may be used.
        let promise = context.eventLoop.makePromise(of: HTTPResponse.self)
        let respond = respond
        Task { promise.succeed(await respond(request)) }
        promise.futureResult.assumeIsolated().whenSuccess { response in
            guard context.channel.isActive else { return }
            self.setDeadline(self.limits.responseTimeout, context)
            self.write(response, to: head, keepAlive: head.isKeepAlive, context).assumeIsolated()
                .whenComplete { _ in
                    guard context.channel.isActive else { return }
                    guard head.isKeepAlive else {
                        context.close(promise: nil)
                        return
                    }
                    // A pipelined request may already have moved on from here.
                    guard case .awaitingHead = self.state else { return }
                    self.setDeadline(self.limits.idleTimeout, context)
                }
        }
    }

    /// Writes `response` to the request `head`, after which the next request
    /// may arrive when `keepAlive`.
    @discardableResult
    private func write(
        _ response: HTTPResponse, to head: HTTPRequestHead, keepAlive: Bool,
        _ context: ChannelHandlerContext
    ) -> EventLoopFuture<Void> {
        var headers = HTTPHeaders(response.headers.map { ($0.key, $0.value) })
        headers.replaceOrAdd(name: "Content-Length", value: "\(response.body?.count ?? 0)")
        if !keepAlive { headers.replaceOrAdd(name: "Connection", value: "close") }
        let status = HTTPResponseStatus(statusCode: response.statusCode.rawValue)
        context.write(
            wrapOutboundOut(.head(HTTPResponseHead(version: .http1_1, status: status, headers: headers))),
            promise: nil)
        // The client of a HEAD request reads no body, whatever Content-Length
        // says: it would take one for the start of the next response.
        if let body = response.body, head.method != .HEAD {
            context.write(
                wrapOutboundOut(.body(.byteBuffer(context.channel.allocator.buffer(bytes: body)))),
                promise: nil)
        }
        if keepAlive {
            // Before the end goes out: writing it releases a pipelined request.
            state = .awaitingHead
            unparsedBytes.isCounting = true
        }
        let written = context.eventLoop.makePromise(of: Void.self)
        context.writeAndFlush(wrapOutboundOut(.end(nil)), promise: written)
        return written.futureResult
    }

    /// Closes the connection after `delay`, unless a later deadline replaces
    /// this one.
    private func setDeadline(_ delay: TimeAmount, _ context: ChannelHandlerContext) {
        deadline?.cancel()
        deadline = context.eventLoop.assumeIsolated().scheduleTask(in: delay) {
            context.close(promise: nil)
        }
    }
}
