import Foundation
import Testing

@testable import lume

// MARK: - Fixtures

/// Serves hosts under `hardening.lume.test`. Each test uses a host of its
/// own, so tests can run at the same time.
private final class ScriptedServer: URLProtocol, @unchecked Sendable {
    enum Answer {
        case reply(Int, [String: String] = [:], Data = Data())
        case failure(URLError.Code)
    }
    typealias Handler = @Sendable (_ request: URLRequest, _ body: Data) -> Answer

    static let domain = "hardening.lume.test"
    private static let lock = NSLock()
    nonisolated(unsafe) private static var handlers: [String: Handler] = [:]

    static func host(_ handler: @escaping Handler) -> String {
        let host = "h\(UUID().uuidString.lowercased()).\(domain)"
        lock.withLock { handlers[host] = handler }
        return host
    }

    /// Takes every request, so that no test reaches the network.
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        let url = request.url!
        guard let handler = Self.lock.withLock({ Self.handlers[url.host ?? ""] }) else {
            client?.urlProtocol(self, didFailWithError: URLError(.cannotFindHost))
            return
        }
        switch handler(request, Self.body(of: request)) {
        case .failure(let code):
            client?.urlProtocol(
                self,
                didFailWithError: URLError(
                    code,
                    userInfo: [
                        NSURLErrorFailingURLErrorKey: url,
                        NSURLErrorFailingURLStringErrorKey: url.absoluteString,
                    ]))
        case .reply(let status, let headers, let body):
            client?.urlProtocol(
                self,
                didReceive: HTTPURLResponse(
                    url: url, statusCode: status, httpVersion: "HTTP/1.1", headerFields: headers)!,
                cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: body)
            client?.urlProtocolDidFinishLoading(self)
        }
    }

    private static func body(of request: URLRequest) -> Data {
        if let body = request.httpBody { return body }
        guard let stream = request.httpBodyStream else { return Data() }
        stream.open()
        defer { stream.close() }
        var body = Data()
        var buffer = [UInt8](repeating: 0, count: 64 * 1024)
        while case let count = stream.read(&buffer, maxLength: buffer.count), count > 0 {
            body.append(contentsOf: buffer[0..<count])
        }
        return body
    }
}

/// An OCI registry that keeps what is pushed to it.
private final class FakeRegistry: @unchecked Sendable {
    private let lock = NSLock()
    private var blobs: [String: Data] = [:]
    private var manifests: [String: Data] = [:]
    private var uploads = 0
    /// Refuses the uploads of blobs larger than this.
    let largestBlob: Int
    private(set) var host = ""

    init(largestBlob: Int = .max) {
        self.largestBlob = largestBlob
        // Kept alive: a cancelled push can leave a request behind it.
        host = ScriptedServer.host { [self] in answer($0, $1) }
    }

    var uploadCount: Int { lock.withLock { uploads } }
    var manifestCount: Int { lock.withLock { manifests.count } }

