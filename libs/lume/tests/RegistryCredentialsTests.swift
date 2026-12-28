import CryptoKit
import Foundation
import Testing

@testable import lume

private let githubEnvironment = ["GITHUB_USERNAME": "octo", "GITHUB_TOKEN": "gh-secret"]
private let githubBasic = "Basic " + Data("octo:gh-secret".utf8).base64EncodedString()

// MARK: - Fake HTTPS servers

private struct FakeReply: Sendable {
    var status = 200
    var headers: [String: String] = [:]
    var body = Data()
}

/// Answers "METHOD host[:port]/path" requests and records every request.
private final class FakeNetwork: @unchecked Sendable {
    private let lock = NSLock()
    private var replies: [String: FakeReply] = [:]
    private var log: [(key: String, request: URLRequest)] = []

    func set(_ key: String, _ reply: FakeReply) { lock.withLock { replies[key] = reply } }

    func reset() {
        lock.withLock {
            replies = [:]
            log = []
        }
    }

    func answer(_ request: URLRequest) -> FakeReply? {
        let url = request.url!
        let port = url.port.map { ":\($0)" } ?? ""
        let key = "\(request.httpMethod ?? "GET") \(url.host ?? "")\(port)\(url.path)"
        return lock.withLock {
            log.append((key, request))
            return replies[key]
        }
    }

    func requests(_ key: String) -> [URLRequest] {
        lock.withLock { log.filter { $0.key == key }.map(\.request) }
    }

    /// Hosts that saw a request carrying any credential header.
    var hostsWithCredentials: Swift.Set<String> {
        lock.withLock {
            Swift.Set(
                log.filter { entry in
                    CredentialRedirectGuard.credentialHeaders.contains {
                        entry.request.value(forHTTPHeaderField: $0) != nil
                    }
                }.compactMap { $0.request.url?.host })
        }
    }
}

private final class FakeNetworkProtocol: URLProtocol, @unchecked Sendable {
    static let network = FakeNetwork()

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        guard let url = request.url, let reply = Self.network.answer(request) else {
            client?.urlProtocol(self, didFailWithError: URLError(.cannotFindHost))
            return
        }
        let response = HTTPURLResponse(
            url: url, statusCode: reply.status, httpVersion: "HTTP/1.1",
            headerFields: reply.headers)!
        if (300..<400).contains(reply.status), let location = reply.headers["Location"],
            let target = URL(string: location, relativeTo: url)?.absoluteURL
        {
            // Propose the redirect with every header still on it, so only our
            // delegate can remove the credentials.
            var redirect = request
            redirect.url = target
            client?.urlProtocol(self, wasRedirectedTo: redirect, redirectResponse: response)
            client?.urlProtocol(self, didFailWithError: CocoaError(.userCancelled))
            return
        }
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: reply.body)
        client?.urlProtocolDidFinishLoading(self)
    }
}

// MARK: - Which registry may see which credential

struct RegistryCredentialsTests {
    @Test("GitHub environment credentials resolve for ghcr.io",
          arguments: ["ghcr.io", "GHCR.IO", "Ghcr.Io", "ghcr.io:443", "GHCR.io:443"])
    func githubTokenForGHCR(registry: String) {
        let credentials = RegistryCredentials.resolve(
            registry: registry, username: nil, password: nil, environment: githubEnvironment)
        #expect(credentials?.username == "octo")
        #expect(credentials?.password == "gh-secret")
        #expect(credentials?.basicAuthorization == githubBasic)
    }

