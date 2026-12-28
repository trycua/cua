import Foundation
import Testing

@testable import lume

/// Streams bodies for `limits.lume.test` at a steady pace and counts what it
/// sent. Each test uses its own paths, so tests can run at the same time.
private final class StreamingServer: URLProtocol, @unchecked Sendable {
    static let host = "limits.lume.test"
    static let chunk = 256 * 1024

    struct Reply: Sendable {
        var status = 200
        var headers: [String: String] = [:]
        var body = Data()
        /// Zeros sent after the body.
        var padding = 0
        var pause = 0.01
    }

    private static let lock = NSLock()
    nonisolated(unsafe) private static var replies: [String: Reply] = [:]
    nonisolated(unsafe) private static var mostSent: [String: Int] = [:]
    nonisolated(unsafe) private static var running: [String: Int] = [:]
    nonisolated(unsafe) private static var mostRunning: [String: Int] = [:]

    static func serve(_ path: String, _ reply: Reply) { lock.withLock { replies[path] = reply } }
    /// The most bytes one request for `path` was sent; nil when there was none.
    static func sent(_ path: String) -> Int? { lock.withLock { mostSent[path] } }
    /// The most requests below `directory` that were open at once.
    static func concurrency(_ directory: String) -> Int {
        lock.withLock { mostRunning[directory] ?? 0 }
    }

    private let stateLock = NSLock()
    private var ended = false

    override class func canInit(with request: URLRequest) -> Bool { request.url?.host == host }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    private var path: String { request.url!.path }
    private var directory: String { (path as NSString).deletingLastPathComponent }

    private func end() {
        guard stateLock.withLock({ defer { ended = true }; return !ended }) else { return }
        Self.lock.withLock { Self.running[directory, default: 0] -= 1 }
    }
    override func stopLoading() { end() }