    private func answer(_ request: URLRequest, _ body: Data) -> ScriptedServer.Answer {
        let url = request.url!
        let name = url.lastPathComponent
        return lock.withLock {
            switch (request.httpMethod ?? "GET", url.path) {
            case (_, "/token"): return .reply(200, [:], Data(#"{"token":"t"}"#.utf8))
            case ("POST", _): return .reply(202, ["Location": "/upload/\(UUID().uuidString)?state=x"])
            case ("PUT", let path) where path.contains("/manifests/"):
                manifests[name] = body
                return .reply(201)
            case ("PUT", _):
                let items = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems
                let digest = items?.first { $0.name == "digest" }?.value ?? ""
                guard body.count <= largestBlob, digest == "sha256:" + body.sha256String() else {
                    return .reply(400)
                }
                uploads += 1
                blobs[digest] = body
                return .reply(201)
            default:
                guard let found = blobs[name] ?? manifests[name] else { return .reply(404) }
                return .reply(200, [:], found)
            }
        }
    }
}

private final class Scratch {
    let root = FileManager.default.temporaryDirectory
        .appendingPathComponent("lume-registry-hardening-\(UUID().uuidString)")

    init() throws {
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
    }
    deinit { try? FileManager.default.removeItem(at: root) }

    func directory(_ name: String) throws -> URL {
        let url = root.appendingPathComponent(name)
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
        return url
    }

    func vm(_ name: String = "vm", disk: Data, nvram: Data = Data("nvram".utf8)) throws -> URL {
        let url = try directory(name)
        try VMDirectory(Path(url.path)).saveConfig(
            VMConfig(os: "linux", diskSize: UInt64(disk.count), display: "1024x768"))
        try nvram.write(to: url.appendingPathComponent("nvram.bin"))
        try disk.write(to: url.appendingPathComponent("disk.img"))
        return url
    }

    /// A file of `size` bytes, all holes.
    func emptyDisk(_ size: UInt64) throws -> (url: URL, handle: FileHandle) {
        let url = root.appendingPathComponent(UUID().uuidString)
        #expect(FileManager.default.createFile(atPath: url.path, contents: nil))
        let handle = try FileHandle(forUpdating: url)
        try handle.truncate(atOffset: size)
        return (url, handle)
    }

    func gzip(_ data: Data) throws -> URL {
        let url = root.appendingPathComponent(UUID().uuidString)
        try data.write(to: url)
        _ = try run("/usr/bin/gzip", ["-n", url.path])
        return url.appendingPathExtension("gz")
    }

    func registry(_ host: String) -> ImageContainerRegistry {
        let registry = ImageContainerRegistry(
            registry: host, organization: "org",
            cacheDirectory: root.appendingPathComponent("cache"), cachingEnabled: false,
            username: "u", password: "p")
        registry.urlProtocolClasses = [ScriptedServer.self]
        registry.environment = [:]
        registry.retryBaseDelay = 0.001
        return registry
    }

    func gcs(_ host: String) throws -> GCSImageRegistry {
        try GCSImageRegistry(
            config: GCSConfig(apiUrl: "https://\(host)", apiKey: "k"),
            urlProtocolClasses: [ScriptedServer.self])
    }
}

@discardableResult
private func run(_ tool: String, _ arguments: [String]) throws -> String {
    let process = Process()
    let output = Pipe()
    process.executableURL = URL(fileURLWithPath: tool)
    process.arguments = arguments
    process.standardOutput = output
    try process.run()
    let data = output.fileHandleForReading.readDataToEndOfFile()
    process.waitUntilExit()
    #expect(process.terminationStatus == 0)
    return String(decoding: data, as: UTF8.self)
}

private func json(_ object: Any) -> Data { try! JSONSerialization.data(withJSONObject: object) }

private func push(
    _ registry: any ImageRegistry, _ vm: URL, chunkSizeMb: Int = 1, dryRun: Bool = false,
    legacy: Bool = false, singleLayer: Bool = false, reassemble: Bool = false,
    image: String = "img", tag: String = "latest"
) async throws {
    try await registry.push(
        vmDirPath: vm.path, imageName: image, tags: [tag], chunkSizeMb: chunkSizeMb,
        verbose: false, dryRun: dryRun, reassemble: reassemble, singleLayer: singleLayer,
        legacy: legacy)
}

/// Ends a test that hangs. It is generous because it also counts the time a test
/// waits for a thread: on a small CI runner that is over a minute, as all tests
/// start at once, although each of these takes under a second.
private let hangLimit: TimeLimitTrait.Duration = .minutes(5)

/// Bytes that do not compress to nothing and differ between megabytes.
private func diskBytes(_ size: Int, seed: UInt64) -> Data {
    var state = seed
    var bytes = Data(capacity: size)
    while bytes.count < size {
        state = state &* 6_364_136_223_846_793_005 &+ 1_442_695_040_888_963_407
        withUnsafeBytes(of: state) { bytes.append(contentsOf: $0) }
    }
    return bytes.prefix(size)
}

// MARK: - What a GCS image may hold

struct GCSArchiveContentTests {
    private static let imageFiles = ["config.json", "disk.img", "nvram.bin"]
    private static let privateFiles = [
        "state.vzvmsave", "sessions.json", ".run-owner.json", "disk.img.pre-resize",
        "old-config.json", "._disk.img", ".lume_push_cache/config.json",
        ".lume_push_cache/disk.img.parts/chunk.0",
    ]

    /// A VM directory with everything a VM that was used leaves in it.
    private func usedVM(_ scratch: Scratch) throws -> URL {
        let vm = try scratch.vm(disk: Data("disk".utf8))
        for name in Self.privateFiles {
            let file = vm.appendingPathComponent(name)
            try FileManager.default.createDirectory(
                at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
            try Data("SECRET".utf8).write(to: file)
        }
        try run("/usr/bin/xattr", ["-w", "user.secret", "SECRET", vm.path + "/disk.img"])
        return vm
    }

    private func entries(_ archive: URL) throws -> [String] {
        try run("/usr/bin/tar", ["-tzf", archive.path]).split(separator: "\n").map(String.init)
            .sorted()
    }

    @Test("a push uploads only the three image files")
    func pushUploadsImageFilesOnly() async throws {
        final class Uploaded: @unchecked Sendable { var body = Data() }
        let scratch = try Scratch()
        let uploaded = Uploaded()
        let host = ScriptedServer.host { request, body in
            let url = request.url!
            switch (request.httpMethod, url.path) {
            case ("PUT", _):
                uploaded.body.append(body)
                return .reply(200, ["ETag": "e"])
            case (_, "/v1/images/img/upload"):
                return .reply(200, [:], json(["upload_id": "id"]))
            case (_, let path) where path.contains("/part/"):
                return .reply(200, [:], json(["upload_url": "https://\(url.host!)/bucket/part"]))
            default: return .reply(200)
            }
        }
        try await push(scratch.gcs(host), usedVM(scratch))

        let archive = scratch.root.appendingPathComponent("uploaded.tar.gz")
        try uploaded.body.write(to: archive)
        #expect(try entries(archive) == Self.imageFiles)
        let content = try run("/usr/bin/gunzip", ["-c", archive.path])
        #expect(!content.contains("SECRET"))
    }

    /// Accepts uploads in parts of `partSize` and keeps the parts.
    private final class PartServer: @unchecked Sendable {
        private let lock = NSLock()
        private var sent: [Data] = []
        private var aborts = 0
        private(set) var host = ""
        var parts: [Data] { lock.withLock { sent } }
        var abortCount: Int { lock.withLock { aborts } }

        init(partSize: Int) {
            host = ScriptedServer.host { [self] request, body in
                let url = request.url!
                switch (request.httpMethod, url.path) {
                case ("PUT", _):
                    lock.withLock { sent.append(body) }
                    return .reply(200, ["ETag": "e"])
                case ("DELETE", _):
                    lock.withLock { aborts += 1 }
                    return .reply(200)
                case (_, "/v1/images/img/upload"):
                    return .reply(200, [:], json(["upload_id": "id", "part_size": partSize]))
                case (_, let path) where path.contains("/part/"):
                    return .reply(200, [:], json(["upload_url": "https://\(url.host!)/bucket/part"]))
                default: return .reply(200)
                }
            }
        }
    }

    @Test("a push sends parts of the size the API asks for")
    func partSize() async throws {
        let scratch = try Scratch()
        let server = PartServer(partSize: 100)
        try await push(scratch.gcs(server.host), usedVM(scratch))
        let sizes = server.parts.map(\.count)
        #expect(sizes.count > 1)
        #expect(sizes.dropLast().allSatisfy { $0 == 100 })
        #expect((1...100).contains(sizes.last ?? 0))

        let archive = scratch.root.appendingPathComponent("uploaded.tar.gz")
        try server.parts.reduce(Data(), +).write(to: archive)
        #expect(try entries(archive) == Self.imageFiles)
    }

    @Test("a part size Lume cannot send ends the push and its upload",
          arguments: [0, -1, 1 << 40])
    func unusablePartSize(size: Int) async throws {
        let scratch = try Scratch()
        let server = PartServer(partSize: size)
        await #expect(throws: GCSRegistryError.self) {
            try await push(scratch.gcs(server.host), usedVM(scratch))
        }
        #expect(server.parts.isEmpty)
        #expect(server.abortCount == 1)
    }

    @Test("a push refuses a link in place of an image file, and a missing one",
          arguments: imageFiles)
    func pushNeedsRegularFiles(name: String) throws {
        let scratch = try Scratch()
        let vm = try usedVM(scratch)
        let archive = scratch.root.appendingPathComponent("a.tar.gz")
        let file = vm.appendingPathComponent(name)
        try FileManager.default.removeItem(at: file)
        #expect(throws: GCSRegistryError.self) { try VMImageArchive.create(from: vm, at: archive) }
        try FileManager.default.createSymbolicLink(
            at: file, withDestinationURL: vm.appendingPathComponent("sessions.json"))
        #expect(throws: GCSRegistryError.self) { try VMImageArchive.create(from: vm, at: archive) }
        #expect(!FileManager.default.fileExists(atPath: archive.path))
    }

    @Test("an image packed by an earlier version unpacks to the three image files",
          arguments: ["vm", "."])
    func extractsImageFilesOnly(layout: String) throws {
        let scratch = try Scratch()
        let vm = try usedVM(scratch)
        if layout == "." {
            // Here its files would be as deep as those of a packed VM directory.
            try FileManager.default.removeItem(at: vm.appendingPathComponent(".lume_push_cache"))
        }
        // Links and other files outside the list stay behind too.
        try FileManager.default.createSymbolicLink(
            atPath: vm.path + "/link", withDestinationPath: "/etc/hosts")
        let archive = scratch.root.appendingPathComponent("old.tar.gz")
        let parent = layout == "." ? vm : scratch.root
        try run("/usr/bin/tar", ["-czf", archive.path, "-C", parent.path, layout])
        #expect(try entries(archive).contains { $0.hasSuffix("state.vzvmsave") })

        let output = try scratch.directory("output")
        let unpacked = try VMImageArchive.extract(archive, to: output)
        let files = try FileManager.default.subpathsOfDirectory(atPath: unpacked.path).sorted()
        #expect(files == Self.imageFiles)
        #expect(
            try FileManager.default.contentsOfDirectory(atPath: output.path).sorted()
                == (layout == "." ? Self.imageFiles : ["vm"]))
        #expect(
            try Data(contentsOf: unpacked.appendingPathComponent("disk.img")) == Data("disk".utf8))
    }

