import Foundation
import NIOConcurrencyHelpers
import NIOCore
import NIOEmbedded
import NIOHTTP1
import Testing

@testable import lume

/// Drives the server's connection handling over an in-memory channel, whose
/// clock moves only when a test advances it.
@Suite("HTTP connection limits")
struct HTTPConnectionTests {
    private static let limits = HTTPLimits(
        maxBodyBytes: 100, maxHeadBytes: 1000, maxConnections: 2,
        requestTimeout: .seconds(30), idleTimeout: .seconds(120), responseTimeout: .seconds(60))

    private final class Client {
        let channel = NIOAsyncTestingChannel()
        let requests = NIOLockedValueBox<[HTTPRequest]>([])

        init(
            connections: HTTPConnectionCounter = .init(limit: 2),
            respond: (@Sendable (HTTPRequest) async -> HTTPResponse)? = nil
        ) async throws {
            let channel = channel
            let requests = requests
            try await channel.testingEventLoop.executeInContext {
                try HTTPChannelHandler.configure(
                    channel, limits: HTTPConnectionTests.limits, connections: connections
                ) { request in
                    requests.withLockedValue { $0.append(request) }
                    return await respond?(request) ?? HTTPResponse(statusCode: .ok, body: "done")
                }
            }
            try await channel.connect(to: SocketAddress(ipAddress: "127.0.0.1", port: 1)).get()
        }

        func send(_ text: String) async throws {
            try await channel.writeInbound(ByteBuffer(string: text))
        }

        func advance(_ time: TimeAmount) async {
            await channel.testingEventLoop.advanceTime(by: time)
        }

        /// What the server sent since the last call.
        func received() async throws -> String {
            var text = ""
            while let part = try await channel.readOutbound(as: ByteBuffer.self) {
                text += String(buffer: part)
            }
            return text
        }

        /// The next response, once it is complete.
        func response(endingWith end: String = "done") async throws -> String {
            var text = ""
            while !text.hasSuffix(end) {
                text += String(buffer: try await channel.waitForOutboundWrite(as: ByteBuffer.self))
            }
            return text
        }

        var isOpen: Bool { channel.isActive }
        var requestCount: Int { requests.withLockedValue { $0.count } }
    }

    private static let get = "GET /lume/config HTTP/1.1\r\nHost: localhost\r\n\r\n"

    @Test("Requests on a kept connection are answered in turn")
    func keepAlive() async throws {
        let client = try await Client()
        for _ in 0..<2 {
            try await client.send(Self.get)
            let response = try await client.response()
            #expect(response.hasPrefix("HTTP/1.1 200 OK\r\n"))
            #expect(response.contains("Content-Length: 4\r\n"))
        }
        #expect(client.isOpen)
        // Two at once.
        try await client.send(Self.get + Self.get)
        for _ in 0..<2 { _ = try await client.response() }
        #expect(client.requestCount == 4)
        #expect(client.isOpen)
    }

    @Test("The answer to HEAD has no body, so the next response is read right")
    func headHasNoBody() async throws {
        let client = try await Client()
        try await client.send("HEAD /lume/config HTTP/1.1\r\nHost: localhost\r\n\r\n" + Self.get)
        let responses = try await client.response()
        let parts = responses.components(separatedBy: "\r\n\r\n")
        #expect(parts.count == 3)
        #expect(parts[0].contains("Content-Length: 4"))
        #expect(parts[1].hasPrefix("HTTP/1.1 200 OK\r\n"), "\(responses)")
        #expect(parts.last == "done")
    }

    @Test("Connection: close and HTTP/1.0 end the connection after the response")
    func closesWhenAsked() async throws {
        for request in [
            "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            "GET / HTTP/1.0\r\nHost: localhost\r\n\r\n",
        ] {
            let client = try await Client()
            try await client.send(request)
            #expect(try await client.response().lowercased().contains("connection: close\r\n"))
            try await client.channel.closeFuture.get()
            #expect(!client.isOpen)
        }
    }

    // MARK: - Size

