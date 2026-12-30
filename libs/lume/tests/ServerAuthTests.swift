import Foundation
import Testing

@testable import lume

/// The API token and headers the in-process server tests use.
let testAPIToken = String(repeating: "ab12", count: 16)
let testAPIHeaders = [
    "Host": "127.0.0.1:7777",
    "Authorization": "Bearer \(testAPIToken)",
    "Content-Type": "application/json",
]

private func temporaryHome() -> URL {
    FileManager.default.temporaryDirectory
        .appendingPathComponent("lume-auth-\(UUID().uuidString)", isDirectory: true)
}

private func permissions(_ url: URL) throws -> Int {
    let attributes = try FileManager.default.attributesOfItem(atPath: url.path)
    return try #require(attributes[.posixPermissions] as? NSNumber).intValue
}

@Suite("Lume server request guard")
struct ServerAuthTests {
    private let server = Server(port: 0, apiToken: testAPIToken)

    /// Sends a request with the valid headers changed by `overrides` (nil
    /// removes a header).
    private func send(
        _ method: String = "GET", _ path: String = "/lume/config",
        _ overrides: [String: String?] = [:], body: String? = nil
    ) async throws -> HTTPResponse {
        var headers = testAPIHeaders
        for (name, value) in overrides { headers[name] = value }
        return try await server.handleRequest(
            HTTPRequest(
                method: method, path: path, headers: headers, body: body.map { Data($0.utf8) }))
    }