    @Test("what a push packs, a pull unpacks")
    func roundTrip() throws {
        let scratch = try Scratch()
        let vm = try usedVM(scratch)
        let archive = scratch.root.appendingPathComponent("new.tar.gz")
        try VMImageArchive.create(from: vm, at: archive)
        let unpacked = try VMImageArchive.extract(archive, to: scratch.directory("output"))
        for name in Self.imageFiles {
            #expect(
                try Data(contentsOf: unpacked.appendingPathComponent(name))
                    == Data(contentsOf: vm.appendingPathComponent(name)))
        }
    }

    @Test("links and paths out of the VM are refused",
          arguments: ["symbolic", "hard", "traversal", "directory", "mixed"])
    func hostileArchives(kind: String) throws {
        let scratch = try Scratch()
        let vm = try scratch.vm("a/vm", disk: Data("disk".utf8))
        let victim = scratch.root.appendingPathComponent("victim")
        try Data("victim".utf8).write(to: victim)
        let archive = scratch.root.appendingPathComponent("hostile.tar.gz")
        let disk = vm.appendingPathComponent("disk.img")
        var arguments = ["-czf", archive.path, "-C", vm.path]
        switch kind {
        case "symbolic":
            try FileManager.default.removeItem(at: disk)
            try FileManager.default.createSymbolicLink(at: disk, withDestinationURL: victim)
            arguments += ["."]
        case "hard":
            try FileManager.default.removeItem(at: disk)
            try FileManager.default.linkItem(
                at: vm.appendingPathComponent("nvram.bin"), to: disk)
            arguments += ["."]
        case "traversal":
            arguments += ["-P", "-s", "|^\\.\\./\\.\\./victim|../disk.img|"]
            arguments += ["config.json", "nvram.bin", "../../victim"]
        case "directory":
            try FileManager.default.removeItem(at: disk)
            try FileManager.default.createDirectory(at: disk, withIntermediateDirectories: true)
            arguments += ["."]
        default:
            // The files at the top, and a directory with another set.
            arguments += ["config.json", "nvram.bin", "disk.img", "-C", scratch.root.path + "/a", "vm"]
        }
        try run("/usr/bin/tar", arguments)
        let output = try scratch.directory("b/output")
        #expect(throws: GCSRegistryError.self) { try VMImageArchive.extract(archive, to: output) }
        #expect(try Data(contentsOf: victim) == Data("victim".utf8))
        #expect(!FileManager.default.fileExists(atPath: scratch.root.path + "/b/disk.img"))
    }
}