    @Test("A body up to the limit arrives whole")
    func bodyAtTheLimit() async throws {
        let client = try await Client()
        try await client.send("POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100\r\n\r\n")
        try await client.send(String(repeating: "a", count: 60))
        try await client.send(String(repeating: "b", count: 40))
        _ = try await client.response()
        let body = client.requests.withLockedValue { $0.first?.body }
        #expect(
            body
                == Data(
                    (String(repeating: "a", count: 60) + String(repeating: "b", count: 40)).utf8))
    }

    @Test("A body declared over the limit is a 413 before it arrives")
    func declaredBodyOverTheLimit() async throws {
        let client = try await Client()
        try await client.send("POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 101\r\n\r\n")
        let response = try await client.received()
        #expect(response.hasPrefix("HTTP/1.1 413 Payload Too Large\r\n"))
        #expect(response.contains("Connection: close\r\n"))
        // The body still on its way is read, so the client sees the response.
        #expect(client.isOpen)
        try await client.send(String(repeating: "a", count: 101))
        #expect(!client.isOpen)
        #expect(client.requestCount == 0)
    }

    @Test("A chunked body over the limit is a 413, and cannot go on forever")
    func chunkedBodyOverTheLimit() async throws {
        let client = try await Client()
        try await client.send(
            "POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n")
        let chunk = "32\r\n" + String(repeating: "a", count: 50) + "\r\n"
        try await client.send(chunk + chunk)
        #expect(try await client.received() == "")
        try await client.send("1\r\na\r\n")
        #expect(try await client.received().hasPrefix("HTTP/1.1 413 "))
        for _ in 0..<3 {
            await client.advance(.seconds(9))
            try await client.send(chunk)
            #expect(client.isOpen)
        }
        await client.advance(.seconds(3))
        #expect(!client.isOpen)
        #expect(client.requestCount == 0)
    }

    @Test("Headers without end are a 431, however many fields they are spread over")
    func headOverTheLimit() async throws {
        let client = try await Client()
        try await client.send("GET / HTTP/1.1\r\nHost: localhost\r\n")
        for index in 0..<50 where client.isOpen {
            try await client.send("X-\(index): \(String(repeating: "a", count: 20))\r\n")
        }
        #expect(!client.isOpen)
        #expect(try await client.received().hasPrefix("HTTP/1.1 431 "))
        #expect(client.requestCount == 0)
    }

    @Test("Trailers without end close the connection")
    func trailersOverTheLimit() async throws {
        let client = try await Client()
        try await client.send(
            "POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\n")
        for index in 0..<50 where client.isOpen {
            try await client.send("X-\(index): \(String(repeating: "a", count: 20))\r\n")
        }
        #expect(!client.isOpen)
        #expect(client.requestCount == 0)
    }

    // MARK: - Time

    @Test("A connection that sends nothing, or its head byte by byte, is closed")
    func slowHead() async throws {
        let silent = try await Client()
        await silent.advance(.seconds(29))
        #expect(silent.isOpen)
        await silent.advance(.seconds(1))
        #expect(!silent.isOpen)

        let slow = try await Client()
        for character in "GET / HTTP/1.1\r\nHost: localhos".prefix(29) {
            await slow.advance(.seconds(1))
            try await slow.send(String(character))
        }
        #expect(slow.isOpen)
        await slow.advance(.seconds(1))
        #expect(!slow.isOpen)
    }

    @Test("A body that trickles in does not extend its deadline")
    func slowBody() async throws {
        let client = try await Client()
        await client.advance(.seconds(20))
        try await client.send("POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 90\r\n\r\n")
        for _ in 0..<29 {
            await client.advance(.seconds(1))
            try await client.send("a")
        }
        #expect(client.isOpen)
        await client.advance(.seconds(1))
        #expect(!client.isOpen)
        #expect(client.requestCount == 0)
    }

    @Test("A request may take hours to answer; the kept connection then idles out")
    func slowResponse() async throws {
        let (gate, open) = AsyncStream.makeStream(of: Void.self)
        let client = try await Client { _ in
            for await _ in gate {}
            return HTTPResponse(statusCode: .ok, body: "done")
        }
        try await client.send(Self.get)
        await client.advance(.hours(5))
        #expect(client.isOpen)
        open.finish()
        _ = try await client.response()
        await client.advance(.seconds(119))
        #expect(client.isOpen)
        await client.advance(.seconds(1))
        #expect(!client.isOpen)
    }

    // MARK: - Connections

    @Test("Connections over the limit are closed; one that ends makes room")
    func connectionLimit() async throws {
        let connections = HTTPConnectionCounter(limit: 2)
        let first = try await Client(connections: connections)
        let second = try await Client(connections: connections)
        let third = try await Client(connections: connections)
        #expect(first.isOpen && second.isOpen && !third.isOpen)
        // The refused one gave back nothing it did not take.
        #expect(try await !Client(connections: connections).isOpen)
        try await first.channel.close().get()
        #expect(try await Client(connections: connections).isOpen)
    }
}

@Suite("HTTP routing with a query")
struct HTTPQueryTests {
    private let server = Server(port: 0, apiToken: testAPIToken)

