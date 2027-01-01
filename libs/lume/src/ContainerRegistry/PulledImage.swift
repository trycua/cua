import CryptoKit
import Darwin
import Foundation

/// The one check every pulled image passes before it becomes a VM or replaces one.
enum PulledImage {
    /// Installs the image unpacked in `staged` as `vm`, or throws and leaves
    /// any existing VM as it was. Every image format installs through here.
    static func install(
        _ staged: URL, as vm: VMDirectory, diskSize: UInt64?, replacing: Bool
    ) throws {
        try requireComplete(staged, diskSize: diskSize)
        try resetNetwork(staged)
        try Task.checkCancellation()
        try vm.install(staged, replacing: replacing)
    }

    /// Gives the VM NAT networking, whatever the image's configuration asks
    /// for. Bridged networking puts the guest on the host's LAN and gateway
    /// networking connects it to a socket on the host, so only the user of
    /// this Mac chooses them, never the image's publisher.
    private static func resetNetwork(_ directory: URL) throws {
        let staged = VMDirectory(Path(directory.path))
        var config = try staged.loadConfig()
        if config.networkMode != .nat {
            Logger.info(
                "Ignoring the network mode the image asks for; the VM uses NAT",
                metadata: ["requested": config.networkMode.description])
        }
        config.setNetworkMode(.nat)
        try staged.saveConfig(config)
    }

    /// Throws unless `directory` holds a VM that can run: a readable
    /// `config.json`, `nvram.bin` and a disk of exactly `diskSize` bytes.
    /// `diskSize` is nil only for an image that is one verified archive.
    static func requireComplete(_ directory: URL, diskSize: UInt64?) throws {
        let staged = VMDirectory(Path(directory.path))
        _ = try requireFile(staged.configPath)
        guard (try? staged.loadConfig()) != nil else {
            throw PullError.incompleteImage("its config.json is not a VM configuration")
        }
        // macOS and Linux guests both boot from it, and Lume runs no VM without it.
        _ = try requireFile(staged.nvramPath)
        let actual = try requireFile(staged.diskPath)
        if let diskSize, actual != diskSize {
            throw PullError.incompleteImage("disk.img has \(actual) bytes instead of \(diskSize)")
        }
    }

    private static func requireFile(_ path: Path) throws -> UInt64 {
        var info = stat()
        guard lstat(path.path, &info) == 0 else {
            throw PullError.incompleteImage("\(path.name) is missing")
        }
        guard info.st_mode & S_IFMT == S_IFREG, info.st_size > 0 else {
            throw PullError.incompleteImage("\(path.name) is empty or not a file")
        }
        return UInt64(info.st_size)
    }

    /// The sha256 digest of the manifest `body`, computed from the bytes the
    /// registry sent. Throws unless they match each digest in `stated`: the
    /// one the request named and the one the registry's answer claims.
    static func manifestDigest(of body: Data, stated: [String]) throws -> String {
        let computed = "sha256:" + hex(SHA256.hash(data: body))
        for digest in stated {
            try OCIReference.validateDigest(digest)
            let actual =
                digest.hasPrefix("sha512:") ? "sha512:" + hex(SHA512.hash(data: body)) : computed
            guard actual == digest else {
                throw PullError.manifestVerificationFailed(expected: digest, actual: actual)
            }
        }
        return computed
    }

    private static func hex(_ digest: some Sequence<UInt8>) -> String {
        digest.map { String(format: "%02x", $0) }.joined()
    }

    /// Throws unless the file has the digest a manifest gives for it.
    static func requireDigest(_ digest: String, of file: URL) throws {
        try OCIReference.validateDigest(digest)
        let algorithm = digest.prefix { $0 != ":" }
        let actual: String
        switch algorithm {
        case "sha256": actual = try hash(of: file, with: SHA256.self)
        case "sha512": actual = try hash(of: file, with: SHA512.self)
        default: throw PullError.invalidDigest(digest)
        }
        guard "\(algorithm):\(actual)" == digest else {
            throw PullError.layerVerificationFailed(
                expected: digest, actual: "\(algorithm):\(actual)")
        }
    }