// MARK: - A push that fails ends

struct ChunkedPushFailureTests {
    @Test("a failed compression ends the push with its error", .timeLimit(hangLimit),
          arguments: [0, 3, 6])
    func compressionFailure(part: Int) async throws {
        let scratch = try Scratch()
        let vm = try scratch.vm(disk: diskBytes(7 * 1024 * 1024, seed: 1))
        // Chunk `part` cannot be written: a directory has its name.
        _ = try scratch.directory("vm/.lume_oci_push_cache/disk.img.part.\(part).gz/in-the-way")
        let registry = FakeRegistry()
        do {
            try await push(scratch.registry(registry.host), vm)
            Issue.record("The push succeeded without chunk \(part)")
        } catch let error as PushError {
            Issue.record("The cause was replaced by \(error)")
        } catch {}
        #expect(registry.manifestCount == 0)
    }

    @Test("a failed upload ends the push with its error", .timeLimit(hangLimit))
    func uploadFailure() async throws {
        let scratch = try Scratch()
        let vm = try scratch.vm(disk: diskBytes(7 * 1024 * 1024, seed: 2))
        let registry = FakeRegistry(largestBlob: 64 * 1024)
        do {
            try await push(scratch.registry(registry.host), vm)
            Issue.record("The push succeeded without its disk")
        } catch PushError.blobUploadFailed {}
        #expect(registry.manifestCount == 0)
    }

    @Test("a push that works can be pulled", .timeLimit(hangLimit), arguments: [false, true])
    func roundTrip(singleLayer: Bool) async throws {
        let scratch = try Scratch()
        let disk = diskBytes(2 * 1024 * 1024 + 5, seed: 3) + Data(count: 5 * 1024 * 1024)
        let vm = try scratch.vm(disk: disk)
        let registry = FakeRegistry()
        try await push(scratch.registry(registry.host), vm, singleLayer: singleLayer)
        let pulled = try await scratch.registry(registry.host).pull(
            image: "img:latest", name: "copy", locationName: scratch.directory("storage").path)
        let matches = try Data(contentsOf: pulled.diskPath.url) == disk
        #expect(matches)
    }
}

// MARK: - What a push leaves in the VM, and what it refuses

struct PushWorkFilesTests {
    @Test("a push leaves no copy of the disk in the VM, whether it works or not",
          .timeLimit(hangLimit), arguments: [false, true], [Int.max, 64 * 1024])
    func leavesNoDiskData(singleLayer: Bool, largestBlob: Int) async throws {
        let scratch = try Scratch()
        let vm = try scratch.vm(disk: diskBytes(5 * 1024 * 1024, seed: 7))
        let registry = FakeRegistry(largestBlob: largestBlob)
        do {
            try await push(scratch.registry(registry.host), vm, singleLayer: singleLayer)
            #expect(largestBlob == .max)
        } catch PushError.blobUploadFailed {
            #expect(largestBlob != .max)
        }
        #expect(try files(vm) == ["config.json", "disk.img", "nvram.bin"])
    }