    private func send(_ method: String, _ path: String, body: String? = nil) async throws
        -> HTTPResponse
    {
        try await server.handleRequest(
            HTTPRequest(
                method: method, path: path, headers: testAPIHeaders, body: body.map { Data($0.utf8) }))
    }

    private func text(_ response: HTTPResponse) -> String {
        String(decoding: response.body ?? Data(), as: UTF8.self)
    }

    @Test("A query does not take part in matching the route")
    func queryIsNotPartOfTheRoute() async throws {
        #expect(try await send("GET", "/lume/config?x=/a/b").statusCode == .ok)
        #expect(try await send("GET", "/lume/logs?type=info&lines=5").statusCode == .ok)
        #expect(try await send("GET", "/lume/log?s").statusCode == .notFound)
    }

    @Test("A VM name in the path is decoded once")
    func encodedName() async throws {
        let id = UUID().uuidString
        for (path, name) in [("my%20vm-", "my vm-"), ("caf%C3%A9-", "caf\u{e9}-"), ("50%25-", "50%-")] {
            let response = try await send("POST", "/lume/vms/\(path)\(id)/stop")
            #expect(response.statusCode == .badRequest)
            #expect(text(response).contains(name + id), "\(text(response))")
        }
    }

    @Test("A path that hides a separator, a parent or a broken escape is refused",
          arguments: ["..%2F..%2Fx", "%2e%2e", "a%2Fb", "a%00b", "a%0Ab", "%zz", "%"])
    func hostileName(name: String) async throws {
        for method in ["GET", "DELETE"] {
            let response = try await send(method, "/lume/vms/\(name)")
            #expect(response.statusCode == .badRequest)
            #expect(!text(response).contains("not found"), "\(text(response))")
        }
    }

    @Test("A stop request whose fields have the wrong type stops nothing", arguments: [
        #"{"storage":5}"#, #"{"force":"yes"}"#, #"{"timeout":"10"}"#, "[]", "{",
    ])
    func mistypedStop(body: String) async throws {
        let response = try await send("POST", "/lume/vms/none-\(UUID().uuidString)/stop", body: body)
        #expect(response.statusCode == .badRequest)
        #expect(text(response).contains("Invalid request body"), "\(text(response))")
    }

    @Test("Log line counts that are not one are a 400")
    func logLines() async throws {
        for lines in ["-1", "-9223372036854775808", "many", "", "99999999999999999999"] {
            let response = try await send("GET", "/lume/logs?lines=\(lines)")
            #expect(response.statusCode == .badRequest, "\(lines)")
        }
        #expect(try await send("GET", "/lume/logs?lines=0").statusCode == .ok)
    }

    @Test("A storage path with a percent sign reaches the route, decoded once")
    func storageIsDecodedOnce() async throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-50%-\(UUID().uuidString)", isDirectory: true)
        let vm = root.appendingPathComponent("vm", isDirectory: true)
        try FileManager.default.createDirectory(at: vm, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        for file in ["disk.img", "nvram.bin"] {
            try Data(count: 1024).write(to: vm.appendingPathComponent(file))
        }
        var config = try VMConfig(
            os: "macOS", cpuCount: 1, memorySize: 1024, diskSize: 1024, display: "1024x768")
        config.setMacAddress("00:11:22:33:44:57")
        try JSONEncoder().encode(config).write(to: vm.appendingPathComponent("config.json"))

        let storage = try #require(
            root.path.addingPercentEncoding(withAllowedCharacters: .alphanumerics))
        let response = try await send("GET", "/lume/vms/vm?storage=\(storage)")
        #expect(response.statusCode == .ok, "\(text(response))")
    }

    @Test("A storage that cannot be read is a 400, not the default storage", arguments: [
        "storage=%FF", "storage", "other=1&storage=%C3",
    ])
    func unreadableStorage(query: String) async throws {
        let vm = "/lume/vms/none-\(UUID().uuidString)"
        for (method, path) in [("GET", "/lume/vms"), ("GET", vm), ("DELETE", vm)] {
            let response = try await send(method, "\(path)?\(query)")
            #expect(response.statusCode == .badRequest, "\(method) \(path)")
            #expect(text(response).contains("'storage'"), "\(text(response))")
        }
    }

    @Test("A stop whose body cannot be read stops nothing")
    func stopWithUnreadableBody() async throws {
        for body in ["{\"storage\":\"/a", "[]", "\"x\""] {
            let response = try await send("POST", "/lume/vms/no-such-vm/stop", body: body)
            #expect(response.statusCode == .badRequest)
            #expect(text(response).contains("Invalid request body"), "\(body)")
        }
    }
}