    @Test("GitHub environment credentials never resolve for another registry",
          arguments: [
              "evil.example.com", "ghcr.io.evil.com", "evil-ghcr.io", "sub.ghcr.io", "ghcr.io.",
              "docker.io", "registry-1.docker.io", "registry.example.com:5000", "localhost:5000",
              "ghcr.io:80", "ghcr.io:8443", "ghcr.io@evil.example.com",
              "ghcr.io:443@evil.example.com", "evil.example.com/ghcr.io",
              "evil.example.com?ghcr.io", "evil.example.com#ghcr.io", "http://ghcr.io",
              "https://ghcr.io", "ghcr.io%2eevil.com", "",
          ])
    func githubTokenElsewhere(registry: String) {
        let environment = githubEnvironment.merging(
            ["GHCR_USERNAME": "octo", "GHCR_TOKEN": "ghcr-secret"]) { first, _ in first }
        #expect(
            RegistryCredentials.resolve(
                registry: registry, username: nil, password: nil, environment: environment)
                == nil)
        // Half of an explicit pair does not unlock the environment either.
        #expect(
            RegistryCredentials.resolve(
                registry: registry, username: "me", password: nil, environment: environment)
                == nil)
    }

    @Test("GHCR_* variables work for ghcr.io and incomplete pairs are ignored")
    func environmentFallbacks() {
        func resolve(_ environment: [String: String]) -> RegistryCredentials? {
            .resolve(registry: "ghcr.io", username: nil, password: nil, environment: environment)
        }
        #expect(resolve(["GHCR_USERNAME": "u", "GHCR_TOKEN": "t"])?.password == "t")
        #expect(resolve(["GITHUB_TOKEN": "t"]) == nil)
        #expect(resolve(["GITHUB_USERNAME": "u", "GITHUB_TOKEN": ""]) == nil)
        #expect(resolve([:]) == nil)
    }

    @Test("explicit credentials win on every registry",
          arguments: ["ghcr.io", "registry.example.com:5000"])
    func explicitCredentials(registry: String) {
        let credentials = RegistryCredentials.resolve(
            registry: registry, username: "me", password: "mine", environment: githubEnvironment)
        #expect(credentials?.username == "me")
        #expect(credentials?.password == "mine")
    }
}

// MARK: - Redirect policy

struct CredentialRedirectTests {
    private func follow(_ target: String, from source: String, original: String) -> URLRequest {
        var request = URLRequest(url: URL(string: target)!)
        for header in CredentialRedirectGuard.credentialHeaders {
            request.setValue("secret", forHTTPHeaderField: header)
        }
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        return CredentialRedirectGuard.redirected(
            request, from: URL(string: source), originalURL: URL(string: original))
    }

    @Test("same-origin redirects keep credentials",
          arguments: ["https://ghcr.io/b", "https://GHCR.IO/b", "https://ghcr.io:443/b"])
    func sameOrigin(target: String) {
        let request = follow(target, from: "https://ghcr.io/a", original: "https://ghcr.io/a")
        #expect(request.value(forHTTPHeaderField: "Authorization") == "secret")
        #expect(request.value(forHTTPHeaderField: "X-API-Key") == "secret")
    }

    @Test("a change of host, scheme or port drops every credential header",
          arguments: [
              "https://evil.example.com/b", "https://ghcr.io.evil.com/b", "https://sub.ghcr.io/b",
              "http://ghcr.io/b", "http://ghcr.io:443/b", "https://ghcr.io:8443/b",
          ])
    func crossOrigin(target: String) {
        let request = follow(target, from: "https://ghcr.io/a", original: "https://ghcr.io/a")
        for header in CredentialRedirectGuard.credentialHeaders {
            #expect(request.value(forHTTPHeaderField: header) == nil)
        }
        #expect(request.value(forHTTPHeaderField: "Accept") == "application/json")
        #expect(request.url?.absoluteString == target)
    }

    @Test("a chain that left the origin does not get credentials back")
    func chains() {
        let back = follow(
            "https://ghcr.io/b", from: "https://evil.example.com/a", original: "https://ghcr.io/a")
        #expect(back.value(forHTTPHeaderField: "Authorization") == nil)
        let onward = follow(
            "https://evil.example.com/b", from: "https://evil.example.com/a",
            original: "https://ghcr.io/a")
        #expect(onward.value(forHTTPHeaderField: "Authorization") == nil)
    }
}

// MARK: - Requests as they leave the client

@Suite(.serialized)
final class RegistryRequestCredentialTests {
    private let network = FakeNetworkProtocol.network
    private let directory = FileManager.default.temporaryDirectory
        .appendingPathComponent("lume-credentials-\(UUID().uuidString)")
    private let emptyManifest = Data(
        #"{"layers":[],"mediaType":"application/vnd.oci.image.manifest.v1+json","schemaVersion":2}"#
            .utf8)

    init() throws {
        network.reset()
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    }

    deinit { try? FileManager.default.removeItem(at: directory) }