    @Test("an older-format push keeps its chunks only until it is complete",
          .timeLimit(hangLimit))
    func legacyChunks() async throws {
        let scratch = try Scratch()
        let vm = try scratch.vm(disk: diskBytes(2 * 1024 * 1024, seed: 8))
        await #expect(throws: PushError.self) {
            try await push(
                scratch.registry(FakeRegistry(largestBlob: 64 * 1024).host), vm, legacy: true)
        }
        #expect(try files(vm).contains(".lume_push_cache"), "the push cannot resume")
        try await push(scratch.registry(FakeRegistry().host), vm, legacy: true)
        #expect(try files(vm) == ["config.json", "disk.img", "nvram.bin"])
    }

    @Test("a VM whose configuration cannot be read is not pushed", arguments: [false, true])
    func unreadableConfig(legacy: Bool) async throws {
        let scratch = try Scratch()
        let vm = try scratch.vm(disk: diskBytes(100_000, seed: 9))
        try Data("{".utf8).write(to: vm.appendingPathComponent("config.json"))
        let registry = FakeRegistry()
        await #expect(throws: (any Error).self) {
            try await push(scratch.registry(registry.host), vm, legacy: legacy)
        }
        #expect(registry.manifestCount == 0)
    }

    /// Pulls of the older format take the disk's size from the configuration.
    @Test("an older-format push refuses a disk its configuration does not describe",
          arguments: [false, true])
    func wrongDiskSize(dryRun: Bool) async throws {
        let scratch = try Scratch()
        let vm = try scratch.vm(disk: diskBytes(100_000, seed: 10))
        try VMDirectory(Path(vm.path)).saveConfig(
            VMConfig(os: "linux", diskSize: 200_000, display: "1024x768"))
        let registry = FakeRegistry()
        await #expect(throws: (any Error).self) {
            try await push(
                scratch.registry(registry.host), vm, dryRun: dryRun, legacy: true,
                reassemble: dryRun)
        }
        #expect(registry.manifestCount == 0)
    }

    /// A directory has the name of the file the disk parts are unpacked to.
    @Test("a dry run with --reassemble fails when the disk cannot be verified",
          arguments: ["chunked", "single layer", "older format"])
    func verificationFailure(format: String) async throws {
        let scratch = try Scratch()
        let vm = try scratch.vm(disk: diskBytes(2 * 1024 * 1024 + 5, seed: 11))
        let legacy = format == "older format"
        func dryRun() async throws {
            try await push(
                scratch.registry(FakeRegistry().host), vm, dryRun: true, legacy: legacy,
                singleLayer: format == "single layer", reassemble: true)
        }
        try await dryRun()
        let cache = legacy ? ".lume_push_cache" : ".lume_oci_push_cache"
        _ = try scratch.directory("vm/\(cache)/reassembled.img/in-the-way")
        await #expect(throws: PushError.self) { try await dryRun() }
    }

    @Test("a disk part that unpacks to anything else fails verification")
    func damagedPart() throws {
        let scratch = try Scratch()
        let part = diskBytes(100_000, seed: 12)
        var changed = part
        changed[50_000] ^= 1
        func verify(_ stored: Data) throws {
            let file = try scratch.gzip(stored)
            try DiskChunking.verify(
                part: 1, size: UInt64(part.count), digest: "sha256:" + part.sha256String(),
                in: scratch.root
            ) { try gunzipChunkAndWriteSparse(inputPath: file, outputHandle: $0, startOffset: 0) }
        }
        try verify(part)
        for damaged in [changed, part.dropLast(), part + [0]] {
            #expect(throws: PushError.self) { try verify(damaged) }
        }
        #expect(
            !FileManager.default.fileExists(atPath: scratch.root.path + "/reassembled.img"))
    }

    private func files(_ vm: URL) throws -> [String] {
        try FileManager.default.contentsOfDirectory(atPath: vm.path).sorted()
    }
}

// MARK: - The push cache of the older format

struct LegacyPushCacheTests {
    @Test("a second push uploads the VM as it is now")
    func changedVM() async throws {
        let scratch = try Scratch()
        let registry = FakeRegistry()
        let client = scratch.registry(registry.host)
        let first = diskBytes(3 * 1024 * 1024, seed: 4)
        try await push(client, scratch.vm(disk: first), legacy: true)

        // One chunk changes, and the disk grows.
        var second = first
        second.replaceSubrange(1_500_000..<1_500_100, with: Data(repeating: 9, count: 100))
        second.append(diskBytes(70_000, seed: 5))
        let vm = try scratch.vm(disk: second, nvram: Data("new nvram".utf8))
        let before = registry.uploadCount
        try await push(client, vm, legacy: true)
        // Config, NVRAM, the changed chunk and the added one.
        #expect(registry.uploadCount - before == 4)

        let pulled = try await client.pull(
            image: "img:latest", name: "copy", locationName: scratch.directory("storage").path)
        let matches = try Data(contentsOf: pulled.diskPath.url) == second
        #expect(matches, "the image holds a stale disk")
        #expect(try Data(contentsOf: pulled.nvramPath.url) == Data("new nvram".utf8))
        #expect(try pulled.loadConfig().diskSize == UInt64(second.count))
    }

