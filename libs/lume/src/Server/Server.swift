import Foundation
import NIOCore
import NIOPosix

// MARK: - Error Types

enum PortError: Error, LocalizedError {
    case alreadyInUse(port: UInt16)

    var errorDescription: String? {
        switch self {
        case .alreadyInUse(let port):
            return "Port \(port) is already in use by another process"
        }
    }
}

// MARK: - Server Class

final class Server: @unchecked Sendable {

    // MARK: - Route Type

    private struct Route {
        let method: String
        let path: String
        let handler: (HTTPRequest) async throws -> HTTPResponse

        func matches(_ request: HTTPRequest) -> Bool {
            if method != request.method { return false }

            let routeParts = path.split(separator: "/")
            let requestParts = request.pathWithoutQuery.split(separator: "/")

            if routeParts.count != requestParts.count { return false }

            for (routePart, requestPart) in zip(routeParts, requestParts) {
                if routePart.hasPrefix(":") { continue }
                if routePart != requestPart { return false }
            }

            return true
        }
    }

    // MARK: - Properties

    private let portNumber: UInt16
    private let controller: LumeController
    let telemetryClient: TelemetryClient
    private let requestGuard: RequestGuard
    private var routes: [Route]
    // _channelLock guards both _serverChannel and _eventLoopGroup, which are
    // written in start() and read in stop() — potentially from different tasks.
    private let _channelLock = NSLock()
    private var _serverChannel: (any Channel)?
    private var _eventLoopGroup: (any EventLoopGroup)?

    private var serverChannel: (any Channel)? {
        get { _channelLock.withLock { _serverChannel } }
        set { _channelLock.withLock { _serverChannel = newValue } }
    }
    private var eventLoopGroup: (any EventLoopGroup)? {
        get { _channelLock.withLock { _eventLoopGroup } }
        set { _channelLock.withLock { _eventLoopGroup = newValue } }
    }

    // MARK: - Initialization

    init(
        port: UInt16 = LumeChannel.current.lumePort,
        apiToken: String,
        telemetryClient: TelemetryClient = .shared
    ) {
        self.portNumber = port
        self.controller = LumeController()
        self.telemetryClient = telemetryClient
        self.requestGuard = RequestGuard(token: apiToken)
        self.routes = []
        self.setupRoutes()
    }

    // MARK: - Route Setup