    override func startLoading() {
        let reply = Self.lock.withLock {
            Self.mostSent[path] = Self.mostSent[path] ?? 0
            Self.running[directory, default: 0] += 1
            Self.mostRunning[directory] = max(
                Self.mostRunning[directory] ?? 0, Self.running[directory]!)
            return path == "/token"
                ? Reply(body: Data(#"{"token":"t"}"#.utf8)) : Self.replies[path] ?? Reply(status: 404)
        }
        client?.urlProtocol(
            self,
            didReceive: HTTPURLResponse(
                url: request.url!, statusCode: reply.status, httpVersion: "HTTP/1.1",
                headerFields: reply.headers)!,
            cacheStoragePolicy: .notAllowed)
        send(reply.body, padding: reply.padding, sent: 0, pause: reply.pause)
    }

    private func send(_ body: Data, padding: Int, sent: Int, pause: Double) {
        guard !stateLock.withLock({ ended }) else { return }
        let part = sent == 0 ? body : Data(count: min(Self.chunk, padding))
        client?.urlProtocol(self, didLoad: part)
        let total = sent + part.count
        let left = sent == 0 ? padding : padding - part.count
        Self.lock.withLock { Self.mostSent[path] = max(Self.mostSent[path] ?? 0, total) }
        // On the loader's own run loop, where a cancel arrives as well.
        let timer = Timer(timeInterval: pause, repeats: false) { [self] _ in
            guard left > 0 else {
                client?.urlProtocolDidFinishLoading(self)
                end()
                return
            }
            send(body, padding: left, sent: total, pause: pause)
        }
        RunLoop.current.add(timer, forMode: .common)
    }
}

/// What a registry may send before Lume hangs up. A server that ignores the
/// size it stated could otherwise fill the disk or the memory of the host.
struct RegistryLimitTests {
    private static let flood = 64 << 20
    /// Far more than any limit here, far less than the flood.
    private static let tolerated = 32 << 20

    private let image = "img-" + UUID().uuidString.lowercased()
    private let root = FileManager.default.temporaryDirectory
        .appendingPathComponent("lume-limits-\(UUID().uuidString)")

    private func path(_ layer: Layer) -> String { "/v2/org/\(image)/blobs/\(layer.digest)" }

    private func layer(_ type: String, _ body: Data, size: Int? = nil) -> Layer {
        Layer(
            mediaType: type, digest: "sha256:" + body.sha256String(), size: size ?? body.count,
            annotations: nil)
    }

    private func publish(config: Layer?, layers: [Layer], padding: Int = 0) throws {
        let manifest = Manifest(
            layers: layers, config: config, mediaType: "application/vnd.oci.image.manifest.v1+json",
            schemaVersion: 2, annotations: nil)
        // White space after the JSON leaves the manifest valid.
        let body = try JSONEncoder().encode(manifest) + Data(repeating: 0x20, count: padding)
        StreamingServer.serve("/v2/org/\(image)/manifests/latest", .init(body: body))
    }

    /// Pulls the image and returns the error, if any.
    private func pull() async -> (any Error)? {
        defer { try? FileManager.default.removeItem(at: root) }
        let registry = ImageContainerRegistry(
            registry: StreamingServer.host, organization: "org",
            cacheDirectory: root.appendingPathComponent("cache"), cachingEnabled: false)
        registry.urlProtocolClasses = [StreamingServer.self]
        registry.environment = [:]
        registry.retryBaseDelay = 0.001
        do {
            _ = try await registry.pull(
                image: "\(image):latest", name: "vm",
                locationName: root.appendingPathComponent("storage").path)
            return nil
        } catch { return error }
    }

    private func publishOCI(config: Layer) throws {
        try publish(
            config: config,
            layers: [
                layer(OCIMediaType.nvram, Data("nvram".utf8)),
                Layer(
                    mediaType: OCIMediaType.disk, digest: "sha256:" + Data("disk".utf8).sha256String(),
                    size: 4, annotations: [OCIDiskLayout.sizeAnnotation: "4"]),
            ])
    }

    @Test("a layer that is longer than the manifest says is cut off", arguments: [200, 500])
    func endlessLayer(status: Int) async throws {
        let config = layer(OCIMediaType.config, Data("{}".utf8))
        try publishOCI(config: config)
        StreamingServer.serve(
            path(config), .init(status: status, body: Data("{}".utf8), padding: Self.flood))
        #expect(await pull() != nil)
        #expect(try #require(StreamingServer.sent(path(config))) < Self.tolerated)
    }

    @Test("a VM configuration too large to hold in memory is refused before the download")
    func hugeConfig() async throws {
        let config = layer(OCIMediaType.config, Data("{}".utf8), size: 1 << 30)
        try publishOCI(config: config)
        #expect(await pull() is PullError)
        #expect(StreamingServer.sent(path(config)) == nil)
    }

    @Test("an endless manifest is cut off")
    func endlessManifest() async throws {
        let path = "/v2/org/\(image)/manifests/latest"
        StreamingServer.serve(path, .init(body: Data("{".utf8), padding: Self.flood))
        #expect(await pull() != nil)
        #expect(try #require(StreamingServer.sent(path)) < Self.tolerated)
    }

    @Test("a manifest just below the limit is read whole")
    func largeManifest() async throws {
        let config = layer(OCIMediaType.config, Data("{}".utf8))
        try publish(config: config, layers: [config], padding: 4_000_000)
        // It has no disk; being told so means that it was read.
        guard case PullError.incompleteImage? = await pull() else {
            Issue.record("the manifest was not read")
            return
        }
    }

    @Test("a blob above the limit that the registry already has is not uploaded again")
    func existingLargeBlob() async throws {
        let blob = Data("blob".utf8)
        let digest = "sha256:" + blob.sha256String()
        // The reply to HEAD announces the size of the blob, without a body.
        StreamingServer.serve(
            "/v2/org/\(image)/blobs/\(digest)", .init(headers: ["Content-Length": "\(1 << 30)"]))
        let registry = ImageContainerRegistry(
            registry: StreamingServer.host, organization: "org",
            cacheDirectory: root.appendingPathComponent("cache"), cachingEnabled: false)
        defer { try? FileManager.default.removeItem(at: root) }
        registry.urlProtocolClasses = [StreamingServer.self]
        let uploaded = try await registry.uploadBlobFromData(
            repository: "org/\(image)", data: blob, token: "t")
        #expect(uploaded == digest)
        #expect(StreamingServer.sent("/v2/org/\(image)/blobs/uploads") == nil)
    }

    @Test("an archive or a reply of the GCS API that does not end is cut off",
          arguments: [true, false])
    func endlessGCS(archive: Bool) async throws {
        defer { try? FileManager.default.removeItem(at: root) }
        let archivePath = "/archive/\(image)"
        let infoPath = "/v1/images/\(image)/download"
        let info: [String: Any] = [
            "download_url": "https://\(StreamingServer.host)\(archivePath)", "expires_in": 60,
            "size_bytes": 100, "checksum_sha256": Data().sha256String(),
        ]
        StreamingServer.serve(
            infoPath,
            .init(
                body: try JSONSerialization.data(withJSONObject: info),
                padding: archive ? 0 : Self.flood))
        StreamingServer.serve(archivePath, .init(body: Data("x".utf8), padding: Self.flood))
        let registry = try GCSImageRegistry(
            config: GCSConfig(apiUrl: "https://\(StreamingServer.host)", apiKey: "k"),
            urlProtocolClasses: [StreamingServer.self])
        await #expect(throws: (any Error).self) {
            _ = try await registry.pull(
                image: "\(image):latest", name: "vm",
                locationName: root.appendingPathComponent("storage").path)
        }
        let sent = StreamingServer.sent(archive ? archivePath : infoPath)
        #expect(try #require(sent) < Self.tolerated)
    }

    @Test("an older-format image downloads only so many layers at once")
    func layerConcurrency() async throws {
        let parts = (0..<60).map { index in
            layer("application/octet-stream+lz4", Data("part \(index)".utf8))
        }
        // Long enough that all of them would overlap.
        for (index, part) in parts.enumerated() {
            let body = Data("part \(index)".utf8)
            StreamingServer.serve(path(part), .init(body: body, pause: 0.3))
        }
        try publish(config: nil, layers: parts)
        // The parts are not a disk; this is about the downloads before that.
        #expect(await pull() != nil)
        for part in parts { #expect(StreamingServer.sent(path(part)) != nil) }
        #expect(StreamingServer.concurrency("/v2/org/\(image)/blobs") <= 12)
    }
}