    @Test("a cached chunk is reused only when it is intact and has the same content")
    func reuse() throws {
        let scratch = try Scratch()
        let cache = LegacyChunkCache(directory: scratch.root)
        let content = diskBytes(100_000, seed: 6)
        let (file, metadata) = try cache.chunk(0, of: content)
        func modified() throws -> Date? {
            try FileManager.default.attributesOfItem(atPath: file.path)[.modificationDate] as? Date
        }
        let old = Date(timeIntervalSince1970: 1_000_000)
        func age() throws {
            try FileManager.default.setAttributes([.modificationDate: old], ofItemAtPath: file.path)
        }
        try age()
        #expect(try cache.chunk(0, of: content).metadata == metadata)
        #expect(try modified() == old, "an intact chunk was compressed again")

        #expect(try cache.chunk(0, of: Data(content.reversed())).metadata != metadata)
        #expect(try cache.chunk(0, of: content).metadata == metadata)

        // Same size, damaged content.
        var damaged = try Data(contentsOf: file)
        damaged[damaged.count / 2] ^= 0xff
        try damaged.write(to: file)
        #expect(try cache.chunk(0, of: content).metadata == metadata)
        #expect(
            try "sha256:" + Data(contentsOf: file).sha256String() == metadata.compressedDigest)
    }
}

// MARK: - Input that used to crash

struct RegistryInputTests {
    static let malformed = [
        "", " ", "bad host", "ghcr.io:port", "ghcr.io:99999999999999999999", "ghcr.io:65536", "ghcr.io:0", "[::1", "a\nb",
        "ghcr.io@other.example.com", "ghcr.io?x", "ghcr.io#x", "https://ghcr.io\\@x",
    ]

    @Test("a malformed registry is an error for every operation", arguments: malformed)
    func malformedRegistry(host: String) async throws {
        let scratch = try Scratch()
        let vm = try scratch.vm(disk: Data("disk".utf8))
        let client = scratch.registry(host)
        #expect(throws: RegistryURLError.self) { try RegistryURL.registry(host) }
        await #expect(throws: RegistryURLError.self) {
            _ = try await client.pull(
                image: "img:latest", name: "vm", locationName: scratch.directory("s").path)
        }
        await #expect(throws: RegistryURLError.self) {
            _ = try await client.fetchManifest(repository: "org/img", tag: "latest", token: "")
        }
        await #expect(throws: RegistryURLError.self) {
            try await client.pushManifest(
                repository: "org/img", tag: "latest", manifest: Data(), token: "")
        }
        for legacy in [false, true] {
            await #expect(throws: RegistryURLError.self) { try await push(client, vm, legacy: legacy) }
        }
    }

    @Test("hosts and ports still work",
          arguments: ["ghcr.io", "localhost:5000", "127.0.0.1:5000", "[::1]:5000"])
    func validRegistry(host: String) throws {
        #expect(
            try RegistryURL.registry(host, "/v2/org/img/tags/list").absoluteString
                == "https://\(host)/v2/org/img/tags/list")
    }

    @Test("a malformed GCS API address is an error", arguments: ["not a url", "ftp://x.test", "https://"])
    func malformedAPI(url: String) {
        #expect(throws: RegistryURLError.self) {
            _ = try GCSImageRegistry(config: GCSConfig(apiUrl: url, apiKey: "k"))
        }
    }

    @Test("a chunk size out of range is an error", arguments: [Int.min, -1, 0, 4097, Int.max])
    func chunkSize(megabytes: Int) async throws {
        let scratch = try Scratch()
        let vm = try scratch.vm(disk: Data("disk".utf8))
        for legacy in [false, true] {
            do {
                try await push(
                    scratch.registry("ghcr.io"), vm, chunkSizeMb: megabytes, dryRun: true,
                    legacy: legacy)
                Issue.record("Accepted a chunk size of \(megabytes) MB")
            } catch PushError.invalidChunkSize(let size) {
                #expect(size == megabytes)
            }
        }
        #expect(PushError.invalidChunkSize(0).localizedDescription.contains("1 to 4096"))
        #expect(try DiskChunking.bytes(megabytes: 512) == 512 * 1024 * 1024)
        #expect(try DiskChunking.bytes(megabytes: 4096) == 4 * 1024 * 1024 * 1024)
    }

    @Test("a push refuses names that change the request's path", arguments: ["../x", "a?b", "a b", ""])
    func imageName(name: String) async throws {
        let scratch = try Scratch()
        let vm = try scratch.vm(disk: Data("disk".utf8))
        let registries: [any ImageRegistry] = [scratch.registry("ghcr.io"), try scratch.gcs("x.test")]
        for registry in registries {
            await #expect(throws: PullError.self) {
                try await push(registry, vm, dryRun: true, image: name)
            }
            await #expect(throws: PullError.self) {
                try await push(registry, vm, dryRun: true, tag: name)
            }
        }
    }

    @Test("layer sizes that are negative or overflow are an error", arguments: [[-1], [Int.max, 1]])
    func layerSizes(sizes: [Int]) async throws {
        let digest = "sha256:" + Data().sha256String()
        let manifest = json([
            "schemaVersion": 2, "mediaType": "m",
            "layers": sizes.map { ["mediaType": "m", "digest": digest, "size": $0] as [String: Any] },
        ])
        let host = ScriptedServer.host { _, _ in .reply(200, [:], manifest) }
        await #expect(throws: PullError.self) {
            _ = try await Scratch().registry(host).fetchManifest(
                repository: "org/img", tag: "latest", token: "")
        }
    }
}

// MARK: - Layers that unpack to more than they state

struct BoundedUnpackTests {
    private static let block = SparseDiskWriter.blockSize