    /// Hashes in chunks: disk layers can be many gigabytes.
    static func hash<H: HashFunction>(of file: URL, with _: H.Type) throws -> String {
        let handle = try FileHandle(forReadingFrom: file)
        defer { try? handle.close() }
        var hasher = H()
        while try autoreleasepool(invoking: {
            guard let data = try handle.read(upToCount: 4 * 1024 * 1024), !data.isEmpty else {
                return false
            }
            hasher.update(data: data)
            return true
        }) {}
        return hex(hasher.finalize())
    }
}

/// Where the disk layers of an OCI image go, checked before anything downloads.
struct OCIDiskLayout {
    let layers: [Layer]
    let offsets: [UInt64]
    let totalSize: UInt64

    static let sizeAnnotation = "org.trycua.lume.content.uncompressed-size"
    static let vmDiskSizeAnnotation = "org.trycua.lume.disk-size"
    static let totalSizeAnnotation = "org.trycua.lume.total-uncompressed-size"

    init(_ manifest: Manifest) throws {
        func number(_ layer: Layer, _ key: String) throws -> UInt64? {
            guard let text = layer.annotations?[key] else { return nil }
            guard let value = UInt64(text) else {
                throw PullError.incompleteImage("a disk layer has an invalid \(key)")
            }
            return value
        }

        let disks = try manifest.layers.filter { $0.mediaType == OCIMediaType.disk }
            .map { (layer: $0, part: try number($0, OCIAnnotation.partNumber)) }
            .sorted { ($0.part ?? 0) < ($1.part ?? 0) }
        layers = disks.map(\.layer)
        guard !layers.isEmpty else { throw PullError.incompleteImage("it has no disk layer") }
        for layer in layers {
            if let total = try number(layer, OCIAnnotation.partTotal), total != layers.count {
                throw PullError.incompleteImage("it has \(layers.count) of \(total) disk layers")
            }
        }

        let stated = try layers.map { try number($0, Self.sizeAnnotation) }
        let sizes = stated.compactMap { $0 }
        let everySizeStated = sizes.count == layers.count
        var sum: UInt64 = 0
        var starts: [UInt64] = []
        for size in sizes {
            starts.append(sum)
            let (next, overflow) = sum.addingReportingOverflow(size)
            guard !overflow else { throw PullError.incompleteImage("its disk layers are too large") }
            sum = next
        }

        if let text = manifest.annotations?[Self.totalSizeAnnotation] {
            guard let total = UInt64(text) else {
                throw PullError.incompleteImage("it has an invalid \(Self.totalSizeAnnotation)")
            }
            totalSize = total
        } else if everySizeStated {
            totalSize = sum
        } else if layers.count == 1,
            let size = manifest.annotations?[Self.vmDiskSizeAnnotation].flatMap(UInt64.init)
        {
            totalSize = size
        } else {
            throw PullError.incompleteImage("it does not state the size of its disk")
        }
        guard totalSize > 0, totalSize <= UInt64(Int64.max) else {
            throw PullError.incompleteImage("it states a disk of \(totalSize) bytes")
        }

        let statedOffsets = try layers.compactMap { try number($0, OCIAnnotation.partOffset) }
        if statedOffsets.count == layers.count {
            offsets = statedOffsets
        } else if statedOffsets.isEmpty, layers.count == 1 {
            offsets = [0]
        } else if statedOffsets.isEmpty, everySizeStated {
            offsets = starts
        } else {
            throw PullError.incompleteImage("it does not state where its disk layers go")
        }
        guard offsets.allSatisfy({ $0 < totalSize }) else {
            throw PullError.incompleteImage("a disk layer starts past the disk")
        }
        if everySizeStated { try requireCoverage(sizes) }
    }

    /// The unpacked size a disk layer's label states.
    static func declaredSize(of layer: Layer) -> UInt64? {
        layer.annotations?[sizeAnnotation].flatMap(UInt64.init)
    }

    /// Throws unless disk layers of these unpacked sizes fill the disk exactly.
    func requireCoverage(_ unpacked: [UInt64]) throws {
        let spans = zip(offsets, unpacked).map { (offset: $0, size: $1) }
        for span in spans where span.offset.addingReportingOverflow(span.size).overflow {
            throw PullError.incompleteImage("a disk layer ends past the disk")
        }
        if let gap = diskChunkCoverageGap(spans, total: totalSize) {
            throw PullError.incompleteImage(gap)
        }
    }
}

