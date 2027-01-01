import CryptoKit
import Foundation
import Testing

@testable import lume

// MARK: - Fixtures

/// Serves `integrity.lume.test`. Each test uses its own image names, so tests
/// can run at the same time.
private final class ImageServer: URLProtocol, @unchecked Sendable {
    static let host = "integrity.lume.test"
    private static let lock = NSLock()
    nonisolated(unsafe) private static var replies: [String: (headers: [String: String], body: Data)] = [:]
    nonisolated(unsafe) private static var counts: [String: Int] = [:]

    static func serve(_ path: String, _ body: Data, headers: [String: String] = [:]) {
        lock.withLock { replies[path] = (headers, body) }
    }
    static func body(_ path: String) -> Data? { lock.withLock { replies[path]?.body } }
    /// Changes only the digest the registry claims for what it serves at `path`.
    static func claimDigest(_ digest: String?, of path: String) {
        lock.withLock { replies[path]?.headers["Docker-Content-Digest"] = digest }
    }
    static func remove(_ path: String) { _ = lock.withLock { replies.removeValue(forKey: path) } }
    static func requestCount(_ path: String) -> Int { lock.withLock { counts[path] ?? 0 } }

    override class func canInit(with request: URLRequest) -> Bool { request.url?.host == host }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        let url = request.url!
        let reply = Self.lock.withLock {
            Self.counts[url.path, default: 0] += 1
            return url.path == "/token" ? ([:], Data(#"{"token":"t"}"#.utf8)) : Self.replies[url.path]
        }
        // Slow enough that pulls started together overlap.
        usleep(20_000)
        client?.urlProtocol(
            self,
            didReceive: HTTPURLResponse(
                url: url, statusCode: reply == nil ? 404 : 200, httpVersion: "HTTP/1.1",
                headerFields: reply?.headers)!,
            cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: reply?.body ?? Data())
        client?.urlProtocolDidFinishLoading(self)
    }
}

private func digest(_ data: Data) -> String { "sha256:" + data.sha256String() }

private func run(_ tool: String, _ arguments: [String], in directory: URL? = nil) throws {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: tool)
    process.arguments = arguments
    process.currentDirectoryURL = directory
    try process.run()
    process.waitUntilExit()
    #expect(process.terminationStatus == 0)
}

/// A scratch directory with an image cache, a storage location and one working VM.
private final class Workspace: Sendable {
    let root: URL
    let image = "img-" + UUID().uuidString.lowercased()
    var cache: URL { root.appendingPathComponent("cache") }
    var storage: URL { root.appendingPathComponent("storage") }
    var vm: VMDirectory { VMDirectory(Path(storage.appendingPathComponent("vm").path)) }