    private func allocated(_ url: URL) throws -> Int64 {
        var info = stat()
        #expect(stat(url.path, &info) == 0)
        return Int64(info.st_blocks) * 512
    }

    @Test("unpacking stops at the declared size", arguments: [true, false])
    func stopsAtDeclaredSize(zeros: Bool) throws {
        let scratch = try Scratch()
        let size = 16 * Self.block
        let bomb = try scratch.gzip(zeros ? Data(count: size) : Data(repeating: 7, count: size))
        #expect(try Data(contentsOf: bomb).count < size / 100)
        let (url, disk) = try scratch.emptyDisk(UInt64(size))
        #expect(throws: PullError.self) {
            try gunzipChunkAndWriteSparse(
                inputPath: bomb, outputHandle: disk, startOffsets: [0],
                declaredSize: UInt64(Self.block))
        }
        #expect(try allocated(url) <= Int64(Self.block))
        // Nothing is unpacked beside the layer either.
        #expect(!FileManager.default.fileExists(atPath: bomb.path + ".raw"))
    }

    @Test("without a declared size, unpacking stops at the end of the disk")
    func stopsAtDiskEnd() throws {
        let scratch = try Scratch()
        let layer = try scratch.gzip(Data(repeating: 7, count: 1000))
        let raw = scratch.root.appendingPathComponent("raw")
        try Data(repeating: 7, count: 1000).write(to: raw)
        let (url, disk) = try scratch.emptyDisk(4096)
        // Fits at the first offset, not at the second.
        for offsets in [[0, 3097], [4096], [9999]] as [[UInt64]] {
            #expect(throws: PullError.self) {
                try gunzipChunkAndWriteSparse(
                    inputPath: layer, outputHandle: disk, startOffsets: offsets)
            }
        }
        #expect(throws: PullError.self) {
            try writeFileSparse(raw, to: disk, startOffset: 3097)
        }
        #expect(try Data(contentsOf: url) == Data(count: 4096))
        #expect(
            try gunzipChunkAndWriteSparse(
                inputPath: layer, outputHandle: disk, startOffsets: [0, 3096]) == 1000)
        #expect(try writeFileSparse(raw, to: disk, startOffset: 1500) == 1000)
    }

    @Test("every byte arrives, at any size around a block",
          arguments: [0, 1, block - 1, block, block + 1, 3 * block + 12_345])
    func exactBytes(size: Int) throws {
        let scratch = try Scratch()
        var content = diskBytes(size, seed: 7)
        if size > 2 * Self.block {
            content.replaceSubrange(Self.block..<2 * Self.block, with: Data(count: Self.block))
        }
        let (url, disk) = try scratch.emptyDisk(UInt64(size))
        #expect(
            try gunzipChunkAndWriteSparse(
                inputPath: scratch.gzip(content), outputHandle: disk, startOffset: 0,
                declaredSize: UInt64(size)) == UInt64(size))
        let matches = try Data(contentsOf: url) == content
        #expect(matches)
    }

    @Test("several gzip members are one layer; damaged ones are an error")
    func members() throws {
        let scratch = try Scratch()
        let first = try Data(contentsOf: scratch.gzip(Data("first".utf8)))
        let second = try Data(contentsOf: scratch.gzip(Data("second".utf8)))
        let file = scratch.root.appendingPathComponent("layer.gz")
        let (url, disk) = try scratch.emptyDisk(11)
        func unpack(_ data: Data) throws -> UInt64 {
            try data.write(to: file)
            return try gunzipChunkAndWriteSparse(
                inputPath: file, outputHandle: disk, startOffset: 0)
        }
        #expect(try unpack(first + second) == 11)
        #expect(try Data(contentsOf: url) == Data("firstsecond".utf8))
        var badChecksum = first
        badChecksum[badChecksum.count - 8] ^= 1
        for damaged in [Data(), first.dropLast(), first + Data("junk".utf8), badChecksum] {
            #expect(throws: PullError.self) { try unpack(Data(damaged)) }
        }
    }

    @Test("a hostile image installs nothing", .timeLimit(hangLimit), arguments: [false, true])
    func hostilePull(legacy: Bool) async throws {
        let scratch = try Scratch()
        let registry = FakeRegistry()
        let client = scratch.registry(registry.host)
        let disk = Data(repeating: 7, count: 4 * Self.block)
        try await push(client, scratch.vm(disk: disk), chunkSizeMb: 64, legacy: legacy)

        // The same layers, with labels that state a small disk.
        let (manifest, _) = try await client.fetchManifest(
            repository: "org/img", tag: "latest", token: "")
        let layers = manifest.layers.map { layer in
            Layer(
                mediaType: layer.mediaType, digest: layer.digest, size: layer.size,
                annotations: layer.annotations?.mapValues { $0 == "\(disk.count)" ? "4096" : $0 })
        }
        let body = try JSONEncoder().encode(
            Manifest(
                layers: layers, config: manifest.config, mediaType: manifest.mediaType,
                schemaVersion: 2,
                annotations: manifest.annotations?.mapValues {
                    $0 == "\(disk.count)" ? "4096" : $0
                }))
        try await client.pushManifest(
            repository: "org/img", tag: "hostile", manifest: body, token: "t")
        let storage = try scratch.directory("storage")
        do {
            _ = try await client.pull(image: "img:hostile", name: "vm", locationName: storage.path)
            Issue.record("Installed an image that unpacks to more than it states")
        } catch PullError.incompleteImage(let reason) {
            #expect(reason == "a disk layer unpacks to more than 4096 bytes")
        }
        #expect(!FileManager.default.fileExists(atPath: storage.path + "/vm"))
    }
}