    private func setupRoutes() {
        routes = [
            Route(
                method: "GET", path: "/lume/vms",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    let storage = try self.extractQueryParam(request: request, name: "storage")
                    return try await self.handleListVMs(storage: storage)
                }),
            Route(
                method: "GET", path: "/lume/vms/:name",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    let params = self.extractPathParams(pattern: "/lume/vms/:name", from: request)
                    guard let name = params["name"] else {
                        return HTTPResponse(statusCode: .badRequest, body: "Missing VM name")
                    }
                    let storage = try self.extractQueryParam(request: request, name: "storage")
                    return try await self.handleGetVM(name: name, storage: storage)
                }),
            Route(
                method: "DELETE", path: "/lume/vms/:name",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    let params = self.extractPathParams(pattern: "/lume/vms/:name", from: request)
                    guard let name = params["name"] else {
                        return HTTPResponse(statusCode: .badRequest, body: "Missing VM name")
                    }
                    let storage = try self.extractQueryParam(request: request, name: "storage")
                    return try await self.handleDeleteVM(name: name, storage: storage)
                }),
            Route(
                method: "POST", path: "/lume/vms",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    return try await self.handleCreateVM(request.body)
                }),
            Route(
                method: "POST", path: "/lume/vms/clone",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    return try await self.handleCloneVM(request.body)
                }),
            Route(
                method: "PATCH", path: "/lume/vms/:name",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    let params = self.extractPathParams(pattern: "/lume/vms/:name", from: request)
                    guard let name = params["name"] else {
                        return HTTPResponse(statusCode: .badRequest, body: "Missing VM name")
                    }
                    return try await self.handleSetVM(name: name, body: request.body)
                }),
            Route(
                method: "POST", path: "/lume/vms/:name/run",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    let params = self.extractPathParams(pattern: "/lume/vms/:name/run", from: request)
                    guard let name = params["name"] else {
                        return HTTPResponse(statusCode: .badRequest, body: "Missing VM name")
                    }
                    return try await self.handleRunVM(name: name, body: request.body)
                }),
            Route(
                method: "POST", path: "/lume/vms/:name/stop",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    let params = self.extractPathParams(
                        pattern: "/lume/vms/:name/stop", from: request)
                    guard let name = params["name"] else {
                        return HTTPResponse(statusCode: .badRequest, body: "Missing VM name")
                    }
                    Logger.info(
                        "Processing stop VM request",
                        metadata: Self.logMetadata(for: request))
                    var options = StopVMRequest()
                    if let body = request.body, !body.isEmpty {
                        // Without its storage, the request would stop the VM of
                        // that name in the default one.
                        guard let decoded = try? JSONDecoder().decode(StopVMRequest.self, from: body)
                        else { return .badRequest(message: "Invalid request body") }
                        options = decoded
                    }
                    return try await self.handleStopVM(
                        name: name, storage: options.storage, force: options.force ?? false,
                        timeout: max(options.timeout ?? VM.defaultStopTimeout, 0))
                }),
            Route(
                method: "POST", path: "/lume/vms/:name/suspend",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    let params = self.extractPathParams(
                        pattern: "/lume/vms/:name/suspend", from: request)
                    guard let name = params["name"] else {
                        return HTTPResponse(statusCode: .badRequest, body: "Missing VM name")
                    }
                    var options = SuspendVMRequest()
                    if let body = request.body, !body.isEmpty {
                        // Without its storage, the request would suspend the VM
                        // of that name that runs from another one.
                        guard
                            let decoded = try? JSONDecoder().decode(
                                SuspendVMRequest.self, from: body)
                        else { return .badRequest(message: "Invalid request body") }
                        options = decoded
                    }
                    return try await self.handleSuspendVM(name: name, storage: options.storage)
                }),
            Route(
                method: "POST", path: "/lume/vms/:name/rename",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    let params = self.extractPathParams(
                        pattern: "/lume/vms/:name/rename", from: request)
                    guard let name = params["name"] else {
                        return HTTPResponse(statusCode: .badRequest, body: "Missing VM name")
                    }
                    return try await self.handleRenameVM(name: name, body: request.body)
                }),
            Route(
                method: "POST", path: "/lume/vms/:name/setup",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    let params = self.extractPathParams(
                        pattern: "/lume/vms/:name/setup", from: request)
                    guard let name = params["name"] else {
                        return HTTPResponse(statusCode: .badRequest, body: "Missing VM name")
                    }
                    return try await self.handleSetupVM(name: name, body: request.body)
                }),
            Route(
                method: "GET", path: "/lume/ipsw",
                handler: { [weak self] _ in
                    guard let self else { throw HTTPError.internalError }
                    return try await self.handleIPSW()
                }),
            Route(
                method: "POST", path: "/lume/pull",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    return try await self.handlePull(request.body)
                }),
            Route(
                method: "POST", path: "/lume/pull/start",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    return try await self.handlePullStart(request.body)
                }),
            Route(
                method: "POST", path: "/lume/pull/cancel",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    return try await self.handlePullCancel(request.body)
                }),
            Route(
                method: "POST", path: "/lume/prune",
                handler: { [weak self] _ in
                    guard let self else { throw HTTPError.internalError }
                    return try await self.handlePruneImages()
                }),
            Route(
                method: "GET", path: "/lume/images",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    return try await self.handleGetImages(request)
                }),
            Route(
                method: "GET", path: "/lume/config",
                handler: { [weak self] _ in
                    guard let self else { throw HTTPError.internalError }
                    return try await self.handleGetConfig()
                }),
            Route(
                method: "POST", path: "/lume/config",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    return try await self.handleUpdateConfig(request.body)
                }),
            Route(
                method: "GET", path: "/lume/config/locations",
                handler: { [weak self] _ in
                    guard let self else { throw HTTPError.internalError }
                    return try await self.handleGetLocations()
                }),
            Route(
                method: "POST", path: "/lume/config/locations",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    return try await self.handleAddLocation(request.body)
                }),
            Route(
                method: "DELETE", path: "/lume/config/locations/:name",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    let params = self.extractPathParams(
                        pattern: "/lume/config/locations/:name", from: request)
                    guard let name = params["name"] else {
                        return HTTPResponse(statusCode: .badRequest, body: "Missing location name")
                    }
                    return try await self.handleRemoveLocation(name)
                }),
            Route(
                method: "GET", path: "/lume/logs",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    let type = try self.extractQueryParam(request: request, name: "type")
                    var lines: Int?
                    if let value = try self.extractQueryParam(request: request, name: "lines") {
                        guard let count = Int(value), count >= 0 else {
                            return .badRequest(message: "'lines' must be a non-negative integer")
                        }
                        lines = count
                    }
                    return try await self.handleGetLogs(type: type, lines: lines)
                }),
            Route(
                method: "POST", path: "/lume/config/locations/default/:name",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    let params = self.extractPathParams(
                        pattern: "/lume/config/locations/default/:name", from: request)
                    guard let name = params["name"] else {
                        return HTTPResponse(statusCode: .badRequest, body: "Missing location name")
                    }
                    return try await self.handleSetDefaultLocation(name)
                }),
            Route(
                method: "POST", path: "/lume/vms/push",
                handler: { [weak self] request in
                    guard let self else { throw HTTPError.internalError }
                    return try await self.handlePush(request.body)
                }),
            Route(
                method: "GET", path: "/lume/host/status",
                handler: { [weak self] _ in
                    guard let self else { throw HTTPError.internalError }
                    return try await self.handleGetHostStatus()
                }),
        ]
    }

    // MARK: - Helpers

    /// The decoded value of query parameter `name`, or nil when the request has
    /// none. One without a readable value is refused: read as absent, a request
    /// for a VM in one storage would act on its namesake in the default one.
    func extractQueryParam(request: HTTPRequest, name: String) throws -> String? {
        let parts = request.path.split(separator: "?", maxSplits: 1)
        guard parts.count > 1 else { return nil }
        guard let components = URLComponents(string: "http://placeholder.com?" + parts[1]) else {
            throw HTTPError.invalidQuery(name)
        }
        guard let item = components.queryItems?.first(where: { $0.name == name }) else { return nil }
        // Already decoded: decoding again would change a value such as "50%".
        guard let value = item.value else { throw HTTPError.invalidQuery(name) }
        return value
    }

    /// The decoded path parameters. One with a malformed escape is left out, so
    /// the route answers 400. Decoding comes after splitting: an encoded slash
    /// stays inside its parameter, where name validation refuses it.
    private func extractPathParams(pattern: String, from request: HTTPRequest) -> [String: String] {
        var params: [String: String] = [:]
        let routeParts = pattern.split(separator: "/")
        let requestParts = request.pathWithoutQuery.split(separator: "/")
        for (routePart, requestPart) in zip(routeParts, requestParts) {
            if routePart.hasPrefix(":") {
                params[String(routePart.dropFirst())] = requestPart.removingPercentEncoding
            }
        }
        return params
    }

    // MARK: - Server Lifecycle

    func start() async throws {
        let group = MultiThreadedEventLoopGroup(numberOfThreads: System.coreCount)
        eventLoopGroup = group
        let limits = HTTPLimits()
        let connections = HTTPConnectionCounter(limit: limits.maxConnections)

        let bootstrap = ServerBootstrap(group: group)
            .serverChannelOption(ChannelOptions.backlog, value: 256)
            .serverChannelOption(ChannelOptions.socketOption(.so_reuseaddr), value: 1)
            .childChannelInitializer { channel in
                channel.eventLoop.makeCompletedFuture(withResultOf: {
                    try HTTPChannelHandler.configure(
                        channel, limits: limits, connections: connections, respond: self.respond(to:))
                })
            }

        do {
            let channel = try await bootstrap.bind(host: "127.0.0.1", port: Int(portNumber)).get()
            serverChannel = channel
            Logger.info("Server started", metadata: ["port": "\(portNumber)"])
            try await channel.closeFuture.get()
        } catch let ioError as IOError where ioError.errnoCode == EADDRINUSE {
            try? await group.shutdownGracefully()
            throw PortError.alreadyInUse(port: portNumber)
        } catch {
            try? await group.shutdownGracefully()
            throw error
        }
        try? await group.shutdownGracefully()
    }

    func stop() {
        serverChannel?.close(promise: nil)
        if let group = eventLoopGroup {
            Task { try? await group.shutdownGracefully() }
        }
    }

    // MARK: - Request Handling

    // Operations whose handlers record `lume_operation_completed` once their
    // detached background work finishes. Skipping the synchronous 202 event
    // guarantees at most one completion event per HTTP request.
    private static let asyncCompletionOperations: Swift.Set<String> = ["pull_start", "push"]

    static func operationTelemetryDetails(
        operation: String, body: Data?
    ) -> (guestOS: String?, properties: [String: Any]) {
        switch operation {
        case "create":
            guard let body,
                let request = try? JSONDecoder().decode(CreateVMRequest.self, from: body)
            else {
                return (nil, [:])
            }
            let osType = request.os.lowercased()
            return (osType, ["os_type": osType, "cpu": request.cpu])
        case "run":
            guard let body else { return (nil, ["headless": false]) }
            guard let request = try? JSONDecoder().decode(RunVMRequest.self, from: body) else {
                return (nil, [:])
            }
            return (nil, ["headless": request.noDisplay ?? false])
        case "pull", "pull_start":
            guard let body,
                let request = try? JSONDecoder().decode(PullRequest.self, from: body)
            else {
                return (nil, [:])
            }
            return (
                nil,
                [
                    "image": TelemetryClient.imageId(
                        request.image, registry: request.registry, organization: request.organization
                    )
                ]
            )
        default:
            return (nil, [:])
        }
    }

    /// What the log says about a request. Bodies and headers are never logged:
    /// they carry the API token and VNC and registry passwords.
    static func logMetadata(for request: HTTPRequest) -> Logger.Metadata {
        [
            "method": request.method,
            "path": request.pathWithoutQuery,
            "bodyBytes": "\(request.body?.count ?? 0)",
        ]
    }

    static func logMetadata(for response: HTTPResponse) -> Logger.Metadata {
        [
            "statusCode": "\(response.statusCode.rawValue)",
            "bodyBytes": "\(response.body?.count ?? 0)",
        ]
    }

    /// Answers a request, turning an error a route throws into a 500.
    @Sendable func respond(to request: HTTPRequest) async -> HTTPResponse {
        do {
            return try await handleRequest(request)
        } catch {
            return errorResponse(error)
        }
    }

    /// The one way into the routes: every request passes the guard first.
    func handleRequest(_ request: HTTPRequest) async throws -> HTTPResponse {
        Logger.info("Received request", metadata: Self.logMetadata(for: request))
        if let refusal = requestGuard.rejection(for: request) {
            Logger.warning("Refused request", metadata: Self.logMetadata(for: refusal))
            return refusal
        }
        let response = try await dispatch(request)
        Logger.info("Sending response", metadata: Self.logMetadata(for: response))
        return response
    }

    private func dispatch(_ request: HTTPRequest) async throws -> HTTPResponse {
        guard let route = routes.first(where: { $0.matches(request) }) else {
            return HTTPResponse(statusCode: .notFound, body: "Not found")
        }

        let operation = TelemetryClient.httpOperation(method: route.method, routePath: route.path)
        let method = route.method.uppercased()
        let shouldRecordOperation =
            method != "GET" && method != "HEAD" && !TelemetryClient.isReadOnlyOperation(operation)
        let startedAt = Date()
        let response: HTTPResponse
        do {
            do {
                response = try await route.handler(request)
            } catch HTTPError.invalidQuery(let name) {
                response = .badRequest(message: "Query parameter '\(name)' has no valid value")
            }
            let deferredToAsyncCompletion =
                response.statusCode == .accepted
                && Self.asyncCompletionOperations.contains(operation)
            if shouldRecordOperation && !deferredToAsyncCompletion {
                let success = response.statusCode.rawValue < 400
                let errorClass: TelemetryErrorClass
                switch response.statusCode {
                case .badRequest: errorClass = .invalidParams
                case .notFound: errorClass = .notFound
                case .conflict: errorClass = .conflict
                case .internalServerError: errorClass = .internalError
                default: errorClass = .none
                }
                let details = Self.operationTelemetryDetails(
                    operation: operation, body: request.body)
                telemetryClient.recordOperationCompleted(
                    operation: operation,
                    transport: .http,
                    success: success,
                    errorClass: errorClass,
                    elapsed: Date().timeIntervalSince(startedAt),
                    guestOS: details.guestOS,
                    phase: response.statusCode == .accepted ? "accepted" : "completed",
                    additionalProperties: details.properties
                )
            }
        } catch {
            if shouldRecordOperation {
                let details = Self.operationTelemetryDetails(
                    operation: operation, body: request.body)
                telemetryClient.recordOperationCompleted(
                    operation: operation,
                    transport: .http,
                    success: false,
                    errorClass: .internalError,
                    elapsed: Date().timeIntervalSince(startedAt),
                    guestOS: details.guestOS,
                    additionalProperties: details.properties
                )
            }
            throw error
        }

        return response
    }

    func errorResponse(_ error: Error) -> HTTPResponse {
        HTTPResponse(
            statusCode: .internalServerError,
            headers: ["Content-Type": "application/json"],
            body: try! JSONEncoder().encode(APIError(message: error.localizedDescription))
        )
    }
}