/// Holds one entry of the image cache for this process while it is in use.
///
/// The kernel drops the lock when the process ends, so a crash leaves nothing
/// to clean up. The lock file stays: removing it would let two processes lock
/// two different files for the same entry.
final class ImageCacheLock: Sendable {
    /// Next to the entries. No organization name can start with a dot.
    static let directoryName = ".locks"
    private let descriptor: Int32

    private init(descriptor: Int32) { self.descriptor = descriptor }
    deinit { close(descriptor) }

    /// The lock for `entry`, or nil while another pull holds it.
    static func tryAcquire(entry: URL, in cache: URL) throws -> ImageCacheLock? {
        // The whole path below the cache names the lock: an organization can have
        // several parts, and `a/team` and `b/team` are not the same one.
        let organization = entry.deletingLastPathComponent().pathComponents
            .dropFirst(cache.pathComponents.count)
        let locks = organization.reduce(cache.appendingPathComponent(directoryName)) {
            $0.appendingPathComponent($1)
        }
        try FileManager.default.createDirectory(at: locks, withIntermediateDirectories: true)
        let path = locks.appendingPathComponent(entry.lastPathComponent + ".lock").path
        let descriptor = open(path, O_RDWR | O_CREAT | O_CLOEXEC | O_NOFOLLOW, 0o600)
        guard descriptor >= 0 else { throw lockError(path) }
        while flock(descriptor, LOCK_EX | LOCK_NB) != 0 {
            if errno == EINTR { continue }
            let busy = errno == EWOULDBLOCK
            let error = lockError(path)
            close(descriptor)
            if busy { return nil }
            throw error
        }
        return ImageCacheLock(descriptor: descriptor)
    }

    /// Waits until no other pull uses `entry`. Cancelling the task ends the wait.
    static func acquire(entry: URL, in cache: URL) async throws -> ImageCacheLock {
        var waited = false
        while true {
            try Task.checkCancellation()
            if let lock = try tryAcquire(entry: entry, in: cache) { return lock }
            if !waited {
                waited = true
                Logger.info("Another pull is using this image; waiting for it to finish")
            }
            try await Task.sleep(nanoseconds: 250_000_000)
        }
    }

    private static func lockError(_ path: String) -> Error {
        POSIXError(
            POSIXErrorCode(rawValue: errno) ?? .EIO, userInfo: [NSFilePathErrorKey: path])
    }
}

/// Removes every cached image that no pull is using. Returns how many it kept.
func pruneImageCache(at cache: URL) throws -> Int {
    let fm = FileManager.default

    // Does not follow a symbolic link. A pull may remove its own files meanwhile.
    func isDirectory(_ url: URL) -> Bool {
        (try? url.resourceValues(forKeys: [.isDirectoryKey]))?.isDirectory == true
    }

    /// Prunes one part of an organization's name, which can hold entries and
    /// further parts. Entries hold files only.
    func prune(_ directory: URL) throws -> Int {
        var kept = 0
        for name in try fm.contentsOfDirectory(atPath: directory.path) {
            let entry = directory.appendingPathComponent(name)
            let contents = isDirectory(entry) ? try? fm.contentsOfDirectory(atPath: entry.path) : nil
            if contents?.contains(where: { isDirectory(entry.appendingPathComponent($0)) }) == true {
                kept += try prune(entry)
                continue
            }
            guard let lock = try ImageCacheLock.tryAcquire(entry: entry, in: cache) else {
                kept += 1
                continue
            }
            try withExtendedLifetime(lock) {
                if contents?.isEmpty == true {
                    // Perhaps a part of a name, in which a pull may have made its
                    // entry by now: then this fails and leaves it.
                    _ = rmdir(entry.path)
                } else {
                    try fm.removeItem(at: entry)
                }
            }
        }
        return kept
    }

    var kept = 0
    for organization in try fm.contentsOfDirectory(atPath: cache.path)
    where organization != ImageCacheLock.directoryName {
        let directory = cache.appendingPathComponent(organization)
        var isDirectory: ObjCBool = false
        guard fm.fileExists(atPath: directory.path, isDirectory: &isDirectory), isDirectory.boolValue
        else {
            try fm.removeItem(at: directory)
            continue
        }
        kept += try prune(directory)
    }
    return kept
}