// MARK: - Signed URLs stay out of errors

struct SignedURLRedactionTests {
    private static let query = "X-Goog-Signature=SIGNATURE&X-Goog-Credential=CREDENTIAL"

    private func requireRedacted(_ error: any Error, sourceLocation: SourceLocation = #_sourceLocation) {
        var dumped = ""
        dump(error, to: &dumped)
        let texts = [
            "\(error)", String(reflecting: error), error.localizedDescription, dumped,
            "\((error as NSError).userInfo)",
        ]
        for text in texts {
            #expect(!text.contains("SIGNATURE"), sourceLocation: sourceLocation)
            #expect(!text.contains("CREDENTIAL"), sourceLocation: sourceLocation)
        }
    }

    enum Failure: CaseIterable, Sendable { case status, transport, apiBody, unusableURL }

    @Test("a failed GCS download", arguments: Failure.allCases)
    func download(failure: Failure) async throws {
        let scratch = try Scratch()
        let host = ScriptedServer.host { request, _ in
            let url = request.url!
            let signed = "https://\(url.host!)/bucket/image?\(Self.query)"
            if url.path.hasPrefix("/v1/") {
                if failure == .apiBody { return .reply(500, [:], json(["error": "no \(signed)"])) }
                return .reply(
                    200, [:],
                    json([
                        "download_url": failure == .unusableURL ? "bucket/image?\(Self.query)" : signed,
                        "expires_in": 60, "size_bytes": 1, "checksum_sha256": "x",
                    ]))
            }
            return failure == .status ? .reply(403) : .failure(.networkConnectionLost)
        }
        do {
            _ = try await scratch.gcs(host).pull(
                image: "img:latest", name: "vm", locationName: scratch.directory("s").path)
            Issue.record("The download succeeded")
        } catch {
            requireRedacted(error)
            if failure == .status { #expect("\(error)".contains("/bucket/image")) }
            if failure == .transport {
                #expect((error as? URLError)?.code == .networkConnectionLost)
            }
        }
    }

    @Test("a failed GCS upload", arguments: [Failure.status, .transport, .unusableURL])
    func upload(failure: Failure) async throws {
        let scratch = try Scratch()
        let host = ScriptedServer.host { request, _ in
            let url = request.url!
            if request.httpMethod == "PUT" {
                return failure == .status ? .reply(403) : .failure(.networkConnectionLost)
            }
            if url.path.contains("/part/") {
                let base = failure == .unusableURL ? "" : "https://\(url.host!)/"
                return .reply(200, [:], json(["upload_url": "\(base)bucket/part?\(Self.query)"]))
            }
            return .reply(200, [:], json(["upload_id": "id"]))
        }
        do {
            try await push(scratch.gcs(host), scratch.vm(disk: Data("disk".utf8)))
            Issue.record("The upload succeeded")
        } catch { requireRedacted(error) }
    }

    @Test("a failed OCI layer download or upload")
    func layers() async throws {
        let scratch = try Scratch()
        let host = ScriptedServer.host { request, _ in
            switch request.httpMethod {
            case "HEAD": return .reply(404)
            case "POST": return .reply(202, ["Location": "/upload?\(Self.query)"])
            default: return .failure(.networkConnectionLost)
            }
        }
        let client = scratch.registry(host)
        do {
            _ = try await client.uploadBlobFromData(
                repository: "org/img", data: Data("x".utf8), token: "t")
            Issue.record("The upload succeeded")
        } catch { requireRedacted(error) }

        let request = URLRequest(url: URL(string: "https://\(host)/blob?\(Self.query)")!)
        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [ScriptedServer.self]
        do {
            _ = try await LayerDownload.run(
                request: request, configuration: configuration,
                to: scratch.root.appendingPathComponent("blob"), onBytes: { _, _ in })
            Issue.record("The download succeeded")
        } catch { requireRedacted(error) }
    }

    @Test("text keeps everything but the credentials", arguments: [
        ("https://h.test/b/o?sig=S&x=1", "https://h.test/b/o"),
        ("https://u:p@h.test/b#f", "https://h.test/b"),
        (#"{"e":"at https://h.test/b?sig=S","n":1}"#, #"{"e":"at https://h.test/b","n":1}"#),
        (#"{"e":"https:\/\/h.test\/b?sig=S"}"#, #"{"e":"https:\/\/h.test\/b"}"#),
        ("what? no URL here", "what? no URL here"),
        ("a https://a.test/?q=1 b https://b.test/x?q=2 c", "a https://a.test/ b https://b.test/x c"),
    ])
    func text(input: String, expected: String) {
        #expect(RegistryURL.redactingURLs(in: input) == expected)
    }
}