    private func client(
        _ registry: String, username: String? = nil, password: String? = nil
    ) -> ImageContainerRegistry {
        let client = ImageContainerRegistry(
            registry: registry, organization: "org", cacheDirectory: directory,
            cachingEnabled: false, username: username, password: password)
        client.urlProtocolClasses = [FakeNetworkProtocol.self]
        client.environment = githubEnvironment
        client.retryBaseDelay = 0.01
        return client
    }

    private func authorization(_ key: String) throws -> String? {
        let requests = network.requests(key)
        #expect(!requests.isEmpty)
        return requests.last?.value(forHTTPHeaderField: "Authorization")
    }

    private let tokenReply = FakeReply(body: Data(#"{"token":"registry-token"}"#.utf8))

    @Test("the token request sends the GitHub token to ghcr.io",
          arguments: ["ghcr.io", "ghcr.io:443"])
    func tokenRequestToGHCR(registry: String) async throws {
        network.set("GET \(registry)/token", tokenReply)
        let token = try await client(registry).getToken(repository: "org/img")
        #expect(token == "registry-token")
        #expect(try authorization("GET \(registry)/token") == githubBasic)
    }

    @Test("the token request to any other registry is anonymous",
          arguments: [
              "evil.example.com", "ghcr.io.evil.com", "docker.io", "registry.example.com:5000",
          ])
    func tokenRequestElsewhere(registry: String) async throws {
        network.set("GET \(registry)/token", tokenReply)
        let token = try await client(registry).getToken(repository: "org/img")
        #expect(token == "registry-token")
        #expect(try authorization("GET \(registry)/token") == nil)
        #expect(network.hostsWithCredentials.isEmpty)
    }

    @Test("explicit credentials reach the registry they were given for")
    func explicitCredentials() async throws {
        network.set("GET registry.example.com/token", tokenReply)
        _ = try await client("registry.example.com", username: "me", password: "mine")
            .getToken(repository: "org/img")
        #expect(
            try authorization("GET registry.example.com/token")
                == "Basic " + Data("me:mine".utf8).base64EncodedString())
    }

    @Test("a push to another registry without credentials stops before any request",
          arguments: [true, false])
    func pushElsewhere(legacy: Bool) async throws {
        await #expect(throws: PushError.self) {
            try await client("evil.example.com").push(
                vmDirPath: directory.path, imageName: "img", tags: ["latest"], chunkSizeMb: 1,
                verbose: false, dryRun: false, reassemble: false, singleLayer: false,
                legacy: legacy)
        }
        #expect(network.requests("GET evil.example.com/token").isEmpty)
    }

    @Test("a redirected token request does not forward the GitHub token")
    func tokenRedirect() async throws {
        network.set(
            "GET ghcr.io/token",
            FakeReply(status: 302, headers: ["Location": "https://evil.example.com/token"]))
        network.set("GET evil.example.com/token", tokenReply)
        _ = try await client("ghcr.io").getToken(repository: "org/img")
        #expect(try authorization("GET evil.example.com/token") == nil)
        #expect(network.hostsWithCredentials == ["ghcr.io"])
    }

