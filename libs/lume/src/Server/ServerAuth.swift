import Darwin
import Foundation
import Security

/// The bearer token every request to `lume serve` must carry.
///
/// The server creates it on first start in `server.token`, readable by this
/// user only, and clients read it from there. It lives next to the
/// release-channel file: in `$LUME_HOME` when that is set, else in `~/.lume`
/// (`~/.lume-local` for `lume-local`).
enum ServerToken {
    static let fileName = "server.token"
    /// Overrides the token file for clients that cannot read it, such as a
    /// container. The server itself always uses the file.
    static let environmentVariable = "LUME_API_TOKEN"

    enum TokenError: Error, LocalizedError {
        case randomSourceFailed(OSStatus)
        case io(path: String, code: Int32)

        var errorDescription: String? {
            switch self {
            case .randomSourceFailed(let status):
                return "Could not generate the API token (status \(status))"
            case .io(let path, let code):
                return "Could not store the API token at \(path): \(String(cString: strerror(code)))"
            }
        }
    }

    static func file(layout: LumeLayout = .current) -> URL {
        layout.releaseChannelFile.deletingLastPathComponent().appendingPathComponent(fileName)
    }

    /// The token stored at `file`, created when there is none. A file that
    /// another user could read or replace, or that holds no usable token, is
    /// replaced with a new one.
    static func loadOrCreate(at file: URL) throws -> String {
        if let token = read(file, ownerOnly: true) { return token }

        try FileManager.default.createDirectory(
            at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
        let token = try generate()
        // Written aside and moved into place, so a reader never sees part of it.
        let staged = file.path + "." + UUID().uuidString
        let descriptor = open(staged, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard descriptor >= 0 else { throw TokenError.io(path: file.path, code: errno) }
        defer { unlink(staged) }
        let bytes = Array((token + "\n").utf8)
        let written = write(descriptor, bytes, bytes.count)
        let writeError = errno
        close(descriptor)
        guard written == bytes.count else {
            throw TokenError.io(path: file.path, code: writeError)
        }

        // link() refuses an existing file: of two servers starting together,
        // the second takes the first one's token.
        if link(staged, file.path) == 0 { return token }
        guard errno == EEXIST else { throw TokenError.io(path: file.path, code: errno) }
        if let other = read(file, ownerOnly: true) { return other }
        guard rename(staged, file.path) == 0 else {
            throw TokenError.io(path: file.path, code: errno)
        }
        return token
    }

    /// The token a client of this Lume's server sends: `LUME_API_TOKEN`, else
    /// the token file, else the default home's one (a shell may set
    /// `LUME_HOME` when the server that is running did not).
    static func forClient(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        layout: LumeLayout = .current
    ) -> String? {
        if let token = environment[environmentVariable]?
            .trimmingCharacters(in: .whitespacesAndNewlines), !token.isEmpty
        {
            return token
        }
        return read(file(layout: layout), ownerOnly: false)
            ?? read(layout.homeDir.appendingPathComponent(fileName), ownerOnly: false)
    }

    private static func generate() throws -> String {
        var bytes = [UInt8](repeating: 0, count: 32)
        let status = SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes)
        guard status == errSecSuccess else { throw TokenError.randomSourceFailed(status) }
        return bytes.map { String(format: "%02x", $0) }.joined()
    }

    private static func read(_ file: URL, ownerOnly: Bool) -> String? {
        let descriptor = open(file.path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        guard descriptor >= 0 else { return nil }
        defer { close(descriptor) }
        var info = stat()
        guard fstat(descriptor, &info) == 0, info.st_mode & S_IFMT == S_IFREG else { return nil }
        if ownerOnly {
            guard info.st_uid == geteuid(), info.st_mode & 0o077 == 0 else { return nil }
        }
        var buffer = [UInt8](repeating: 0, count: 256)
        let count = Darwin.read(descriptor, &buffer, buffer.count)
        guard count > 0 else { return nil }
        let token = String(decoding: buffer[..<count], as: UTF8.self)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        guard token.count == 64, token.allSatisfy(\.isHexDigit) else { return nil }
        return token
    }
}

/// Decides whether a request may reach a route. The server listens on
/// loopback, but any web page open in a browser on this Mac can send requests
/// there, so loopback alone authenticates nobody.
struct RequestGuard: Sendable {
    let token: String

    /// The refusal for `request`, or nil when it may proceed.
    func rejection(for request: HTTPRequest) -> HTTPResponse? {
        // A name that resolves to 127.0.0.1 (DNS rebinding) is not loopback.
        guard let host = request.header("Host"), Self.isLoopbackHost(host) else {
            return Self.refuse(.forbidden, "The Host header must name localhost, 127.0.0.1 or [::1]")
        }
        // Browsers add Origin to cross-origin requests; no Lume client does.
        guard request.header("Origin") == nil else {
            return Self.refuse(.forbidden, "Requests from web pages are refused")
        }
        guard let sent = Self.bearerToken(request.header("Authorization")),
            Self.constantTimeEquals(sent, token)
        else {
            return Self.refuse(
                .unauthorized,
                "Missing or wrong API token. Send 'Authorization: Bearer <token>' with the token "
                    + "from \(ServerToken.fileName) in the Lume home (~/.lume by default)",
                headers: ["WWW-Authenticate": "Bearer"])
        }
        if ["POST", "PUT", "PATCH"].contains(request.method.uppercased()) {
            let contentType = request.header("Content-Type")
            let hasBody = !(request.body ?? Data()).isEmpty
            if hasBody || contentType != nil, !Self.isJSON(contentType) {
                return Self.refuse(
                    .unsupportedMediaType, "The Content-Type must be application/json")
            }
        }
        return nil
    }

    static func isLoopbackHost(_ value: String) -> Bool {
        let host = value.lowercased()
        for name in ["localhost", "127.0.0.1", "[::1]"] where host.hasPrefix(name) {
            let rest = host.dropFirst(name.count)
            if rest.isEmpty { return true }
            guard rest.first == ":" else { return false }
            let port = rest.dropFirst()
            return port.allSatisfy { $0.isASCII && $0.isNumber } && UInt16(port) != nil
        }
        return false
    }

    static func constantTimeEquals(_ a: String, _ b: String) -> Bool {
        let a = Array(a.utf8)
        let b = Array(b.utf8)
        guard a.count == b.count, !b.isEmpty else { return false }
        var difference: UInt8 = 0
        for index in b.indices { difference |= a[index] ^ b[index] }
        return difference == 0
    }

    private static func bearerToken(_ header: String?) -> String? {
        guard let parts = header?.split(separator: " ", maxSplits: 1), parts.count == 2,
            parts[0].lowercased() == "bearer"
        else { return nil }
        return parts[1].trimmingCharacters(in: .whitespaces)
    }

    private static func isJSON(_ contentType: String?) -> Bool {
        guard let contentType, !contentType.contains(",") else { return false }
        let mediaType = contentType.split(separator: ";", omittingEmptySubsequences: false).first
        return mediaType?.trimmingCharacters(in: .whitespaces).lowercased() == "application/json"
    }

    private static func refuse(
        _ status: HTTPResponse.StatusCode, _ message: String, headers: [String: String] = [:]
    ) -> HTTPResponse {
        HTTPResponse(
            statusCode: status,
            headers: headers.merging(["Content-Type": "application/json"]) { a, _ in a },
            body: try? JSONEncoder().encode(APIError(message: message)))
    }
}