    init() throws {
        root = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-pull-integrity-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: vm.dir.url, withIntermediateDirectories: true)
        try Data("working".utf8).write(to: vm.diskPath.url)
    }
    deinit { try? FileManager.default.removeItem(at: root) }

    func registry(caching: Bool = true) -> ImageContainerRegistry {
        let registry = ImageContainerRegistry(
            registry: ImageServer.host, organization: "org", cacheDirectory: cache,
            cachingEnabled: caching)
        registry.urlProtocolClasses = [ImageServer.self]
        registry.environment = [:]
        registry.retryBaseDelay = 0.001
        return registry
    }

    @discardableResult
    func pull(tag: String = "latest", name: String = "vm", caching: Bool = true) async throws
        -> VMDirectory
    {
        try await registry(caching: caching).pull(
            image: "\(image):\(tag)", name: name, locationName: storage.path, force: true)
    }

    /// The VM from before the pull still works and nothing was left next to it.
    func requireOldVM() throws {
        #expect(try Data(contentsOf: vm.diskPath.url) == Data("working".utf8))
        let names = try FileManager.default.contentsOfDirectory(atPath: storage.path)
        #expect(names.filter { $0.hasPrefix(VMStorage.stagingPrefix) } == [])
    }

    func requireNewVM(_ name: String = "vm", disk: Data) throws {
        let vm = VMDirectory(Path(storage.appendingPathComponent(name).path))
        #expect(vm.initialized())
        let matches = try Data(contentsOf: vm.diskPath.url) == disk
        #expect(matches, "the disk differs from the one that was pushed")
    }

    /// Publishes `layers` and returns the name of the image's cache entry.
    @discardableResult
    func publish(
        tag: String = "latest", config: Layer?, layers: [(Layer, Data)],
        annotations: [String: String] = [:]
    ) throws -> String {
        for (layer, body) in layers {
            ImageServer.serve("/v2/org/\(image)/blobs/\(layer.digest)", body)
        }
        let manifest = try JSONEncoder().encode(
            Manifest(
                layers: layers.map(\.0).filter { $0.mediaType != OCIMediaType.config },
                config: config, mediaType: "application/vnd.oci.image.manifest.v1+json",
                schemaVersion: 2, annotations: annotations.merging(["test.tag": tag]) { $1 }))
        ImageServer.serve(
            "/v2/org/\(image)/manifests/\(tag)", manifest,
            headers: ["Docker-Content-Digest": digest(manifest)])
        return digest(manifest).replacingOccurrences(of: ":", with: "_")
    }

    /// Changes one byte in the first cached layer of this type, as a disk error
    /// would, and returns its file and digest.
    func damageCachedLayer(_ mediaType: String) throws -> (file: URL, digest: String) {
        let body = try #require(ImageServer.body("/v2/org/\(image)/manifests/latest"))
        let manifest = try JSONDecoder().decode(Manifest.self, from: body)
        let layers = manifest.layers + [manifest.config].compactMap { $0 }
        let layer = try #require(layers.first { $0.mediaType == mediaType })
        let file = registry().getCachedLayerPath(
            manifestId: digest(body).replacingOccurrences(of: ":", with: "_"), digest: layer.digest)
        var bytes = try Data(contentsOf: file)
        #expect("sha256:" + bytes.sha256String() == layer.digest)
        bytes[bytes.count - 1] ^= 1
        try bytes.write(to: file)
        return (file, layer.digest)
    }

    func entry(_ manifestId: String) -> URL { cache.appendingPathComponent("org/\(manifestId)") }

    func gzip(_ data: Data) throws -> Data {
        let file = root.appendingPathComponent(UUID().uuidString)
        try data.write(to: file)
        try run("/usr/bin/gzip", ["-n", file.path])
        return try Data(contentsOf: file.appendingPathExtension("gz"))
    }
}

private func layer(_ type: String, _ body: Data, _ annotations: [String: String]? = nil) -> (Layer, Data) {
    (Layer(mediaType: type, digest: digest(body), size: body.count, annotations: annotations), body)
}

private let nvram = Data("nvram".utf8)

/// Network modes a publisher can put in an image. None may reach the VM.
private let imageNetworkModes = ["bridged", "bridged:en0", "gateway:/tmp/host.sock", "nat"]

// MARK: - Current image format

struct OCIPullIntegrityTests {
    private static let parts = [
        Data(repeating: 7, count: 700), Data(count: 512), Data(repeating: 9, count: 300),
    ]
    private static let disk = parts.reduce(Data(), +)

    enum Defect: CaseIterable, Sendable {
        case none, formerNvramName, noSizeLabels
        case noConfig, unreadableConfig, noNvram, emptyNvram, missingPart, missingUnlabelledPart
        case shortPart, shortUnlabelledPart, noLabelsAtAll

        var isComplete: Bool { [.none, .formerNvramName, .noSizeLabels].contains(self) }
    }