    @Test("a forced pull that fails keeps the VM it would have replaced")
    func failedForcedPullKeepsVM() async throws {
        let storage = directory.appendingPathComponent("storage")
        let vm = VMDirectory(Path(storage.appendingPathComponent("vm").path))
        try FileManager.default.createDirectory(at: vm.dir.url, withIntermediateDirectories: true)
        try Data("precious".utf8).write(to: vm.diskPath.url)
        network.set("GET ghcr.io/token", tokenReply)
        network.set("GET ghcr.io/v2/org/img/manifests/latest", FakeReply(status: 500))

        await #expect(throws: PullError.self) {
            _ = try await client("ghcr.io").pull(
                image: "img:latest", name: "vm", locationName: storage.path, force: true)
        }
        await #expect(throws: VMError.self) {
            _ = try await client("ghcr.io").pull(
                image: "img:latest", name: "vm", locationName: storage.path, force: false)
        }
        #expect(try String(contentsOf: vm.diskPath.url, encoding: .utf8) == "precious")
    }

    @Test("a digest that would leave the image cache is refused",
          arguments: ["../../../../victim", "sha256:../../../victim", "sha256:abc"])
    func traversalDigest(digest: String) async throws {
        let layer = #"{"mediaType":"x","size":1,"digest":"\#(digest)"}"#
        let manifest = { (layers: String) in
            Data(#"{"schemaVersion":2,"mediaType":"m","layers":[\#(layers)]}"#.utf8)
        }
        let withLayer = manifest(layer)
        let valid = "sha256:" + withLayer.sha256String()
        for (header, body) in [(digest, manifest("")), (valid, withLayer)] {
            network.set(
                "GET ghcr.io/v2/org/img/manifests/latest",
                FakeReply(headers: ["Docker-Content-Digest": header], body: body))
            do {
                _ = try await client("ghcr.io").fetchManifest(
                    repository: "org/img", tag: "latest", token: "t")
                Issue.record("accepted \(digest)")
            } catch PullError.invalidDigest(let refused) {
                #expect(refused == digest)
            }
        }
    }

    @Test("a manifest that is not the one a digest names is refused")
    func manifestDigestMismatch() async throws {
        let real = "sha256:" + emptyManifest.sha256String()
        let other = "sha256:" + String(repeating: "a", count: 64)
        let otherSHA512 = "sha512:" + String(repeating: "a", count: 128)
        // The reference asked for, the digest the registry claims, and the one refused.
        let cases: [(reference: String, claimed: String?, refused: String)] = [
            ("latest", other, other), ("latest", otherSHA512, otherSHA512),
            (other, nil, other), (other, other, other), (other, real, other), (real, other, other),
        ]
        for (reference, claimed, refused) in cases {
            network.set(
                "GET ghcr.io/v2/org/img/manifests/\(reference)",
                FakeReply(
                    headers: claimed.map { ["Docker-Content-Digest": $0] } ?? [:],
                    body: emptyManifest))
            do {
                _ = try await client("ghcr.io").fetchManifest(
                    repository: "org/img", tag: reference, token: "t")
                Issue.record("accepted \(reference) claimed as \(claimed ?? "nothing")")
            } catch PullError.manifestVerificationFailed(let expected, _) {
                #expect(expected == refused)
            }
        }
    }

    @Test("the manifest digest is computed, also when the registry states none or a sha512 one")
    func manifestDigestIsComputed() async throws {
        let real = "sha256:" + emptyManifest.sha256String()
        let sha512 =
            "sha512:" + SHA512.hash(data: emptyManifest).map { String(format: "%02x", $0) }.joined()
        for reference in ["latest", real] {
            for claimed in [nil, real, sha512] {
                network.set(
                    "GET ghcr.io/v2/org/img/manifests/\(reference)",
                    FakeReply(
                        headers: claimed.map { ["Docker-Content-Digest": $0] } ?? [:],
                        body: emptyManifest))
                let (_, digest) = try await client("ghcr.io").fetchManifest(
                    repository: "org/img", tag: reference, token: "t")
                #expect(digest == real)
            }
        }
    }

    @Test("a manifest request carries the registry token, also over a same-origin redirect")
    func manifestSameOriginRedirect() async throws {
        let manifestDigest = "sha256:" + emptyManifest.sha256String()
        network.set(
            "GET ghcr.io/v2/org/img/manifests/latest",
            FakeReply(status: 307, headers: ["Location": "/v2/org/img/manifests/moved"]))
        network.set(
            "GET ghcr.io/v2/org/img/manifests/moved",
            FakeReply(headers: ["Docker-Content-Digest": manifestDigest], body: emptyManifest))
        let (_, digest) = try await client("ghcr.io").fetchManifest(
            repository: "org/img", tag: "latest", token: "registry-token")
        #expect(digest == manifestDigest)
        #expect(
            try authorization("GET ghcr.io/v2/org/img/manifests/latest") == "Bearer registry-token")
        #expect(
            try authorization("GET ghcr.io/v2/org/img/manifests/moved") == "Bearer registry-token")
    }

    @Test("a layer redirected to blob storage downloads without the registry token")
    func layerRedirect() async throws {
        let blob = Data("layer".utf8)
        let digest = "sha256:" + blob.sha256String()
        network.set(
            "GET ghcr.io/v2/org/img/blobs/\(digest)",
            FakeReply(
                status: 307, headers: ["Location": "https://storage.example.com/blob?sig=1"]))
        network.set("GET storage.example.com/blob", FakeReply(body: blob))
        let target = directory.appendingPathComponent("layer")
        try await client("ghcr.io").downloadLayer(
            repository: "org/img", digest: digest, size: blob.count,
            mediaType: "application/octet-stream", token: "registry-token", to: target,
            maxRetries: 1, progress: ProgressTracker())
        #expect(try Data(contentsOf: target) == blob)
        #expect(
            try authorization("GET ghcr.io/v2/org/img/blobs/\(digest)") == "Bearer registry-token")
        #expect(try authorization("GET storage.example.com/blob") == nil)
        #expect(network.hostsWithCredentials == ["ghcr.io"])
    }

    @Test("an upload carries the registry token only when it stays on the registry",
          arguments: [
              ("/upload/1", "ghcr.io", true),
              ("https://ghcr.io:443/upload/1", "ghcr.io:443", true),
              ("https://storage.example.com/upload/1", "storage.example.com", false),
              ("http://ghcr.io/upload/1", "ghcr.io", false),
          ], [true, false])
    func uploadLocation(
        location: (url: String, host: String, trusted: Bool), fromFile: Bool
    ) async throws {
        let blob = Data("blob".utf8)
        let digest = "sha256:" + blob.sha256String()
        network.set("HEAD ghcr.io/v2/org/img/blobs/\(digest)", FakeReply(status: 404))
        network.set(
            "POST ghcr.io/v2/org/img/blobs/uploads",
            FakeReply(status: 202, headers: ["Location": location.url]))
        network.set("PUT \(location.host)/upload/1", FakeReply(status: 201))
        try await upload(blob, digest: digest, fromFile: fromFile)
        #expect(
            try authorization("POST ghcr.io/v2/org/img/blobs/uploads") == "Bearer registry-token")
        #expect(
            try authorization("PUT \(location.host)/upload/1")
                == (location.trusted ? "Bearer registry-token" : nil))
    }

    @Test("a redirected upload does not forward the registry token", arguments: [true, false])
    func uploadRedirect(fromFile: Bool) async throws {
        let blob = Data("blob".utf8)
        let digest = "sha256:" + blob.sha256String()
        network.set("HEAD ghcr.io/v2/org/img/blobs/\(digest)", FakeReply(status: 404))
        network.set(
            "POST ghcr.io/v2/org/img/blobs/uploads",
            FakeReply(status: 202, headers: ["Location": "/upload/1"]))
        network.set(
            "PUT ghcr.io/upload/1",
            FakeReply(status: 307, headers: ["Location": "https://evil.example.com/upload/1"]))
        network.set("PUT evil.example.com/upload/1", FakeReply(status: 201))
        try await upload(blob, digest: digest, fromFile: fromFile)
        #expect(try authorization("PUT ghcr.io/upload/1") == "Bearer registry-token")
        #expect(try authorization("PUT evil.example.com/upload/1") == nil)
        #expect(network.hostsWithCredentials == ["ghcr.io"])
    }

    private func upload(_ blob: Data, digest: String, fromFile: Bool) async throws {
        if fromFile {
            let file = directory.appendingPathComponent("blob")
            try blob.write(to: file)
            _ = try await client("ghcr.io").uploadBlobFromPath(
                repository: "org/img", path: file, digest: digest, token: "registry-token")
        } else {
            _ = try await client("ghcr.io").uploadBlobFromData(
                repository: "org/img", data: blob, token: "registry-token")
        }
    }

    @Test("the GCS API key does not follow a redirect to another host")
    func gcsRedirect() async throws {
        network.set(
            "GET api.example.com/v1/images",
            FakeReply(status: 307, headers: ["Location": "https://evil.example.com/v1/images"]))
        network.set(
            "GET evil.example.com/v1/images", FakeReply(body: Data(#"{"images":[]}"#.utf8)))
        let registry = try GCSImageRegistry(
            config: GCSConfig(apiUrl: "https://api.example.com", apiKey: "gcs-secret"),
            urlProtocolClasses: [FakeNetworkProtocol.self])
        #expect(try await registry.getImages().isEmpty)
        #expect(
            network.requests("GET api.example.com/v1/images").first?
                .value(forHTTPHeaderField: "X-API-Key") == "gcs-secret")
        #expect(network.requests("GET evil.example.com/v1/images").count == 1)
        #expect(network.hostsWithCredentials == ["api.example.com"])
    }
}