    @Test("A request with the token is served")
    func validToken() async throws {
        #expect(try await send().statusCode == .ok)
        #expect(
            try await send("GET", "/lume/config", ["Authorization": "bearer \(testAPIToken)"])
                .statusCode == .ok)
    }

    @Test("A missing or wrong token is a 401")
    func badToken() async throws {
        let values: [String?] = [
            nil, "", "Bearer", "Bearer ", testAPIToken, "Basic \(testAPIToken)",
            "Bearer \(testAPIToken)0", "Bearer \(testAPIToken.dropLast())",
            "Bearer \(String(repeating: "0", count: 64))",
            "Bearer \(testAPIToken), Bearer \(testAPIToken)",
        ]
        for value in values {
            let response = try await send("GET", "/lume/config", ["Authorization": value])
            #expect(response.statusCode == .unauthorized, "\(value ?? "none")")
            #expect(response.headers["WWW-Authenticate"] == "Bearer")
            let body = String(decoding: response.body ?? Data(), as: UTF8.self)
            #expect(!body.contains(testAPIToken))
        }
    }

    @Test("Every route needs the token, unknown ones included")
    func everyRouteNeedsTheToken() async throws {
        let routes = APIDocExtractor.extractAll().endpoints
        #expect(routes.count > 20)
        for route in routes {
            let response = try await send(route.method, route.path, ["Authorization": nil])
            #expect(response.statusCode == .unauthorized, "\(route.method) \(route.path)")
        }
        #expect(
            try await send("GET", "/nowhere", ["Authorization": nil]).statusCode == .unauthorized)
        #expect(try await send("GET", "/nowhere").statusCode == .notFound)
    }

    @Test("Only a loopback Host is accepted")
    func hostHeader() async throws {
        for host in ["localhost", "LOCALHOST:7777", "127.0.0.1", "127.0.0.1:1", "[::1]", "[::1]:7777"] {
            #expect(try await send("GET", "/lume/config", ["Host": host]).statusCode == .ok, "\(host)")
        }
        let refused: [String?] = [
            nil, "", "attacker.example", "attacker.example:7777", "localhost.attacker.example",
            "127.0.0.1.attacker.example:7777", "localhost:", "localhost:x", "localhost:99999",
            "localhost@attacker.example", "host.docker.internal:7777", "0.0.0.0:7777", "::1",
            "localhost, attacker.example",
        ]
        for host in refused {
            let response = try await send("GET", "/lume/config", ["Host": host])
            #expect(response.statusCode == .forbidden, "\(host ?? "none")")
        }
    }

    @Test("A request with an Origin is refused, even with the token")
    func originHeader() async throws {
        for origin in ["https://attacker.example", "http://localhost:7777", "null", ""] {
            let response = try await send("GET", "/lume/config", ["Origin": origin])
            #expect(response.statusCode == .forbidden, "\(origin)")
            #expect(response.headers.keys.allSatisfy { !$0.hasPrefix("Access-Control") })
        }
        #expect(
            try await send("GET", "/lume/config", ["origin": "null"]).statusCode == .forbidden)
        #expect(
            try await send("OPTIONS", "/lume/pull", ["Origin": "null"]).statusCode == .forbidden)
    }

    @Test("A body that is not declared as JSON is a 415")
    func contentType() async throws {
        let refused: [String?] = [
            "text/plain", "text/plain;charset=UTF-8", "application/x-www-form-urlencoded",
            "multipart/form-data; boundary=x", "text/plain; application/json",
            "application/json, text/plain", "text/plain, application/json",
            "application/json; charset=utf-8, text/plain",
            "application/json; charset=utf-8, application/json",
            "application/jsonx", "", nil,
        ]
        for type in refused {
            for (method, path) in [
                ("POST", "/lume/pull/cancel"), ("PATCH", "/lume/vms/x"), ("PUT", "/lume/vms/x"),
            ] {
                let response = try await send(method, path, ["Content-Type": type], body: "{}")
                #expect(
                    response.statusCode == .unsupportedMediaType, "\(method) \(type ?? "none")")
            }
        }
        // Accepted types reach the route, which answers for itself.
        for type in ["application/json", "Application/JSON; charset=utf-8"] {
            let response = try await send(
                "POST", "/lume/pull/cancel", ["Content-Type": type], body: "{}")
            #expect(response.statusCode == .badRequest)
        }
        // A POST without a body has nothing to declare.
        #expect(
            try await send("POST", "/lume/pull/cancel", ["Content-Type": nil]).statusCode
                == .badRequest)
        // Mixed-case duplicate Content-Type headers are joined and refused.
        #expect(
            try await send(
                "POST", "/lume/pull/cancel",
                [
                    "Content-Type": "application/json; charset=utf-8",
                    "content-type": "text/plain",
                ],
                body: "{}"
            ).statusCode == .unsupportedMediaType)
    }

    @Test("HTTPRequest(data:) joins duplicate headers case-insensitively")
    func legacyHTTPRequestJoinsDuplicateHeaders() async throws {
        let dupHost = try #require(
            HTTPRequest(
                data: Data(
                    ("GET /lume/config HTTP/1.1\r\n"
                        + "Host: 127.0.0.1:7777\r\n"
                        + "host: attacker.example\r\n"
                        + "Authorization: Bearer \(testAPIToken)\r\n\r\n").utf8)))
        #expect(dupHost.header("Host") == "127.0.0.1:7777, attacker.example")
        #expect(try await server.handleRequest(dupHost).statusCode == .forbidden)

        let dupAuth = try #require(
            HTTPRequest(
                data: Data(
                    ("GET /lume/config HTTP/1.1\r\n"
                        + "Host: 127.0.0.1:7777\r\n"
                        + "Authorization: Bearer wrong\r\n"
                        + "authorization: Bearer \(testAPIToken)\r\n\r\n").utf8)))
        #expect(dupAuth.header("Authorization") == "Bearer wrong, Bearer \(testAPIToken)")
        #expect(try await server.handleRequest(dupAuth).statusCode == .unauthorized)

        let dupType = try #require(
            HTTPRequest(
                data: Data(
                    ("POST /lume/pull/cancel HTTP/1.1\r\n"
                        + "Host: 127.0.0.1:7777\r\n"
                        + "Authorization: Bearer \(testAPIToken)\r\n"
                        + "Content-Type: application/json; charset=utf-8\r\n"
                        + "CONTENT-TYPE: text/plain\r\n\r\n{}").utf8)))
        #expect(dupType.header("Content-Type") == "application/json; charset=utf-8, text/plain")
        #expect(try await server.handleRequest(dupType).statusCode == .unsupportedMediaType)

        let emptyOrigin = try #require(
            HTTPRequest(
                data: Data(
                    ("GET /lume/config HTTP/1.1\r\n"
                        + "Host: 127.0.0.1:7777\r\n"
                        + "Authorization: Bearer \(testAPIToken)\r\n"
                        + "Origin:\r\n\r\n").utf8)))
        #expect(emptyOrigin.header("Origin") == "")
        #expect(try await server.handleRequest(emptyOrigin).statusCode == .forbidden)

        let valid = try #require(
            HTTPRequest(
                data: Data(
                    ("GET /lume/config HTTP/1.1\r\n"
                        + "Host: 127.0.0.1:7777\r\n"
                        + "Authorization: Bearer \(testAPIToken)\r\n\r\n").utf8)))
        #expect(try await server.handleRequest(valid).statusCode == .ok)
    }

    // MARK: - Logs

    @Test("Request and response logs carry no headers, bodies or queries")
    func logsAreRedacted() {
        let request = HTTPRequest(
            method: "POST", path: "/lume/vms/x/run?storage=query-secret",
            headers: testAPIHeaders, body: Data(#"{"password":"body-secret"}"#.utf8))
        #expect(
            Server.logMetadata(for: request)
                == ["method": "POST", "path": "/lume/vms/x/run", "bodyBytes": "26"])
        let stop = HTTPRequest(
            method: "POST", path: "/lume/vms/x/stop?token=stop-secret",
            headers: testAPIHeaders, body: Data(#"{"force":true}"#.utf8))
        #expect(
            Server.logMetadata(for: stop)
                == ["method": "POST", "path": "/lume/vms/x/stop", "bodyBytes": "14"])
        let stopEmbedded = HTTPRequest(
            method: "POST", path: "/lume/vms/x?token=stop-secret/stop",
            headers: testAPIHeaders, body: nil)
        #expect(
            Server.logMetadata(for: stopEmbedded)
                == ["method": "POST", "path": "/lume/vms/x", "bodyBytes": "0"])
        let response = HTTPResponse(
            statusCode: .ok, body: #"{"vncUrl":"vnc://:vnc-secret@127.0.0.1:5901"}"#)
        #expect(Server.logMetadata(for: response) == ["statusCode": "200", "bodyBytes": "45"])
    }

    @Test("The sources log no body, query string, VNC URL or password")
    func sourcesLogNoSecrets() throws {
        let sources = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent().appendingPathComponent("src")
        for file in ["Server/Server.swift", "Server/Handlers.swift", "VNC/VNCService.swift", "VM/VM.swift"] {
            let text = try String(contentsOf: sources.appendingPathComponent(file), encoding: .utf8)
            // Each Logger call, up to the parenthesis that closes it.
            for call in text.components(separatedBy: "Logger.").dropFirst() {
                guard ["debug(", "info(", "warning(", "error("].contains(where: call.hasPrefix)
                else { continue }
                var depth = 0
                var statement = ""
                for character in call {
                    statement.append(character)
                    if character == "(" { depth += 1 }
                    if character == ")" {
                        depth -= 1
                        if depth == 0 { break }
                    }
                }
                for secret in [
                    "\"body\"", "bodyString", "vncInfo", ": url", "externalUrl",
                    "\\(password", ": password", "vncPassword", "request.path", "request.headers",
                ] {
                    #expect(!statement.contains(secret), "\(file): Logger.\(statement)")
                }
            }
        }
    }

    // MARK: - Token file

    @Test("The token is created once, private to the user")
    func tokenFile() throws {
        let home = temporaryHome()
        defer { try? FileManager.default.removeItem(at: home) }
        let file = home.appendingPathComponent(ServerToken.fileName)
        let token = try ServerToken.loadOrCreate(at: file)
        #expect(token.count == 64)
        #expect(token.allSatisfy { $0.isHexDigit })
        #expect(try permissions(file) == 0o600)
        #expect(try ServerToken.loadOrCreate(at: file) == token)
        // Nothing staged is left behind.
        #expect(try FileManager.default.contentsOfDirectory(atPath: home.path) == [ServerToken.fileName])

        let other = temporaryHome()
        defer { try? FileManager.default.removeItem(at: other) }
        #expect(
            try ServerToken.loadOrCreate(at: other.appendingPathComponent(ServerToken.fileName))
                != token)
    }

    @Test("An exposed, empty or symlinked token file is replaced")
    func unusableTokenFileIsReplaced() throws {
        let home = temporaryHome()
        defer { try? FileManager.default.removeItem(at: home) }
        let file = home.appendingPathComponent(ServerToken.fileName)
        let first = try ServerToken.loadOrCreate(at: file)

        try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: file.path)
        let second = try ServerToken.loadOrCreate(at: file)
        #expect(second != first)
        #expect(try permissions(file) == 0o600)

        try Data().write(to: file)
        let third = try ServerToken.loadOrCreate(at: file)
        #expect(third != second && third.count == 64)

        let target = home.appendingPathComponent("planted")
        try Data(testAPIToken.utf8).write(to: target)
        try FileManager.default.removeItem(at: file)
        try FileManager.default.createSymbolicLink(at: file, withDestinationURL: target)
        #expect(try ServerToken.loadOrCreate(at: file) != testAPIToken)
        #expect(try String(contentsOf: target, encoding: .utf8) == testAPIToken)
    }

    @Test("The token file follows LUME_HOME, and clients find it")
    func tokenLocation() throws {
        let home = temporaryHome()
        defer { try? FileManager.default.removeItem(at: home) }
        let moved = home.appendingPathComponent("moved")
        func layout(_ channel: LumeChannel, _ environment: [String: String]) -> LumeLayout {
            LumeLayout.resolve(channel: channel, environment: environment, userHome: home)
        }
        #expect(
            ServerToken.file(layout: layout(.stable, [:])).path == home.path + "/.lume/server.token")
        #expect(
            ServerToken.file(layout: layout(.local, [:])).path
                == home.path + "/.lume-local/server.token")
        let environment = ["LUME_HOME": moved.path]
        for channel in LumeChannel.allCases {
            #expect(
                ServerToken.file(layout: layout(channel, environment)).path
                    == moved.path + "/server.token")
        }

        #expect(ServerToken.forClient(environment: [:], layout: layout(.stable, [:])) == nil)
        let token = try ServerToken.loadOrCreate(at: ServerToken.file(layout: layout(.stable, [:])))
        #expect(ServerToken.forClient(environment: [:], layout: layout(.stable, [:])) == token)
        // A shell's LUME_HOME that the running server does not share.
        #expect(
            ServerToken.forClient(environment: environment, layout: layout(.stable, environment))
                == token)
        #expect(
            ServerToken.forClient(
                environment: ["LUME_API_TOKEN": " given "], layout: layout(.stable, [:])) == "given")
    }

    @Test("lume stop sends the token and JSON to the server")
    func stopRequestCarriesTheToken() throws {
        let request = try VM.serverStopRequest(
            name: "my vm", storage: "home", port: 7778, force: true, timeout: 5,
            token: testAPIToken)
        #expect(request.url?.absoluteString == "http://127.0.0.1:7778/lume/vms/my%20vm/stop")
        #expect(request.httpMethod == "POST")
        #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer \(testAPIToken)")
        #expect(request.value(forHTTPHeaderField: "Content-Type") == "application/json")
        let without = try VM.serverStopRequest(
            name: "vm", storage: nil, port: 7777, force: false, timeout: 5, token: nil)
        #expect(without.value(forHTTPHeaderField: "Authorization") == nil)
    }
}