    private func publish(
        _ defect: Defect, annotations: [String: String] = [:], in workspace: Workspace
    ) throws {
        let config = layer(
            OCIMediaType.config,
            defect == .unreadableConfig
                ? Data("{}".utf8)
                : Data(#"{"os":"macOS","hardwareModel":"aA==","machineIdentifier":"aQ=="}"#.utf8))
        var layers = [config]
        if defect != .noNvram {
            layers.append(
                layer(
                    defect == .formerNvramName ? OCIMediaType.formerNvram : OCIMediaType.nvram,
                    defect == .emptyNvram ? Data() : nvram))
        }
        let unlabelled: [Defect] = [
            .noSizeLabels, .missingUnlabelledPart, .shortUnlabelledPart, .noLabelsAtAll,
        ]
        var offset = 0
        for (index, part) in Self.parts.enumerated() {
            defer { offset += part.count }
            if index == 1, defect == .missingPart || defect == .missingUnlabelledPart { continue }
            let isShort = index == 2 && (defect == .shortPart || defect == .shortUnlabelledPart)
            var labels = [
                OCIAnnotation.partNumber: "\(index)", OCIAnnotation.partOffset: "\(offset)",
                OCIDiskLayout.sizeAnnotation: "\(part.count)",
            ]
            if unlabelled.contains(defect) { labels[OCIDiskLayout.sizeAnnotation] = nil }
            if defect == .noLabelsAtAll { labels = [:] }
            layers.append(
                layer(
                    OCIMediaType.disk, try workspace.gzip(isShort ? part.dropLast() : part), labels))
        }
        try workspace.publish(
            config: defect == .noConfig ? nil : config.0, layers: layers,
            annotations: annotations.merging(
                [OCIDiskLayout.totalSizeAnnotation: "\(Self.disk.count)"]) { $1 })
    }

    @Test("the image does not choose the VM's network",
          arguments: imageNetworkModes + ["nonsense"], [true, false])
    func networkMode(mode: String, caching: Bool) async throws {
        let workspace = try Workspace()
        try publish(.none, annotations: ["org.trycua.lume.network-mode": mode], in: workspace)
        for _ in 0..<2 {
            try await workspace.pull(caching: caching)
            #expect(try workspace.vm.loadConfig().networkMode == .nat)
        }
    }

    @Test("a manifest that does not match its digest replaces no VM")
    func manifestMismatch() async throws {
        let workspace = try Workspace()
        try publish(.none, in: workspace)
        ImageServer.claimDigest(
            "sha256:" + String(repeating: "a", count: 64),
            of: "/v2/org/\(workspace.image)/manifests/latest")
        await #expect(throws: PullError.self) { try await workspace.pull() }
        try workspace.requireOldVM()
    }

    @Test("the pulled VM records the digest of the manifest, also when the registry states none")
    func recordedDigest() async throws {
        let workspace = try Workspace()
        try publish(.none, in: workspace)
        let path = "/v2/org/\(workspace.image)/manifests/latest"
        let expected = digest(try #require(ImageServer.body(path)))
        ImageServer.claimDigest(nil, of: path)
        try await workspace.pull()
        let recorded = try String(
            contentsOf: workspace.vm.dir.url.appendingPathComponent(".manifest-digest"),
            encoding: .utf8)
        #expect(recorded == expected)
    }

    @Test("only a complete image replaces a VM", arguments: Defect.allCases, [true, false])
    func forcedPull(defect: Defect, caching: Bool) async throws {
        let workspace = try Workspace()
        try publish(defect, in: workspace)
        // Twice: what the first pull left in the cache must not change the result.
        for _ in 0..<2 {
            if defect.isComplete {
                try await workspace.pull(caching: caching)
                try workspace.requireNewVM(disk: Self.disk)
            } else {
                await #expect(throws: PullError.self) { try await workspace.pull(caching: caching) }
                try workspace.requireOldVM()
            }
        }
    }

    @Test("a cached image is installed without downloading its layers again")
    func cachedPull() async throws {
        let workspace = try Workspace()
        try publish(.none, in: workspace)
        try await workspace.pull()
        for part in Self.parts {
            ImageServer.remove("/v2/org/\(workspace.image)/blobs/\(digest(try workspace.gzip(part)))")
        }
        try await workspace.pull(name: "second")
        try workspace.requireNewVM("second", disk: Self.disk)
    }

    @Test(
        "a cached layer that was damaged is downloaded again",
        arguments: [OCIMediaType.config, OCIMediaType.nvram, OCIMediaType.disk])
    func damagedCachedLayer(mediaType: String) async throws {
        let workspace = try Workspace()
        try publish(.none, in: workspace)
        try await workspace.pull()
        let damaged = try workspace.damageCachedLayer(mediaType)
        try await workspace.pull()
        try workspace.requireNewVM(disk: Self.disk)
        #expect(try Data(contentsOf: workspace.vm.nvramPath.url) == nvram)
        // The cache is repaired too.
        #expect("sha256:" + (try sha256OfFile(at: damaged.file)) == damaged.digest)
    }

    @Test("a single disk layer is unpacked and its size is checked", arguments: [true, false])
    func singleLayer(complete: Bool) async throws {
        let workspace = try Workspace()
        let config = layer(
            OCIMediaType.config,
            Data(#"{"os":"macOS","hardwareModel":"aA==","machineIdentifier":"aQ=="}"#.utf8))
        try workspace.publish(
            config: config.0,
            layers: [
                config, layer(OCIMediaType.nvram, nvram),
                layer(OCIMediaType.disk, try workspace.gzip(Self.disk)),
            ],
            annotations: [
                OCIDiskLayout.vmDiskSizeAnnotation: "\(Self.disk.count + (complete ? 0 : 1))"
            ])
        if complete {
            try await workspace.pull()
            try workspace.requireNewVM(disk: Self.disk)
        } else {
            await #expect(throws: PullError.self) { try await workspace.pull() }
            try workspace.requireOldVM()
        }
    }
}

// MARK: - Older image format

struct LegacyPullIntegrityTests {
    enum Defect: CaseIterable, Sendable {
        case none, noConfig, unreadableConfig, noNvram, shortPart, wrongLabel, noDisk
    }

    private static let block = 4 * 1024 * 1024
    /// Ends in a block of zeros, which assembly leaves as a hole.
    private static let parts = [Data(repeating: 5, count: 1000), Data(count: block)]
    private static let disk = parts.reduce(Data(), +)

    @discardableResult
    private func publish(
        _ defect: Defect, parts: [Data] = Self.parts, tag: String = "latest",
        networkMode: String = "nat", in workspace: Workspace
    ) throws -> String {
        let size = parts.reduce(0) { $0 + $1.count }
        let config = layer(
            "application/vnd.oci.image.config.v1+json",
            defect == .unreadableConfig
                ? Data(#"{"annotations":{"com.trycua.lume.disk.uncompressed_size":"\#(size)"}}"#.utf8)
                : Data(
                    #"{"os":"macOS","display":"1024x768","diskSize":\#(size),"networkMode":"\#(networkMode)"}"#
                        .utf8))
        var layers = defect == .noConfig ? [] : [config]
        if defect != .noNvram { layers.append(layer("application/octet-stream", nvram)) }
        if defect != .noDisk {
            for (index, part) in parts.enumerated() {
                let bytes = index == 0 && defect == .shortPart ? part.dropLast() : part
                layers.append(
                    layer(
                        "application/octet-stream+lz4",
                        try (bytes as NSData).compressed(using: .lz4) as Data,
                        defect == .wrongLabel
                            ? ["org.trycua.lume.uncompressed-size": "\(part.count + 1)"] : nil))
            }
        }
        return try workspace.publish(
            tag: tag, config: config.0, layers: layers,
            annotations: ["org.trycua.lume.uncompressed-disk-size": "\(size)"])
    }

    @Test("only a complete image replaces a VM", arguments: Defect.allCases, [true, false])
    func forcedPull(defect: Defect, caching: Bool) async throws {
        let workspace = try Workspace()
        try publish(defect, in: workspace)
        for _ in 0..<2 {
            if defect == .none {
                try await workspace.pull(caching: caching)
                try workspace.requireNewVM(disk: Self.disk)
            } else {
                await #expect(throws: PullError.self) { try await workspace.pull(caching: caching) }
                try workspace.requireOldVM()
            }
        }
    }

    @Test("the image does not choose the VM's network", arguments: imageNetworkModes, [true, false])
    func networkMode(mode: String, caching: Bool) async throws {
        let workspace = try Workspace()
        try publish(.none, networkMode: mode, in: workspace)
        // The second pull installs from the cache, which keeps the image's own config.
        for _ in 0..<2 {
            try await workspace.pull(caching: caching)
            let config = try workspace.vm.loadConfig()
            #expect(config.networkMode == .nat)
            // The rest of the image's configuration stays.
            #expect(config.diskSize == UInt64(Self.disk.count))
        }
    }

    @Test("a disk in one part holds only the bytes that were pushed")
    func noTestPattern() async throws {
        let workspace = try Workspace()
        // Both ends are zeros, so anything assembly wrote there itself would stay.
        let disk = Data(count: 2 * Self.block)
        try publish(.none, parts: [disk], in: workspace)
        try await workspace.pull()
        try workspace.requireNewVM(disk: disk)
    }

    @Test("a part that is gone from the cache stops assembly")
    func missingCachedPart() async throws {
        let workspace = try Workspace()
        let registry = workspace.registry()
        let layers = Self.parts.enumerated().map { index, part in
            Layer(
                mediaType: "application/octet-stream+lz4", digest: "sha256:part-\(index)",
                size: part.count, annotations: nil)
        }
        let manifest = Manifest(
            layers: layers, config: nil, mediaType: "m", schemaVersion: 2, annotations: nil)
        let second = registry.getCachedLayerPath(manifestId: "m", digest: layers[1].digest)
        try registry.storeVerifiedLayer(from: workspace.vm.diskPath.url, inCacheAt: second)
        let target = workspace.root.appendingPathComponent("target")
        try FileManager.default.createDirectory(at: target, withIntermediateDirectories: true)
        do {
            try await registry.copyFromCache(manifest: manifest, manifestId: "m", to: target)
            Issue.record("assembled a disk without its first part")
        } catch PullError.missingPart(let number) {
            #expect(number == 1)
        }
    }

    @Test(
        "a layer of an unfinished pull that was damaged is downloaded again",
        arguments: ["application/octet-stream", "application/octet-stream+lz4"])
    func damagedCachedLayer(mediaType: String) async throws {
        let workspace = try Workspace()
        // One part never arrives, so the others wait in the cache.
        let image = try publishIncomplete(in: workspace)
        await #expect(throws: (any Error).self) { try await workspace.pull() }
        image.complete()
        #expect(FileManager.default.fileExists(atPath: image.entry.path))
        _ = try workspace.damageCachedLayer(mediaType)
        try await workspace.pull()
        try workspace.requireNewVM(disk: Self.disk)
        #expect(try Data(contentsOf: workspace.vm.nvramPath.url) == nvram)
    }

    /// Publishes an image whose last disk part the registry does not have, and
    /// returns its cache entry and what makes the image complete.
    private func publishIncomplete(in workspace: Workspace) throws -> (entry: URL, complete: () -> Void)
    {
        let entry = workspace.entry(try publish(.none, in: workspace))
        let last = "/v2/org/\(workspace.image)/blobs/"
            + digest(try (Self.parts[1] as NSData).compressed(using: .lz4) as Data)
        let body = try #require(ImageServer.body(last))
        ImageServer.remove(last)
        return (entry, { ImageServer.serve(last, body) })
    }

    @Test("without caching, a failed pull leaves nothing in the cache")
    func failedPullWithoutCaching() async throws {
        let workspace = try Workspace()
        let image = try publishIncomplete(in: workspace)
        await #expect(throws: (any Error).self) { try await workspace.pull(caching: false) }
        #expect(!FileManager.default.fileExists(atPath: image.entry.path))
        try workspace.requireOldVM()
    }

    @Test("without caching, a pull uses no layer that an earlier pull left behind")
    func leftoverLayerWithoutCaching() async throws {
        let workspace = try Workspace()
        let image = try publishIncomplete(in: workspace)
        await #expect(throws: (any Error).self) { try await workspace.pull() }
        _ = try workspace.damageCachedLayer("application/octet-stream")
        image.complete()
        try await workspace.pull(caching: false)
        #expect(try Data(contentsOf: workspace.vm.nvramPath.url) == nvram)
        #expect(!FileManager.default.fileExists(atPath: image.entry.path))
    }

    @Test("an assembled disk that an earlier version cached is not trusted")
    func unverifiedCachedDisk() async throws {
        let workspace = try Workspace()
        let manifestId = try publish(.none, in: workspace)
        try await workspace.pull()
        let entry = workspace.entry(manifestId)
        try Data(count: Self.disk.count).write(
            to: entry.appendingPathComponent(ImageContainerRegistry.assembledDiskName))
        try FileManager.default.removeItem(
            at: entry.appendingPathComponent(ImageContainerRegistry.assembledDiskSizeName))
        try await workspace.pull()
        try workspace.requireNewVM(disk: Self.disk)
    }

    @Test("pulls of two tags of one image at the same time both succeed")
    func concurrentTags() async throws {
        let workspace = try Workspace()
        let disks = ["one": [Data(repeating: 1, count: 900)], "two": [Data(repeating: 2, count: 800)]]
        for (tag, parts) in disks { try publish(.none, parts: parts, tag: tag, in: workspace) }
        // Each tag twice, so that pulls of the same entry overlap as well.
        let names = ["one", "two", "one-b", "two-b"]
        try await withThrowingTaskGroup(of: Void.self) { group in
            for name in names {
                group.addTask { try await workspace.pull(tag: String(name.prefix(3)), name: name) }
            }
            try await group.waitForAll()
        }
        for name in names {
            try workspace.requireNewVM(name, disk: disks[String(name.prefix(3))]![0])
        }
    }
}

// MARK: - Cache locks

struct ImageCacheLockTests {
    private func makeEntry(_ name: String, in workspace: Workspace) throws -> URL {
        let entry = workspace.entry(name)
        try FileManager.default.createDirectory(at: entry, withIntermediateDirectories: true)
        try JSONEncoder().encode(
            ImageMetadata(image: workspace.image, manifestId: name, timestamp: Date())
        ).write(to: entry.appendingPathComponent("metadata.json"))
        return entry
    }

    @Test("cleanup and prune keep an entry in use and remove it afterwards", arguments: [true, false])
    func keepsLockedEntry(prune: Bool) throws {
        let workspace = try Workspace()
        let used = try makeEntry("sha256_used", in: workspace)
        let old = try makeEntry("sha256_old", in: workspace)
        func clean() throws {
            if prune {
                _ = try pruneImageCache(at: workspace.cache)
            } else {
                try workspace.registry().cleanupOldVersions(
                    currentManifestId: "sha256_new", image: workspace.image)
            }
        }
        var lock = try ImageCacheLock.tryAcquire(entry: used, in: workspace.cache)
        #expect(lock != nil)
        #expect(try ImageCacheLock.tryAcquire(entry: used, in: workspace.cache) == nil)
        try clean()
        #expect(FileManager.default.fileExists(atPath: used.path))
        #expect(!FileManager.default.fileExists(atPath: old.path))

        lock = nil
        try clean()
        #expect(!FileManager.default.fileExists(atPath: used.path))
    }

    /// `ghcr.io/org/team/image` belongs to the organization `org/team`.
    @Test("prune keeps an entry in use of an organization with several parts")
    func prunesNestedOrganizations() throws {
        let workspace = try Workspace()
        let hex = String(repeating: "a", count: 64)
        let used = try makeEntry("team/sha256_\(hex)", in: workspace)
        let old = try makeEntry("team/sha256_old", in: workspace)
        let direct = try makeEntry("sha256_direct", in: workspace)
        var lock = try ImageCacheLock.tryAcquire(entry: used, in: workspace.cache)
        #expect(lock != nil)

        #expect(try pruneImageCache(at: workspace.cache) == 1)
        #expect(FileManager.default.fileExists(atPath: used.appendingPathComponent("metadata.json").path))
        #expect(!FileManager.default.fileExists(atPath: old.path))
        #expect(!FileManager.default.fileExists(atPath: direct.path))

        lock = nil
        #expect(try pruneImageCache(at: workspace.cache) == 0)
        #expect(!FileManager.default.fileExists(atPath: used.path))
    }

    @Test("organizations that share their last part do not wait for each other")
    func locksAreSeparate() throws {
        let workspace = try Workspace()
        let entries = ["a/team", "b/team", "team"].map {
            workspace.cache.appendingPathComponent("\($0)/sha256_e")
        }
        let locks = try entries.map { try ImageCacheLock.tryAcquire(entry: $0, in: workspace.cache) }
        #expect(locks.allSatisfy { $0 != nil })
        let second = try entries.map { try ImageCacheLock.tryAcquire(entry: $0, in: workspace.cache) }
        #expect(second.allSatisfy { $0 == nil })
        withExtendedLifetime(locks) {}
    }

    @Test("a second pull waits for the entry, and cancelling ends the wait")
    func waiting() async throws {
        let workspace = try Workspace()
        let entry = workspace.entry("sha256_e")
        let cache = workspace.cache
        var held = try ImageCacheLock.tryAcquire(entry: entry, in: cache)
        #expect(held != nil)

        let cancelled = Task { _ = try await ImageCacheLock.acquire(entry: entry, in: cache) }
        cancelled.cancel()
        await #expect(throws: CancellationError.self) { try await cancelled.value }

        let waiting = Task { _ = try await ImageCacheLock.acquire(entry: entry, in: cache) }
        held = nil
        try await waiting.value
    }
}

// MARK: - Checksums

struct LayerChecksumTests {
    private func download(_ body: Data, as digest: String, in workspace: Workspace) async throws {
        ImageServer.serve("/v2/org/\(workspace.image)/blobs/\(digest)", body)
        try await workspace.registry().downloadLayer(
            repository: "org/\(workspace.image)", digest: digest, size: body.count,
            mediaType: "x", token: "",
            to: workspace.root.appendingPathComponent("layer"), maxRetries: 1,
            progress: ProgressTracker(), manifestId: "m")
    }

    @Test("a sha512 digest is verified")
    func sha512() async throws {
        let workspace = try Workspace()
        // The well-known SHA-512 of "abc".
        let digest =
            "sha512:ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a"
            + "2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        await #expect(throws: PullError.self) {
            try await download(Data("abd".utf8), as: digest, in: workspace)
        }
        let cached = workspace.registry().getCachedLayerPath(manifestId: "m", digest: digest)
        #expect(!FileManager.default.fileExists(atPath: cached.path))
        try await download(Data("abc".utf8), as: digest, in: workspace)
        #expect(try Data(contentsOf: cached) == Data("abc".utf8))
    }

    @Test("a digest that cannot be verified is refused before the download",
          arguments: ["md5:900150983cd24fb0d6963f7d28e17f72", "sha512:abc", "abc"])
    func unsupported(digest: String) async throws {
        let workspace = try Workspace()
        await #expect(throws: PullError.self) {
            try await download(Data("abc".utf8), as: digest, in: workspace)
        }
        #expect(ImageServer.requestCount("/v2/org/\(workspace.image)/blobs/\(digest)") == 0)
    }
}

// MARK: - GCS

struct GCSPullIntegrityTests {
    enum Defect: CaseIterable, Sendable {
        case none, flatArchive, upperCaseChecksum
        case noChecksum, wrongChecksum, wrongSize, noConfig, noNvram, noDisk

        var isComplete: Bool { [.none, .flatArchive, .upperCaseChecksum].contains(self) }
    }

    @Test("only a verified and complete archive replaces a VM", arguments: Defect.allCases)
    func forcedPull(defect: Defect) async throws {
        let workspace = try Workspace()
        let fm = FileManager.default
        // `push` archives the VM's directory, not only its files.
        let source = VMDirectory(Path(workspace.root.appendingPathComponent("pushed/vm").path))
        try fm.createDirectory(at: source.dir.url, withIntermediateDirectories: true)
        let disk = Data("pushed disk".utf8)
        try source.saveConfig(
            VMConfig(
                os: "macOS", display: "1024x768", networkMode: .gateway(socket: "/tmp/host.sock")))
        try nvram.write(to: source.nvramPath.url)
        try disk.write(to: source.diskPath.url)
        switch defect {
        case .noConfig: try fm.removeItem(at: source.configPath.url)
        case .noNvram: try fm.removeItem(at: source.nvramPath.url)
        case .noDisk: try fm.removeItem(at: source.diskPath.url)
        default: break
        }
        let archive = workspace.root.appendingPathComponent("image.tar.gz")
        let parent = source.dir.url.deletingLastPathComponent()
        try run(
            "/usr/bin/tar", ["-czf", archive.path, defect == .flatArchive ? "." : "vm"],
            in: defect == .flatArchive ? source.dir.url : parent)

        let body = try Data(contentsOf: archive)
        var checksum: String? = body.sha256String()
        if defect == .upperCaseChecksum { checksum = checksum?.uppercased() }
        if defect == .wrongChecksum { checksum = nvram.sha256String() }
        if defect == .noChecksum { checksum = nil }
        var info: [String: Any] = [
            "download_url": "https://\(ImageServer.host)/archive/\(workspace.image)",
            "expires_in": 60, "size_bytes": body.count + (defect == .wrongSize ? 1 : 0),
        ]
        info["checksum_sha256"] = checksum
        ImageServer.serve("/archive/\(workspace.image)", body)
        ImageServer.serve(
            "/v1/images/\(workspace.image)/download", try JSONSerialization.data(withJSONObject: info))

        let registry = try GCSImageRegistry(
            config: GCSConfig(apiUrl: "https://\(ImageServer.host)", apiKey: "k"),
            urlProtocolClasses: [ImageServer.self])
        func pull() async throws {
            _ = try await registry.pull(
                image: "\(workspace.image):latest", name: "vm",
                locationName: workspace.storage.path, force: true)
        }
        if defect.isComplete {
            try await pull()
            try workspace.requireNewVM(disk: disk)
            #expect(try workspace.vm.loadConfig().networkMode == .nat)
        } else {
            await #expect(throws: (any Error).self) { try await pull() }
            try workspace.requireOldVM()
        }
    }
}

// MARK: - Restore images

struct RestoreImageDownloadTests {
    private let configuration: URLSessionConfiguration = {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [ImageServer.self]
        return configuration
    }()

    @Test("downloads at the same time get a file each")
    func uniqueFiles() async throws {
        let path = "/ipsw/" + UUID().uuidString
        let url = URL(string: "https://\(ImageServer.host)\(path)")!
        let image = Data(repeating: 3, count: 100_000)
        ImageServer.serve(path, image)
        let loader = DarwinImageLoader()
        async let first = loader.download(url, configuration: configuration)
        async let second = loader.download(url, configuration: configuration)
        let files = try await [first, second]
        defer {
            for file in files { try? FileManager.default.removeItem(at: file.url) }
        }
        #expect(files[0].path != files[1].path)
        for file in files { #expect(try Data(contentsOf: file.url) == image) }
    }

    @Test("a failed download is an error, not an image")
    func failure() async throws {
        let url = URL(string: "https://\(ImageServer.host)/ipsw/missing")!
        await #expect(throws: LayerDownloadError.self) {
            _ = try await DarwinImageLoader().download(url, configuration: configuration)
        }
    }
}

// MARK: - Starting a VM over MCP

@MainActor
struct MCPStartTests {
    @Test("a start is reported only when the guest runs")
    func outcomes() async throws {
        func wait(_ run: VMRunOutcome, timeout: Double = 60, _ isStarted: () -> Bool) async throws
            -> LumeMCPServer.VMStart
        {
            try await LumeMCPServer.waitForStart(
                of: run, isStarted: isStarted, timeout: timeout, interval: 0.01)
        }
        let running = VMRunOutcome()
        var polls = 0
        #expect(try await wait(running) { polls += 1; return polls > 2 } == .started)
        #expect(try await wait(running, timeout: 0.05) { false } == .pending)

        let failed = VMRunOutcome()
        failed.end = .failure(VMError.notFound("vm"))
        #expect(
            try await wait(failed) { true } == .failed(VMError.notFound("vm").localizedDescription))

        let stopped = VMRunOutcome()
        stopped.end = .success(())
        guard case .failed = try await wait(stopped, { true }) else {
            Issue.record("a guest that stopped again was reported as started")
            return
        }
    }
}

// MARK: - Configuration

struct VMConfigDecodingTests {
    @Test("an invalid display in a pulled config is an error, not a crash")
    func invalidDisplay() {
        #expect(throws: DecodingError.self) {
            try JSONDecoder().decode(VMConfig.self, from: Data(#"{"os":"macOS","display":"x"}"#.utf8))
        }
    }
}
