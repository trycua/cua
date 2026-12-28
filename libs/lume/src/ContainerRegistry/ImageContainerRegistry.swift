import ArgumentParser
import CZlib
import CommonCrypto
import Compression
import CryptoKit
import Darwin
import Foundation
import Swift

// Extension to calculate SHA256 hash
extension Data {
    func sha256String() -> String {
        let hash = self.withUnsafeBytes { (bytes: UnsafeRawBufferPointer) -> [UInt8] in
            var hash = [UInt8](repeating: 0, count: Int(CC_SHA256_DIGEST_LENGTH))
            CC_SHA256(bytes.baseAddress, CC_LONG(self.count), &hash)
            return hash
        }
        return hash.map { String(format: "%02x", $0) }.joined()
    }
}

/// Streaming SHA256 of a file.
func sha256OfFile(at url: URL) throws -> String {
    try PulledImage.hash(of: url, with: SHA256.self)
}

private let sparseHoleGranularityBytes = 4 * 1024 * 1024
private let sparseZeroChunk = Data(count: sparseHoleGranularityBytes)

/// Gunzip-decompress a chunk and write it sparsely into an output file handle,
/// skipping zero-filled 4 MiB blocks to create holes in the sparse file.
func gunzipChunkAndWriteSparse(
    inputPath: URL, outputHandle: FileHandle, startOffset: UInt64
) throws -> UInt64 {
    try gunzipChunkAndWriteSparse(
        inputPath: inputPath, outputHandle: outputHandle, startOffsets: [startOffset])
}

/// Decompresses a gzip blob once and writes it sparsely at every offset in
/// `startOffsets` (a blob that several disk parts share, such as an all-zero
/// chunk). Returns the decompressed size of the blob.
func gunzipChunkAndWriteSparse(
    inputPath: URL, outputHandle: FileHandle, startOffsets: [UInt64]
) throws -> UInt64 {
    guard FileManager.default.fileExists(atPath: inputPath.path) else {
        throw PullError.layerDownloadFailed(inputPath.lastPathComponent)
    }

    // Apple's Compression framework (.zlib) only handles raw DEFLATE, not
    // gzip headers, so stream through the system gunzip executable first.
    let decompressedPath = inputPath.appendingPathExtension("raw")
    defer { try? FileManager.default.removeItem(at: decompressedPath) }

    FileManager.default.createFile(atPath: decompressedPath.path, contents: nil)
    let tempHandle = try FileHandle(forWritingTo: decompressedPath)
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/usr/bin/gunzip")
    process.arguments = ["-c", inputPath.path]
    process.standardOutput = tempHandle
    try process.run()
    // Poll instead of waitUntilExit so a cancelled pull stops gunzip at once.
    while process.isRunning {
        if Task.isCancelled {
            process.terminate()
            process.waitUntilExit()
            try? tempHandle.close()
            throw CancellationError()
        }
        usleep(20_000)
    }
    try tempHandle.close()

    if Task.isCancelled { throw CancellationError() }
    guard process.terminationStatus == 0 else {
        throw PullError.layerDownloadFailed(inputPath.lastPathComponent)
    }

    return try writeFileSparse(decompressedPath, to: outputHandle, startOffsets: startOffsets)
}

func writeFileSparse(
    _ url: URL, to outputHandle: FileHandle, startOffsets: [UInt64]
) throws -> UInt64 {
    let readHandle = try FileHandle(forReadingFrom: url)
    defer { try? readHandle.close() }

    let blockSize = sparseHoleGranularityBytes

    // One offset: stream the blob once, skipping all-zero blocks.
    if startOffsets.count == 1 {
        var currentWriteOffset = startOffsets[0]
        var totalDecompressedBytes: UInt64 = 0
        while true {
            // A cancelled pull stops between blocks instead of finishing the chunk.
            if Task.isCancelled { throw CancellationError() }
            let written: Int = try autoreleasepool {
                let data = readHandle.readData(ofLength: blockSize)
                if data.isEmpty { return 0 }
                if !(data.count == blockSize && data == sparseZeroChunk) {
                    try outputHandle.seek(toOffset: currentWriteOffset)
                    try outputHandle.write(contentsOf: data)
                }
                return data.count
            }
            if written == 0 { break }
            currentWriteOffset += UInt64(written)
            totalDecompressedBytes += UInt64(written)
        }
        return totalDecompressedBytes
    }

    // Several offsets: find the blocks that hold data once, then write only
    // those at each offset. A shared all-zero blob (common in disk images)
    // then costs one scan instead of one full pass per offset.
    var dataBlocks: [UInt64] = []
    var totalDecompressedBytes: UInt64 = 0
    while true {
        if Task.isCancelled { throw CancellationError() }
        let count: Int = autoreleasepool {
            let data = readHandle.readData(ofLength: blockSize)
            if data.isEmpty { return 0 }
            if !(data.count == blockSize && data == sparseZeroChunk) {
                dataBlocks.append(totalDecompressedBytes)
            }
            return data.count
        }
        if count == 0 { break }
        totalDecompressedBytes += UInt64(count)
    }
    for startOffset in startOffsets {
        for blockOffset in dataBlocks {
            if Task.isCancelled { throw CancellationError() }
            try autoreleasepool {
                try readHandle.seek(toOffset: blockOffset)
                let data = readHandle.readData(ofLength: blockSize)
                try outputHandle.seek(toOffset: startOffset + blockOffset)
                try outputHandle.write(contentsOf: data)
            }
        }
    }

    return totalDecompressedBytes
}

// Push-related errors
enum PushError: Error {
    case uploadInitiationFailed
    case blobUploadFailed
    case manifestPushFailed
    case authenticationFailed
    case missingToken
    case invalidURL
    case lz4NotFound  // Added error case
    case invalidMediaType  // Added during part refactoring
    case missingUncompressedSizeAnnotation  // Added for sparse file handling
    case fileCreationFailed(String)  // Added for sparse file handling
    case reassemblySetupFailed(path: String, underlyingError: Error?)  // Added for sparse file handling
    case missingPart(Int)  // Added for sparse file handling
    case layerDownloadFailed(String)  // Added for download retries
    case manifestFetchFailed  // Added for manifest fetching
    case insufficientPermissions(String)  // Added for permission issues
}

// Define a specific error type for when no underlying error exists
struct NoSpecificUnderlyingError: Error, CustomStringConvertible {
    var description: String { "No specific underlying error was provided." }
}

struct ChunkMetadata: Codable {
    let uncompressedDigest: String
    let uncompressedSize: UInt64
    let compressedDigest: String
    let compressedSize: Int
}

// Define struct to decode relevant parts of config.json
struct OCIManifestLayer {
    let mediaType: String
    let size: Int
    let digest: String
    let uncompressedSize: UInt64?
    let uncompressedContentDigest: String?

    init(
        mediaType: String, size: Int, digest: String, uncompressedSize: UInt64? = nil,
        uncompressedContentDigest: String? = nil
    ) {
        self.mediaType = mediaType
        self.size = size
        self.digest = digest
        self.uncompressedSize = uncompressedSize
        self.uncompressedContentDigest = uncompressedContentDigest
    }
}

struct OCIConfig: Codable {
    struct Annotations: Codable {
        let uncompressedSize: String?  // Use optional String

        enum CodingKeys: String, CodingKey {
            case uncompressedSize = "com.trycua.lume.disk.uncompressed_size"
        }
    }
    let annotations: Annotations?  // Optional annotations
}

struct Layer: Codable, Equatable, Sendable {
    let mediaType: String
    let digest: String
    let size: Int
    let annotations: [String: String]?
}

struct OCIChunkReference: Equatable, Sendable {
    let index: Int
    let offset: UInt64
}

struct OCIChunkGroup: Equatable, Sendable {
    let layer: Layer
    var references: [OCIChunkReference]
}

/// Groups logical disk parts by their shared OCI blob while preserving the
/// order in which each unique digest first appears in the manifest.
func groupOCIChunksByDigest(_ layers: [Layer], offsets: [UInt64]) -> [OCIChunkGroup] {
    var groups: [OCIChunkGroup] = []
    var groupIndexByDigest: [String: Int] = [:]

    for (index, layer) in layers.enumerated() {
        let reference = OCIChunkReference(index: index, offset: offsets[index])
        if let groupIndex = groupIndexByDigest[layer.digest] {
            groups[groupIndex].references.append(reference)
        } else {
            groupIndexByDigest[layer.digest] = groups.count
            groups.append(OCIChunkGroup(layer: layer, references: [reference]))
        }
    }

    return groups
}

func uniqueLayersByDigest(_ layers: [Layer]) -> [Layer] {
    var seenDigests: Swift.Set<String> = []
    return layers.filter { seenDigests.insert($0.digest).inserted }
}

struct Manifest: Codable {
    let layers: [Layer]
    let config: Layer?
    let mediaType: String
    let schemaVersion: Int
    let annotations: [String: String]?
}

// MARK: - OCI-Compliant Format (kubelet-compatible)

enum ImageFormat {
    case oci     // kubelet-compatible: single gzip-compressed disk, trycua media types
    case legacy  // Lume legacy: LZ4-chunked disk, trycua media types
}

/// Media type constants for the OCI image format.
enum OCIMediaType {
    static let config = "application/vnd.trycua.lume.config.v1+json"
    static let disk   = "application/vnd.trycua.lume.disk.v1"
    static let nvram  = "application/vnd.trycua.lume.nvram.v1"
    /// What `nvram` was called in the first images of this format. Same content.
    static let formerNvram = "application/vnd.trycua.lume.aux.v1"
    static let standardTarLayer = "application/vnd.oci.image.layer.v1.tar"

    static func detect(_ manifest: Manifest) -> ImageFormat {
        let hasOCIDisk = manifest.layers.contains { $0.mediaType == disk }
        let hasOCIConfig = manifest.config?.mediaType == config
        return (hasOCIDisk || hasOCIConfig) ? .oci : .legacy
    }

    static func rawDiskPart(_ layer: Layer) -> (number: Int, total: Int)? {
        let fields = layer.mediaType.lowercased().split(separator: ";").map {
            $0.trimmingCharacters(in: .whitespaces)
        }
        guard fields.first == standardTarLayer,
            layer.annotations?["org.opencontainers.image.title"]?.hasPrefix("disk.img.part.")
                == true
        else {
            return nil
        }
        var parameters: [String: Int] = [:]
        for field in fields.dropFirst() {
            let pair = field.split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false)
                .map { $0.trimmingCharacters(in: .whitespaces) }
            guard pair.count == 2, !pair[0].isEmpty else { return (0, 0) }
            parameters[pair[0]] = Int(pair[1])
        }
        return (parameters["part.number"] ?? 0, parameters["part.total"] ?? 0)
    }

    static func validateRawDiskParts(_ manifest: Manifest) throws {
        let parts = manifest.layers.compactMap(rawDiskPart)
        guard !parts.isEmpty else { return }
        guard parts.map({ $0.number }).sorted() == Array(1...parts.count),
            parts.allSatisfy({ $0.total == parts.count }),
            !manifest.layers.contains(where: { $0.mediaType == "application/octet-stream+lz4" })
        else {
            throw PullError.reassemblyFailed(
                "raw OCI disk parts must be numbered 1...part.total without LZ4 parts")
        }
    }
}

/// Annotation keys for multi-layer chunked disk images.
enum OCIAnnotation {
    static let partNumber = "org.trycua.lume.part.number"
    static let partTotal  = "org.trycua.lume.part.total"
    static let partOffset = "org.trycua.lume.part.offset"
    static let chunkSize  = "org.trycua.lume.chunk.size"
}

/// Where chunked disk layers fail to cover a disk of `total` bytes: the first
/// gap or overlap (chunks as `(offset, size)`), or nil when they tile it
/// exactly. A push that lost chunks published a manifest whose layers leave
/// holes; reassembling it leaves those ranges zero and the guest's file
/// system corrupt, so pull refuses it and push never writes one.
func diskChunkCoverageGap(_ chunks: [(offset: UInt64, size: UInt64)], total: UInt64) -> String? {
    var next: UInt64 = 0
    for chunk in chunks.sorted(by: { $0.offset < $1.offset }) {
        if chunk.offset > next {
            return "bytes \(next)..<\(chunk.offset) are in no disk layer"
        }
        if chunk.offset < next {
            return "disk layers overlap at byte \(chunk.offset)"
        }
        next = chunk.offset + chunk.size
    }
    if next < total {
        return "bytes \(next)..<\(total) are in no disk layer"
    }
    if next > total {
        return "disk layers end at byte \(next), past the disk's \(total) bytes"
    }
    return nil
}

/// Holds per-chunk upload results for manifest construction.
struct DiskChunkDescriptor {
    let partNumber: Int
    let compressedDigest: String
    let compressedSize: Int
    let uncompressedDigest: String
    let uncompressedSize: UInt64
    let diskOffset: UInt64
}

/// OCI config JSON structure for lume VM images.
struct LumeOCIConfig: Codable {
    let mediatype: String?
    let os: String
    let hardwareModel: String
    let machineIdentifier: String
    let storage: [LumeStorageItem]?
}

struct LumeStorageItem: Codable {
    let mediatype: String
    let file: String
}

struct RepositoryTag: Codable {
    let name: String
    let tags: [String]
}

struct RepositoryList: Codable {
    let repositories: [String]
}

struct RepositoryTags: Codable {
    let name: String
    let tags: [String]
}

struct CachedImage {
    let repository: String
    let imageId: String
    let manifestId: String
}

struct ImageMetadata: Codable {
    let image: String
    let manifestId: String
    let timestamp: Date
}

actor TaskCounter {
    private var count: Int = 0

    func increment() { count += 1 }
    func decrement() { count -= 1 }
    func current() -> Int { count }
}

class ImageContainerRegistry: ImageRegistry, @unchecked Sendable {
    private let registry: String
    private let organization: String
    private let username: String?
    private let password: String?
    private let downloadProgress = ProgressTracker()  // Renamed for clarity
    private let uploadProgress = UploadProgressTracker()  // Added upload tracker
    private let cacheDirectory: URL
    private let downloadLock = NSLock()
    private var activeDownloads: [String] = []
    private let cachingEnabled: Bool
    /// Extra URLProtocol classes for registry requests (tests serve them locally).
    var urlProtocolClasses: [AnyClass]? = nil
    /// Where the GitHub credentials for ghcr.io are read from.
    var environment = ProcessInfo.processInfo.environment
    /// Base delay in seconds between layer download retries.
    var retryBaseDelay: Double = 2
    /// Part of the hidden name a layer has while it is being copied into the cache.
    static let cacheStagingMarker = ".partial-"
    /// The assembled disk of an older-format image in its cache entry, and its size.
    static let assembledDiskName = "disk.img.reassembled"
    static let assembledDiskSizeName = "disk.img.reassembled.size"

    // Constants for zero-skipping write logic
    private static let holeGranularityBytes = 4 * 1024 * 1024  // 4MB block size for checking zeros
    private static let zeroChunk = Data(count: holeGranularityBytes)

    init(registry: String, organization: String, username: String? = nil, password: String? = nil) {
        self.registry = registry
        self.organization = organization
        self.username = username
        self.password = password

        // Get cache directory from settings
        let cacheDir = SettingsManager.shared.getCacheDirectory()
        let expandedCacheDir = (cacheDir as NSString).expandingTildeInPath
        self.cacheDirectory = URL(fileURLWithPath: expandedCacheDir)
            .appendingPathComponent("ghcr")

        // Get caching enabled setting
        self.cachingEnabled = SettingsManager.shared.isCachingEnabled()

        try? FileManager.default.createDirectory(
            at: cacheDirectory, withIntermediateDirectories: true)

        // Create organization directory
        let orgDir = cacheDirectory.appendingPathComponent(organization)
        try? FileManager.default.createDirectory(at: orgDir, withIntermediateDirectories: true)
    }

    /// Creates a registry client with an explicit cache (tests).
    init(
        registry: String, organization: String, cacheDirectory: URL, cachingEnabled: Bool,
        username: String? = nil, password: String? = nil
    ) {
        self.registry = registry
        self.organization = organization
        self.username = username
        self.password = password
        self.cacheDirectory = cacheDirectory
        self.cachingEnabled = cachingEnabled
    }

    private func getManifestIdentifier(_ manifest: Manifest, manifestDigest: String) -> String {
        // Use the manifest's own digest as the identifier
        return manifestDigest.replacingOccurrences(of: ":", with: "_")
    }

    private func getShortImageId(_ digest: String) -> String {
        // Take first 12 characters of the digest after removing the "sha256:" prefix
        let id = digest.replacingOccurrences(of: "sha256:", with: "")
        return String(id.prefix(12))
    }

    private func getImageCacheDirectory(manifestId: String) -> URL {
        return
            cacheDirectory
            .appendingPathComponent(organization)
            .appendingPathComponent(manifestId)
    }

    private func getCachedManifestPath(manifestId: String) -> URL {
        return getImageCacheDirectory(manifestId: manifestId).appendingPathComponent(
            "manifest.json")
    }

    func getCachedLayerPath(manifestId: String, digest: String) -> URL {
        return getImageCacheDirectory(manifestId: manifestId).appendingPathComponent(
            digest.replacingOccurrences(of: ":", with: "_"))
    }

    private func setupImageCache(manifestId: String, manifest: Manifest) throws {
        let cacheDir = getImageCacheDirectory(manifestId: manifestId)
        // An earlier pull of this manifest that was cancelled or failed left its
        // verified layers here: keep them so this pull resumes from them.
        if FileManager.default.fileExists(atPath: cacheDir.path),
            let cachedManifest = loadCachedManifest(manifestId: manifestId),
            cachedManifest.layers == manifest.layers
        {
            pruneUnusableCacheFiles(in: cacheDir, manifest: manifest)
            return
        }
        // Remove existing cache if it exists
        if FileManager.default.fileExists(atPath: cacheDir.path) {
            try FileManager.default.removeItem(at: cacheDir)
            // Ensure it's completely removed
            while FileManager.default.fileExists(atPath: cacheDir.path) {
                try? FileManager.default.removeItem(at: cacheDir)
            }
        }
        try FileManager.default.createDirectory(at: cacheDir, withIntermediateDirectories: true)
    }

    /// Removes copies that never finished (staging files) and layer files whose
    /// size does not match the manifest, so only complete layers are reused.
    private func pruneUnusableCacheFiles(in cacheDir: URL, manifest: Manifest) {
        let fm = FileManager.default
        let sizes = Dictionary(
            manifest.layers.map { ($0.digest.replacingOccurrences(of: ":", with: "_"), $0.size) },
            uniquingKeysWith: { first, _ in first })
        guard let names = try? fm.contentsOfDirectory(atPath: cacheDir.path) else { return }
        for name in names {
            let path = cacheDir.appendingPathComponent(name)
            if name.contains(Self.cacheStagingMarker)
                || name == Self.assembledDiskName && !hasAssembledDisk(in: cacheDir)
            {
                try? fm.removeItem(at: path)
            } else if let expected = sizes[name],
                let actual = (try? fm.attributesOfItem(atPath: path.path)[.size] as? NSNumber)?
                    .intValue,
                actual != expected
            {
                try? fm.removeItem(at: path)
            }
        }
    }

    private func loadCachedManifest(manifestId: String) -> Manifest? {
        let manifestPath = getCachedManifestPath(manifestId: manifestId)
        guard let data = try? Data(contentsOf: manifestPath) else { return nil }
        return try? JSONDecoder().decode(Manifest.self, from: data)
    }

    private func validateCache(manifest: Manifest, manifestId: String) -> Bool {
        // Skip cache validation if caching is disabled
        if !cachingEnabled {
            return false
        }

        guard let cachedManifest = loadCachedManifest(manifestId: manifestId),
            cachedManifest.layers == manifest.layers
        else {
            return false
        }
        if hasAssembledDisk(in: getImageCacheDirectory(manifestId: manifestId)) { return true }
        return manifest.layers.allSatisfy {
            $0.mediaType == "application/vnd.oci.empty.v1+json"
                || cachedLayer($0, manifestId: manifestId) != nil
        }
    }

    /// The cached copy of `layer`, when it is there with its full size.
    private func cachedLayer(_ layer: Layer, manifestId: String) -> URL? {
        let path = getCachedLayerPath(manifestId: manifestId, digest: layer.digest)
        return Self.fileSize(path) == UInt64(exactly: layer.size) ? path : nil
    }

    private static func fileSize(_ url: URL) -> UInt64? {
        (try? FileManager.default.attributesOfItem(atPath: url.path)[.size] as? NSNumber)?
            .uint64Value
    }

    /// Whether the cache entry holds an assembled disk that was complete when it
    /// was stored. Earlier versions could cache a disk with missing parts or with
    /// a test pattern in it; those have no size file and are assembled again.
    private func hasAssembledDisk(in cacheDir: URL) -> Bool {
        guard
            let text = try? String(
                contentsOf: cacheDir.appendingPathComponent(Self.assembledDiskSizeName),
                encoding: .utf8),
            let size = UInt64(text)
        else { return false }
        return Self.fileSize(cacheDir.appendingPathComponent(Self.assembledDiskName)) == size
    }

    private func saveManifest(_ manifest: Manifest, manifestId: String) throws {
        // Skip saving manifest if caching is disabled
        if !cachingEnabled {
            return
        }

        let manifestPath = getCachedManifestPath(manifestId: manifestId)
        try JSONEncoder().encode(manifest).write(to: manifestPath)
    }

    func isDownloading(_ digest: String) -> Bool {
        downloadLock.lock()
        defer { downloadLock.unlock() }
        return activeDownloads.contains(digest)
    }

    func markDownloadStarted(_ digest: String) {
        downloadLock.lock()
        if !activeDownloads.contains(digest) {
            activeDownloads.append(digest)
        }
        downloadLock.unlock()
    }

    private func markDownloadComplete(_ digest: String) {
        downloadLock.lock()
        activeDownloads.removeAll { $0 == digest }
        downloadLock.unlock()
    }

    private func waitForExistingDownload(_ digest: String, cachedLayer: URL) async throws {
        while isDownloading(digest) {
            try await Task.sleep(nanoseconds: 1_000_000_000)  // Sleep for 1 second
            if FileManager.default.fileExists(atPath: cachedLayer.path) {
                return  // File is now available
            }
        }
    }

    private func saveImageMetadata(image: String, manifestId: String) throws {
        // Skip saving metadata if caching is disabled
        if !cachingEnabled {
            return
        }

        let metadataPath = getImageCacheDirectory(manifestId: manifestId).appendingPathComponent(
            "metadata.json")
        let metadata = ImageMetadata(
            image: image,
            manifestId: manifestId,
            timestamp: Date()
        )
        try JSONEncoder().encode(metadata).write(to: metadataPath)
    }

    /// Removes the cached versions of `image` other than the current one, except
    /// those another pull is using.
    func cleanupOldVersions(currentManifestId: String, image: String) throws {
        // Skip cleanup if caching is disabled
        if !cachingEnabled {
            return
        }

        Logger.info(
            "Checking for old versions of image to clean up",
            metadata: [
                "image": image,
                "current_manifest_id": currentManifestId,
            ])

        let orgDir = cacheDirectory.appendingPathComponent(organization)
        guard FileManager.default.fileExists(atPath: orgDir.path) else { return }

        let contents = try FileManager.default.contentsOfDirectory(atPath: orgDir.path)
        for item in contents {
            if item == currentManifestId { continue }

            let itemPath = orgDir.appendingPathComponent(item)
            let metadataPath = itemPath.appendingPathComponent("metadata.json")

            if let metadataData = try? Data(contentsOf: metadataPath),
                let metadata = try? JSONDecoder().decode(ImageMetadata.self, from: metadataData)
            {
                if metadata.image == image {
                    // Another pull may be downloading or unpacking this version.
                    guard
                        let lock = try ImageCacheLock.tryAcquire(entry: itemPath, in: cacheDirectory)
                    else {
                        Logger.info(
                            "Keeping an old version of the image that another pull is using",
                            metadata: ["image": image, "manifest_id": item])
                        continue
                    }
                    try withExtendedLifetime(lock) {
                        try FileManager.default.removeItem(at: itemPath)
                    }
                    Logger.info(
                        "Removed old version of image",
                        metadata: [
                            "image": image,
                            "old_manifest_id": item,
                        ])
                }
                continue
            }

            Logger.info(
                "Skipping cleanup check for item without metadata", metadata: ["item": item])
        }
    }

    private func optimizeNetworkSettings() {
        // Set global URLSession configuration properties for better performance
        URLSessionConfiguration.default.httpMaximumConnectionsPerHost = 10
        URLSessionConfiguration.default.httpShouldUsePipelining = true
        URLSessionConfiguration.default.timeoutIntervalForResource = 3600

        // Pre-warm DNS resolution
        let preWarmTask = URLSession.shared.dataTask(with: URL(string: "https://\(self.registry)")!)
        preWarmTask.resume()
    }

    public func pull(
        image: String,
        name: String?,
        locationName: String? = nil,
        force: Bool = false,
        progressHandler: PullProgressHandler? = nil
    ) async throws -> VMDirectory {
        guard !image.isEmpty else {
            throw ValidationError("Image name cannot be empty")
        }

        if let handler = progressHandler {
            await downloadProgress.setProgressHandler(handler)
        }

        let home = Home()

        // Use provided name or derive from image
        let vmName = name ?? image.split(separator: ":").first.map(String.init) ?? ""

        // Determine if locationName is a direct path or a named storage location
        let vmDir: VMDirectory
        if let locationName = locationName,
            locationName.contains("/") || locationName.contains("\\")
        {
            // Direct path
            vmDir = try home.getVMDirectoryFromPath(vmName, storagePath: locationName)
        } else {
            // Named storage or default location
            vmDir = try home.getVMDirectory(vmName, storage: locationName)
        }

        // Check if image is already cached with all required files
        let manifestDigestPath = vmDir.dir.url.appendingPathComponent(".manifest-digest")
        if !force
            && vmDir.exists()
            && vmDir.diskPath.exists()
            && vmDir.nvramPath.exists()
            && vmDir.configPath.exists()
            && FileManager.default.fileExists(atPath: manifestDigestPath.path)
        {
            Logger.info("Image already cached, skipping download")
            return vmDir
        }

        if vmDir.exists() {
            // With force, the existing VM stays until the new one is complete.
            guard force else { throw VMError.alreadyExists(vmName) }
            try vmDir.requireUnused()
        }

        // Optimize network early in the process
        optimizeNetworkSettings()

        // Parse image name and tag
        let components = image.split(separator: ":")
        guard components.count == 2, let tag = components.last else {
            throw ValidationError("Invalid image format. Expected format: name:tag")
        }

        let imageName = String(components.first!)
        let imageTag = String(tag)
        try OCIReference.validateRepository("\(self.organization)/\(imageName)")
        try OCIReference.validateTag(imageTag)

        Logger.debug(
            "Pulling image",
            metadata: [
                "image": image,
                "name": vmName,
                "location": locationName ?? "home",
                "registry": registry,
                "organization": organization,
            ])

        // Get anonymous token
        Logger.debug("Getting registry authentication token")
        let token = try await getToken(
            repository: "\(self.organization)/\(imageName)", scopes: ["pull"])

        // Fetch manifest
        Logger.debug("Fetching Image manifest")
        let (manifest, manifestDigest): (Manifest, String) = try await fetchManifest(
            repository: "\(self.organization)/\(imageName)",
            tag: imageTag,
            token: token
        )

        // Get manifest identifier using the manifest's own digest
        let manifestId = getManifestIdentifier(manifest, manifestDigest: manifestDigest)

        Logger.debug(
            "Pulling image",
            metadata: [
                "repository": imageName,
                "manifest_id": manifestId,
            ])

        // Until the VM is installed, no other pull may change or remove this cache entry.
        let cacheLock = try await ImageCacheLock.acquire(
            entry: getImageCacheDirectory(manifestId: manifestId), in: cacheDirectory)
        defer { withExtendedLifetime(cacheLock) {} }

        // Create temporary directory for the entire VM setup
        let tempVMDir = FileManager.default.temporaryDirectory.appendingPathComponent(
            "lume_vm_\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tempVMDir, withIntermediateDirectories: true)
        defer {
            try? FileManager.default.removeItem(at: tempVMDir)
        }

        // Auto-detect image format from manifest layer media types
        let imageFormat = OCIMediaType.detect(manifest)
        Logger.debug("Detected image format: \(imageFormat == .oci ? "OCI-compliant" : "legacy Lume")")

        // The size the image's disk must have once unpacked.
        let diskSize: UInt64

        // OCI-compliant images bypass the legacy cache/assembly path
        if imageFormat == .oci {
            Logger.debug("Pulling OCI-compliant image")
            diskSize = try await pullOCI(
                manifest: manifest,
                manifestId: manifestId,
                imageName: imageName,
                repository: "\(self.organization)/\(imageName)",
                token: token,
                to: tempVMDir
            )
        } else if cachingEnabled && validateCache(manifest: manifest, manifestId: manifestId) {
            Logger.debug("Using cached version of image")
            diskSize = try await copyFromCache(manifest: manifest, manifestId: manifestId, to: tempVMDir)
        } else {
            // If caching is disabled, log it
            if !cachingEnabled {
                Logger.info("Caching is disabled, downloading fresh copy")
            } else {
                Logger.info("Cache miss or invalid cache, setting up new cache")
            }

            try OCIMediaType.validateRawDiskParts(manifest)

            // Clean up old versions of this repository before setting up new cache if caching is enabled
            if cachingEnabled {
                try cleanupOldVersions(currentManifestId: manifestId, image: imageName)

                // Setup new cache directory
                try setupImageCache(manifestId: manifestId, manifest: manifest)
                // Save new manifest
                try saveManifest(manifest, manifestId: manifestId)

                // Save image metadata
                try saveImageMetadata(
                    image: imageName,
                    manifestId: manifestId
                )
            }

            // Create temporary directory for new downloads
            let tempDownloadDir = FileManager.default.temporaryDirectory.appendingPathComponent(
                UUID().uuidString)
            try FileManager.default.createDirectory(
                at: tempDownloadDir, withIntermediateDirectories: true)
            defer {
                try? FileManager.default.removeItem(at: tempDownloadDir)
            }

            // Set total size and file count
            let totalFiles = manifest.layers.filter {
                $0.mediaType != "application/vnd.oci.empty.v1+json"
            }.count
            let totalSize = manifest.layers.reduce(0) { $0 + Int64($1.size) }
            await downloadProgress.setTotal(totalSize, files: totalFiles)

            Logger.info(
                "Downloading \(totalFiles) layers (\(ProgressFormat.bytes(totalSize)))")

            // Adaptive concurrency based on system capabilities
            let memoryConstrained = determineIfMemoryConstrained()
            let networkQuality = determineNetworkQuality()
            let maxConcurrentTasks = calculateOptimalConcurrency(
                memoryConstrained: memoryConstrained, networkQuality: networkQuality)

            Logger.debug(
                "Using adaptive download configuration: Concurrency=\(maxConcurrentTasks), Memory-optimized=\(memoryConstrained)"
            )

            let counter = TaskCounter()
            var lz4LayerCount = 0  // Count lz4 layers found

            try await withThrowingTaskGroup(of: Int64.self) { group in
                for layer in manifest.layers {
                    if layer.mediaType == "application/vnd.oci.empty.v1+json" {
                        continue
                    }

                    while await counter.current() >= maxConcurrentTasks {
                        _ = try await group.next()
                        await counter.decrement()
                    }

                    // Identify disk parts by media type
                    if layer.mediaType == "application/octet-stream+lz4"
                        || OCIMediaType.rawDiskPart(layer) != nil
                    {
                        // --- Handle LZ4 Disk Part Layer ---
                        lz4LayerCount += 1  // Increment count
                        let currentPartNum = lz4LayerCount  // Use the current count as the logical number for logging

                        let cachedLayer = getCachedLayerPath(
                            manifestId: manifestId, digest: layer.digest)
                        let digest = layer.digest
                        let size = layer.size

                        if memoryConstrained
                            && FileManager.default.fileExists(atPath: cachedLayer.path)
                        {
                            Logger.debug("Using cached disk part \(currentPartNum)")
                            await downloadProgress.addProgress(Int64(size))
                            continue
                        } else {
                            // Download/Copy Path (Task Group)
                            group.addTask { [self] in
                                await counter.increment()
                                if FileManager.default.fileExists(atPath: cachedLayer.path) {
                                    let tempPartURL = tempDownloadDir.appendingPathComponent(
                                        "disk.img.part.\(UUID().uuidString)")
                                    try FileManager.default.copyItem(
                                        at: cachedLayer, to: tempPartURL)
                                    await downloadProgress.addProgress(Int64(size))
                                } else {
                                    let tempPartURL = tempDownloadDir.appendingPathComponent(
                                        "disk.img.part.\(UUID().uuidString)")
                                    if isDownloading(digest) {
                                        try await waitForExistingDownload(
                                            digest, cachedLayer: cachedLayer)
                                        if FileManager.default.fileExists(atPath: cachedLayer.path)
                                        {
                                            try FileManager.default.copyItem(
                                                at: cachedLayer, to: tempPartURL)
                                            await downloadProgress.addProgress(Int64(size))
                                        } else {
                                            markDownloadStarted(digest)
                                            try await self.downloadLayer(
                                                repository: "\(self.organization)/\(imageName)",
                                                digest: digest, mediaType: layer.mediaType,
                                                token: token,
                                                to: tempPartURL, maxRetries: 5,
                                                progress: downloadProgress, manifestId: manifestId
                                            )
                                        }
                                    } else {
                                        markDownloadStarted(digest)
                                        try await self.downloadLayer(
                                            repository: "\(self.organization)/\(imageName)",
                                            digest: digest, mediaType: layer.mediaType,
                                            token: token,
                                            to: tempPartURL, maxRetries: 5,
                                            progress: downloadProgress, manifestId: manifestId
                                        )
                                    }
                                }
                                Logger.debug("Disk part \(currentPartNum) is ready")
                                await counter.decrement()
                                return Int64(size)
                            }
                        }
                    } else {
                        // --- Handle Non-Disk-Part Layer ---
                        let mediaType = layer.mediaType
                        let digest = layer.digest
                        let size = layer.size

                        // Determine output path based on media type
                        let outputURL: URL
                        switch mediaType {
                        case "application/vnd.oci.image.layer.v1.tar",
                            "application/octet-stream+gzip":  // Might be compressed disk.img single file?
                            outputURL = tempDownloadDir.appendingPathComponent("disk.img")
                        case "application/vnd.oci.image.config.v1+json":
                            outputURL = tempDownloadDir.appendingPathComponent("config.json")
                        case "application/octet-stream":  // Could be nvram or uncompressed single disk.img
                            // Heuristic: If a config.json already exists or is expected, assume this is nvram.
                            // This might need refinement if single disk images use octet-stream.
                            if manifest.config != nil {
                                outputURL = tempDownloadDir.appendingPathComponent("nvram.bin")
                            } else {
                                // Assume it's a single-file disk image if no config layer is present
                                outputURL = tempDownloadDir.appendingPathComponent("disk.img")
                            }
                        default:
                            Logger.info("Skipping unsupported layer media type: \(mediaType)")
                            continue  // Skip to the next layer
                        }

                        // Add task to download/copy the non-disk-part layer
                        group.addTask { [self] in
                            await counter.increment()
                            let cachedLayer = getCachedLayerPath(
                                manifestId: manifestId, digest: digest)

                            if FileManager.default.fileExists(atPath: cachedLayer.path) {
                                try FileManager.default.copyItem(at: cachedLayer, to: outputURL)
                                await downloadProgress.addProgress(Int64(size))
                            } else {
                                if isDownloading(digest) {
                                    try await waitForExistingDownload(
                                        digest, cachedLayer: cachedLayer)
                                    if FileManager.default.fileExists(atPath: cachedLayer.path) {
                                        try FileManager.default.copyItem(
                                            at: cachedLayer, to: outputURL)
                                        await downloadProgress.addProgress(Int64(size))
                                        await counter.decrement()  // Decrement before returning
                                        return Int64(size)
                                    }
                                }

                                markDownloadStarted(digest)
                                try await self.downloadLayer(
                                    repository: "\(self.organization)/\(imageName)",
                                    digest: digest, mediaType: mediaType, token: token,
                                    to: outputURL, maxRetries: 5,
                                    progress: downloadProgress, manifestId: manifestId
                                )
                                // Note: downloadLayer handles caching and marking download complete
                            }
                            await counter.decrement()
                            return Int64(size)
                        }
                    }
                }  // End for layer in manifest.layers

                // Wait for remaining tasks
                for try await _ in group {}
            }  // End TaskGroup

            await downloadProgress.finish()

            // The downloads are all in the cache entry; assemble the VM from there.
            diskSize = try await copyFromCache(
                manifest: manifest, manifestId: manifestId, to: tempVMDir)
        }

        // Write manifest digest to mark this as a complete cached image
        try manifestDigest.write(
            to: tempVMDir.appendingPathComponent(".manifest-digest"),
            atomically: true, encoding: .utf8)

        // Log the final destination
        Logger.debug(
            "Moving files to VM directory",
            metadata: [
                "destination": vmDir.dir.path,
                "location": locationName ?? "home",
            ])

        // Nothing is installed, and no existing VM is touched, unless this is complete.
        try PulledImage.install(tempVMDir, as: vmDir, diskSize: diskSize, replacing: force)

        // If caching is disabled, clean up the cache entry
        if !cachingEnabled {
            Logger.debug("Caching disabled - cleaning up temporary cache entry")
            try? cleanupCacheEntry(manifestId: manifestId)
        }

        Logger.debug("Download complete: Files extracted to \(vmDir.dir.path)")
        Logger.debug(
            "Note: Actual disk usage is significantly lower than reported size due to macOS sparse file system"
        )
        Logger.debug(
            "Run 'lume run \(vmName)' to reduce the disk image file size by using macOS sparse file system"
        )
        return vmDir
    }

    // Helper function to clean up a specific cache entry
    private func cleanupCacheEntry(manifestId: String) throws {
        let cacheDir = getImageCacheDirectory(manifestId: manifestId)

        if FileManager.default.fileExists(atPath: cacheDir.path) {
            Logger.info("Removing cache entry for manifest ID: \(manifestId)")
            try FileManager.default.removeItem(at: cacheDir)
        }
    }

    // Function to simulate cache pull behavior for freshly downloaded images
    private func simulateCachePull(tempVMDir: URL) throws {
        Logger.info("Simulating cache pull behavior for freshly downloaded image...")

        // Find disk.img in tempVMDir
        let diskImgPath = tempVMDir.appendingPathComponent("disk.img")
        guard FileManager.default.fileExists(atPath: diskImgPath.path) else {
            Logger.info("No disk.img found to simulate cache pull behavior")
            return
        }

        // Get file attributes and size
        let attributes = try FileManager.default.attributesOfItem(atPath: diskImgPath.path)
        guard let diskSize = attributes[.size] as? UInt64, diskSize > 0 else {
            Logger.error("Could not determine disk.img size for simulation")
            return
        }

        Logger.info("Creating true disk image clone with partition table preserved...")

        // Create backup of original file
        let backupPath = tempVMDir.appendingPathComponent("disk.img.original")
        try FileManager.default.moveItem(at: diskImgPath, to: backupPath)

        // Let's first check if the original image has a partition table
        Logger.info("Checking if source image has a partition table...")
        let checkProcess = Process()
        checkProcess.executableURL = URL(fileURLWithPath: "/usr/bin/hdiutil")
        checkProcess.arguments = ["imageinfo", backupPath.path]

        let checkPipe = Pipe()
        checkProcess.standardOutput = checkPipe

        try checkProcess.run()
        checkProcess.waitUntilExit()

        let checkData = checkPipe.fileHandleForReading.readDataToEndOfFile()
        let checkOutput = String(data: checkData, encoding: .utf8) ?? ""
        Logger.info("Source image info: \(checkOutput)")

        // Try different methods in sequence until one works
        var success = false

        // Method 1: Use hdiutil convert to convert the image while preserving all data
        if !success {
            Logger.info("Trying hdiutil convert...")
            let tempPath = tempVMDir.appendingPathComponent("disk.img.temp")

            let convertProcess = Process()
            convertProcess.executableURL = URL(fileURLWithPath: "/usr/bin/hdiutil")
            convertProcess.arguments = [
                "convert",
                backupPath.path,
                "-format", "UDRO",  // Read-only first to preserve partition table
                "-o", tempPath.path,
            ]

            let convertOutPipe = Pipe()
            let convertErrPipe = Pipe()
            convertProcess.standardOutput = convertOutPipe
            convertProcess.standardError = convertErrPipe

            do {
                try convertProcess.run()
                convertProcess.waitUntilExit()

                let errData = convertErrPipe.fileHandleForReading.readDataToEndOfFile()
                let errOutput = String(data: errData, encoding: .utf8) ?? ""

                if convertProcess.terminationStatus == 0 {
                    Logger.info("hdiutil convert succeeded. Converting to writable format...")
                    // Now convert to writable format
                    let convertBackProcess = Process()
                    convertBackProcess.executableURL = URL(fileURLWithPath: "/usr/bin/hdiutil")
                    convertBackProcess.arguments = [
                        "convert",
                        tempPath.path,
                        "-format", "UDRW",  // Read-write format
                        "-o", diskImgPath.path,
                    ]

                    try convertBackProcess.run()
                    convertBackProcess.waitUntilExit()

                    if convertBackProcess.terminationStatus == 0 {
                        Logger.info(
                            "Successfully converted to writable format with partition table")
                        success = true
                    } else {
                        Logger.error("hdiutil convert to writable format failed")
                    }

                    // Clean up temporary image
                    try? FileManager.default.removeItem(at: tempPath)
                } else {
                    Logger.error("hdiutil convert failed: \(errOutput)")
                }
            } catch {
                Logger.error("Error executing hdiutil convert: \(error)")
            }
        }

        // Method 2: Try direct raw copy method
        if !success {
            Logger.info("Trying direct raw copy with dd...")

            // Create empty file first
            FileManager.default.createFile(atPath: diskImgPath.path, contents: nil)

            let ddProcess = Process()
            ddProcess.executableURL = URL(fileURLWithPath: "/bin/dd")
            ddProcess.arguments = [
                "if=\(backupPath.path)",
                "of=\(diskImgPath.path)",
                "bs=1m",  // Large block size
                "count=81920",  // Ensure we copy everything (80GB+ should be sufficient)
            ]

            let ddErrPipe = Pipe()
            ddProcess.standardError = ddErrPipe

            do {
                try ddProcess.run()
                ddProcess.waitUntilExit()

                let errData = ddErrPipe.fileHandleForReading.readDataToEndOfFile()
                let errOutput = String(data: errData, encoding: .utf8) ?? ""

                if ddProcess.terminationStatus == 0 {
                    Logger.info("Raw dd copy completed: \(errOutput)")
                    success = true
                } else {
                    Logger.error("Raw dd copy failed: \(errOutput)")
                }
            } catch {
                Logger.error("Error executing dd: \(error)")
            }
        }

        // Method 3: Use a more complex approach with disk mounting
        if !success {
            Logger.info("Trying advanced disk attach/detach approach...")

            // Mount the source disk image
            let attachProcess = Process()
            attachProcess.executableURL = URL(fileURLWithPath: "/usr/bin/hdiutil")
            attachProcess.arguments = ["attach", backupPath.path, "-nomount"]

            let attachPipe = Pipe()
            attachProcess.standardOutput = attachPipe

            try attachProcess.run()
            attachProcess.waitUntilExit()

            let attachData = attachPipe.fileHandleForReading.readDataToEndOfFile()
            let attachOutput = String(data: attachData, encoding: .utf8) ?? ""

            // Extract the disk device from output (/dev/diskN)
            var diskDevice: String? = nil
            if let diskMatch = attachOutput.range(
                of: "/dev/disk[0-9]+", options: .regularExpression)
            {
                diskDevice = String(attachOutput[diskMatch])
            }

            if let device = diskDevice {
                Logger.info("Source disk attached at \(device)")

                // Create a bootable disk image clone
                let createProcess = Process()
                createProcess.executableURL = URL(fileURLWithPath: "/usr/sbin/asr")
                createProcess.arguments = [
                    "restore",
                    "--source", device,
                    "--target", diskImgPath.path,
                    "--erase",
                    "--noprompt",
                ]

                let createPipe = Pipe()
                createProcess.standardOutput = createPipe

                do {
                    try createProcess.run()
                    createProcess.waitUntilExit()

                    let createOutput =
                        String(
                            data: createPipe.fileHandleForReading.readDataToEndOfFile(),
                            encoding: .utf8) ?? ""
                    Logger.info("asr output: \(createOutput)")

                    if createProcess.terminationStatus == 0 {
                        Logger.info("Successfully created bootable disk image clone!")
                        success = true
                    } else {
                        Logger.error("Failed to create bootable disk image clone")
                    }
                } catch {
                    Logger.error("Error executing asr: \(error)")
                }

                // Always detach the disk when done
                let detachProcess = Process()
                detachProcess.executableURL = URL(fileURLWithPath: "/usr/bin/hdiutil")
                detachProcess.arguments = ["detach", device]
                try? detachProcess.run()
                detachProcess.waitUntilExit()
            } else {
                Logger.error("Failed to extract disk device from hdiutil attach output")
            }
        }

        // Fallback: If none of the methods worked, revert to our previous method just to ensure we have a usable image
        if !success {
            Logger.info("All specialized methods failed. Reverting to basic copy...")

            // If the disk image file exists (from a failed attempt), remove it
            if FileManager.default.fileExists(atPath: diskImgPath.path) {
                try FileManager.default.removeItem(at: diskImgPath)
            }

            // Attempt a basic file copy which will at least give us something to work with
            try FileManager.default.copyItem(at: backupPath, to: diskImgPath)
        }

        // Optimize sparseness if possible
        if FileManager.default.fileExists(atPath: "/bin/cp") {
            Logger.info("Optimizing sparse file representation...")
            let optimizedPath = diskImgPath.path + ".optimized"

            let process = Process()
            process.executableURL = URL(fileURLWithPath: "/bin/cp")
            process.arguments = ["-c", diskImgPath.path, optimizedPath]

            try process.run()
            process.waitUntilExit()

            if process.terminationStatus == 0 {
                let optimizedSize =
                    (try? FileManager.default.attributesOfItem(atPath: optimizedPath)[.size]
                        as? UInt64) ?? 0
                let originalUsage = getActualDiskUsage(path: diskImgPath.path)
                let optimizedUsage = getActualDiskUsage(path: optimizedPath)

                Logger.info(
                    "Sparse optimization results: Before: \(ByteCountFormatter.string(fromByteCount: Int64(originalUsage), countStyle: .file)) actual usage, After: \(ByteCountFormatter.string(fromByteCount: Int64(optimizedUsage), countStyle: .file)) actual usage (Apparent size: \(ByteCountFormatter.string(fromByteCount: Int64(optimizedSize), countStyle: .file)))"
                )

                // Replace with optimized version
                try FileManager.default.removeItem(at: diskImgPath)
                try FileManager.default.moveItem(
                    at: URL(fileURLWithPath: optimizedPath), to: diskImgPath)
                Logger.info("Replaced with optimized sparse version")
            } else {
                Logger.info("Sparse optimization failed, using original file")
                try? FileManager.default.removeItem(atPath: optimizedPath)
            }
        }

        // Set permissions to 0644
        let chmodProcess = Process()
        chmodProcess.executableURL = URL(fileURLWithPath: "/bin/chmod")
        chmodProcess.arguments = ["0644", diskImgPath.path]
        try chmodProcess.run()
        chmodProcess.waitUntilExit()

        // Final sync
        let finalSyncProcess = Process()
        finalSyncProcess.executableURL = URL(fileURLWithPath: "/bin/sync")
        try finalSyncProcess.run()
        finalSyncProcess.waitUntilExit()

        // Verify the final disk image
        Logger.info("Verifying final disk image partition information...")
        let verifyProcess = Process()
        verifyProcess.executableURL = URL(fileURLWithPath: "/usr/bin/hdiutil")
        verifyProcess.arguments = ["imageinfo", diskImgPath.path]

        let verifyOutputPipe = Pipe()
        verifyProcess.standardOutput = verifyOutputPipe

        try verifyProcess.run()
        verifyProcess.waitUntilExit()

        let verifyOutputData = verifyOutputPipe.fileHandleForReading.readDataToEndOfFile()
        let verifyOutput = String(data: verifyOutputData, encoding: .utf8) ?? ""
        Logger.info("Final disk image verification:\n\(verifyOutput)")

        // Clean up backup file
        try FileManager.default.removeItem(at: backupPath)

        Logger.info(
            "Cache pull simulation completed successfully with partition table preservation")
    }

    /// Assembles the VM of an older-format image from its cache entry in
    /// `destination`, and returns the size its disk must have.
    @discardableResult
    func copyFromCache(manifest: Manifest, manifestId: String, to destination: URL)
        async throws -> UInt64
    {
        Logger.debug("Copying from cache...")
        let fm = FileManager.default
        let outputURL = destination.appendingPathComponent("disk.img")
        let configURL = destination.appendingPathComponent("config.json")
        let nvramURL = destination.appendingPathComponent("nvram.bin")
        let cacheDir = getImageCacheDirectory(manifestId: manifestId)
        let assembledDisk = cacheDir.appendingPathComponent(Self.assembledDiskName)

        if hasAssembledDisk(in: cacheDir) {
            Logger.debug("Found reassembled disk image in cache, using it directly")
            try fm.copyItem(at: assembledDisk, to: outputURL)
            for file in [configURL, nvramURL] {
                let cached = cacheDir.appendingPathComponent(file.lastPathComponent)
                if fm.fileExists(atPath: cached.path) { try fm.copyItem(at: cached, to: file) }
            }
            return try unpackedDiskSize(manifest: manifest, configPath: configURL)
        }

        Logger.debug("No reassembled image found, using part-based reassembly")
        try OCIMediaType.validateRawDiskParts(manifest)
        let rawParts = manifest.layers.contains { OCIMediaType.rawDiskPart($0) != nil }
        var parts: [(number: Int, file: URL, unpackedSize: UInt64?)] = []

        for layer in manifest.layers {
            let cached = cachedLayer(layer, manifestId: manifestId)
            let rawPart = OCIMediaType.rawDiskPart(layer)
            if layer.mediaType == "application/octet-stream+lz4" || rawPart != nil {
                // Without this part every later one would land at the wrong offset.
                let number = rawPart?.number ?? parts.count + 1
                guard let cached else { throw PullError.missingPart(number) }
                let label = layer.annotations?["org.trycua.lume.uncompressed-size"]
                parts.append((number, cached, label.flatMap(UInt64.init)))
                continue
            }

            let target: URL
            switch layer.mediaType {
            case "application/vnd.oci.image.config.v1+json":
                target = configURL
            case "application/octet-stream":
                // Assume nvram if config layer exists, otherwise assume single disk image
                target = manifest.config != nil ? nvramURL : outputURL
            case "application/vnd.oci.image.layer.v1.tar", "application/octet-stream+gzip":
                target = outputURL
            default:
                Logger.info("Skipping unsupported cached layer media type: \(layer.mediaType)")
                continue
            }
            guard let cached else { throw PullError.layerDownloadFailed(layer.digest) }
            try fm.copyItem(at: cached, to: target)
        }
        parts.sort { $0.number < $1.number }

        let diskSize = try unpackedDiskSize(manifest: manifest, configPath: configURL)
        // An image without disk parts has its whole disk in one layer, copied above.
        guard !parts.isEmpty else { return diskSize }
        guard !fm.fileExists(atPath: outputURL.path) else {
            throw PullError.incompleteImage("it has both a whole disk and disk parts")
        }

        Logger.info("Reassembling \(parts.count) disk image parts using sparse file technique...")
        let outputHandle: FileHandle
        do {
            guard fm.createFile(atPath: outputURL.path, contents: nil) else {
                throw PullError.fileCreationFailed(outputURL.path)
            }
            outputHandle = try FileHandle(forWritingTo: outputURL)
            // Set the file size (creates sparse file)
            try outputHandle.truncate(atOffset: diskSize)
        } catch {
            throw PullError.reassemblySetupFailed(path: outputURL.path, underlyingError: error)
        }
        defer { try? outputHandle.close() }

        var progress = ProgressLogger(threshold: 0.05)
        var unpacked: UInt64 = 0
        for part in parts {
            let written =
                try rawParts
                ? writeFileSparse(part.file, to: outputHandle, startOffsets: [unpacked])
                : decompressChunkAndWriteSparse(
                    inputPath: part.file.path, outputHandle: outputHandle, startOffset: unpacked)
            if let expected = part.unpackedSize, written != expected {
                throw PullError.incompleteImage(
                    "disk part \(part.number) unpacked to \(written) bytes instead of \(expected)")
            }
            unpacked += written
            progress.logProgress(
                current: Double(unpacked) / Double(diskSize), context: "Reassembling Cache")
        }
        // The sparse file has its final size from the start, so only the
        // unpacked bytes tell whether every part of the disk is there.
        guard unpacked == diskSize else {
            throw PullError.incompleteImage(
                "its disk parts unpacked to \(unpacked) bytes instead of \(diskSize)")
        }
        try outputHandle.synchronize()
        try outputHandle.close()
        Logger.info("Disk image reassembly completed")

        // Optimize sparseness for cached reassembly if on macOS
        if FileManager.default.fileExists(atPath: "/bin/cp") {
            Logger.info("Optimizing sparse file representation for cached reassembly...")
            let optimizedPath = outputURL.path + ".optimized"

            let process = Process()
            process.executableURL = URL(fileURLWithPath: "/bin/cp")
            process.arguments = ["-c", outputURL.path, optimizedPath]

            do {
                try process.run()
                process.waitUntilExit()

                if process.terminationStatus == 0 {
                    // Get size of optimized file
                    let optimizedSize =
                        (try? FileManager.default.attributesOfItem(atPath: optimizedPath)[
                            .size] as? UInt64) ?? 0
                    let originalUsage = getActualDiskUsage(path: outputURL.path)
                    let optimizedUsage = getActualDiskUsage(path: optimizedPath)

                    Logger.info(
                        "Sparse optimization results for cache: Before: \(ByteCountFormatter.string(fromByteCount: Int64(originalUsage), countStyle: .file)) actual usage, After: \(ByteCountFormatter.string(fromByteCount: Int64(optimizedUsage), countStyle: .file)) actual usage (Apparent size: \(ByteCountFormatter.string(fromByteCount: Int64(optimizedSize), countStyle: .file)))"
                    )

                    // Replace the original with the optimized version
                    try FileManager.default.removeItem(at: outputURL)
                    try FileManager.default.moveItem(
                        at: URL(fileURLWithPath: optimizedPath), to: outputURL)
                    Logger.info("Replaced cached reassembly with optimized sparse version")
                } else {
                    Logger.info("Sparse optimization failed for cache, using original file")
                    try? FileManager.default.removeItem(atPath: optimizedPath)
                }
            } catch {
                Logger.info(
                    "Error during sparse optimization for cache: \(error.localizedDescription)"
                )
                try? FileManager.default.removeItem(atPath: optimizedPath)
            }
        }

        // Set permissions to ensure consistency
        try fm.setAttributes([.posixPermissions: 0o644], ofItemAtPath: outputURL.path)

        if cachingEnabled {
            Logger.info("Saving reassembled disk image to cache for future use")
            for file in [configURL, nvramURL] where fm.fileExists(atPath: file.path) {
                try storeVerifiedLayer(
                    from: file, inCacheAt: cacheDir.appendingPathComponent(file.lastPathComponent))
            }
            try storeVerifiedLayer(from: outputURL, inCacheAt: assembledDisk)
            // Written last: it marks the files above as complete.
            try Data(String(diskSize).utf8).write(
                to: cacheDir.appendingPathComponent(Self.assembledDiskSizeName), options: .atomic)
            for layer in uniqueLayersByDigest(manifest.layers) {
                try? fm.removeItem(
                    at: getCachedLayerPath(manifestId: manifestId, digest: layer.digest))
            }
        }
        Logger.debug("Cache copy complete")
        return diskSize
    }

    /// The size the disk of an older-format image unpacks to: its config's
    /// annotation, else the VM's disk size, else the manifest's annotation.
    private func unpackedDiskSize(manifest: Manifest, configPath: URL) throws -> UInt64 {
        let vmConfig = (try? Data(contentsOf: configPath)).flatMap {
            try? JSONDecoder().decode(VMConfig.self, from: $0)
        }
        guard
            let size = getUncompressedSizeFromConfig(configPath: configPath)
                ?? vmConfig?.diskSize
                ?? manifest.annotations?["org.trycua.lume.uncompressed-disk-size"]
                    .flatMap(UInt64.init),
            size > 0
        else {
            throw PullError.missingUncompressedSizeAnnotation
        }
        return size
    }

    func getToken(
        repository: String, scopes: [String] = ["pull"], requireAllScopes: Bool = false
    ) async throws
        -> String
    {
        let encodedRepo =
            repository.addingPercentEncoding(withAllowedCharacters: .urlQueryAllowed) ?? repository

        // Build scope string from scopes array
        let scopeString = scopes.joined(separator: ",")

        Logger.debug("Requesting token with scopes: \(scopeString) for repository: \(repository)")

        // Request both pull and push scope for uploads
        let url = URL(
            string:
                "https://\(self.registry)/token?scope=repository:\(encodedRepo):\(scopeString)&service=\(self.registry)"
        )!

        var request = URLRequest(url: url)
        request.httpMethod = "GET"  // Token endpoint uses GET
        request.setValue("application/json", forHTTPHeaderField: "Accept")

        if let credentials = resolveCredentials() {
            request.setValue(credentials.basicAuthorization, forHTTPHeaderField: "Authorization")
            Logger.debug("Adding Basic Authentication header to token request")
        } else {
            Logger.debug("No credentials for \(self.registry); requesting an anonymous token")
            // Allow anonymous request for pull scope, but push scope likely requires auth
        }

        let (data, response) = try await send(request)

        // Check response status code *before* parsing JSON
        guard let httpResponse = response as? HTTPURLResponse else {
            throw PushError.authenticationFailed  // Or a more generic network error
        }

        // Handle errors based on status code
        if httpResponse.statusCode != 200 {
            // Special handling for push operations that require all scopes
            if requireAllScopes
                && (httpResponse.statusCode == 401 || httpResponse.statusCode == 403)
            {
                // Try to parse the error message from the response
                let errorResponse = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
                let errors = errorResponse?["errors"] as? [[String: Any]]
                let errorMessage = errors?.first?["message"] as? String ?? "Permission denied"

                Logger.error("Push permission denied: \(errorMessage)")
                Logger.error(
                    "Your token does not have 'packages:write' permission to \(repository)")
                Logger.error("Make sure you have the appropriate access rights to the repository")

                // Check if this is an organization repository
                if repository.contains("/") {
                    let orgName = repository.split(separator: "/").first.map(String.init) ?? ""
                    if orgName != "" {
                        Logger.error("For organization repositories (\(orgName)), you must:")
                        Logger.error("1. Be a member of the organization with write access")
                        Logger.error("2. Have a token with 'write:packages' scope")
                        Logger.error(
                            "3. The organization must allow you to create/publish packages")
                    }
                }

                throw PushError.insufficientPermissions("Push permission denied: \(errorMessage)")
            }

            // If we get 403 and we're requesting both pull and push, retry with just pull
            // ONLY if requireAllScopes is false
            if httpResponse.statusCode == 403 && scopes.contains("push")
                && scopes.contains("pull") && !requireAllScopes
            {
                Logger.info("Permission denied for push scope, retrying with pull scope only")
                return try await getToken(repository: repository, scopes: ["pull"])
            }

            // For pull scope only, if authentication fails, assume this is a public image
            // and continue without a token (empty string)
            if scopes == ["pull"] {
                Logger.info(
                    "Authentication failed for pull scope, assuming public image and continuing without token"
                )
                return ""
            }

            // Handle other authentication failures
            let responseBody = String(data: data, encoding: .utf8) ?? "(Could not decode body)"
            Logger.error(
                "Token request failed with status code: \(httpResponse.statusCode). Response: \(responseBody)"
            )

            throw PushError.authenticationFailed
        }

        let jsonResponse = try JSONSerialization.jsonObject(with: data) as? [String: Any]
        guard
            let token = jsonResponse?["token"] as? String ?? jsonResponse?["access_token"]
                as? String
        else {
            Logger.error("Token not found in registry response")
            throw PushError.missingToken
        }

        return token
    }

    /// The manifest `tag` names (a tag or a digest) and its sha256 digest,
    /// computed from the bytes received and never taken from the registry.
    func fetchManifest(repository: String, tag: String, token: String) async throws -> (
        Manifest, String
    ) {
        var request = URLRequest(
            url: URL(string: "https://\(self.registry)/v2/\(repository)/manifests/\(tag)")!)

        authorize(&request, token: token)

        request.addValue("application/vnd.oci.image.manifest.v1+json", forHTTPHeaderField: "Accept")

        let (data, response) = try await send(request)
        guard let httpResponse = response as? HTTPURLResponse,
            httpResponse.statusCode == 200
        else {
            throw PullError.manifestFetchFailed
        }

        // A tag has no colon, so a reference with one is a digest.
        let requested = tag.contains(":") ? tag : nil
        let claimed = httpResponse.value(forHTTPHeaderField: "Docker-Content-Digest")
        let digest = try PulledImage.manifestDigest(
            of: data, stated: [requested, claimed].compactMap { $0 })

        let manifest = try JSONDecoder().decode(Manifest.self, from: data)
        // Digests become file names in the image cache.
        for layer in manifest.layers + (manifest.config.map { [$0] } ?? []) {
            try OCIReference.validateDigest(layer.digest)
        }
        return (manifest, digest)
    }

    /// Downloads one blob to `url`, reporting bytes to `progress` as they arrive.
    ///
    /// The blob is verified against its digest before it counts as done or is
    /// copied into the cache, so the cache only ever holds verified layers. A
    /// failed attempt drops its in-flight bytes before retrying. Task
    /// cancellation stops the transfer at once (URLSession removes its temp
    /// file) and ends the retry loop instead of retrying.
    func downloadLayer(
        repository: String,
        digest: String,
        mediaType: String,
        token: String,
        to url: URL,
        maxRetries: Int = 5,
        progress: ProgressTracker,
        manifestId: String? = nil,
        onBytes: (@Sendable (Int64) -> Void)? = nil
    ) async throws {
        // Whatever happens, this pull no longer downloads the digest.
        defer { markDownloadComplete(digest) }
        // A digest this version cannot verify is refused before any download.
        try OCIReference.validateDigest(digest)
        var lastError: Error?

        for attempt in 1...maxRetries {
            try Task.checkCancellation()
            let transferId = "\(digest)#\(UUID().uuidString)"
            do {
                var request = URLRequest(
                    url: URL(string: "https://\(self.registry)/v2/\(repository)/blobs/\(digest)")!)

                authorize(&request, token: token)

                request.addValue(mediaType, forHTTPHeaderField: "Accept")
                request.timeoutInterval = 60

                // Request identity encoding: blobs are content-addressed, so transparent
                // gzip/deflate decompression by URLSession would corrupt the stored bytes.
                request.setValue("identity", forHTTPHeaderField: "Accept-Encoding")

                try FileManager.default.createDirectory(
                    at: url.deletingLastPathComponent(), withIntermediateDirectories: true)

                let written = try await LayerDownload.run(
                    request: request,
                    configuration: makeLayerSessionConfiguration(),
                    to: url,
                    onBytes: { bytes, _ in
                        onBytes?(bytes)
                        Task { await progress.updateTransfer(id: transferId, bytesWritten: bytes) }
                    })
                try Task.checkCancellation()

                // Verify the layer against its digest before caching it; a mismatch means
                // a corrupt blob, so drop it and let the retry loop re-download (issue #296).
                do {
                    try PulledImage.requireDigest(digest, of: url)
                } catch {
                    try? FileManager.default.removeItem(at: url)
                    throw error
                }

                // Always save a copy to the cache directory for use by copyFromCache,
                // even if caching is disabled
                if let manifestId = manifestId {
                    let cachedLayer = getCachedLayerPath(manifestId: manifestId, digest: digest)
                    try storeVerifiedLayer(from: url, inCacheAt: cachedLayer)
                }

                await progress.finishTransfer(id: transferId, bytes: written)
                return

            } catch {
                await progress.dropTransfer(id: transferId)
                if Task.isCancelled || error is CancellationError {
                    try? FileManager.default.removeItem(at: url)
                    throw CancellationError()
                }
                lastError = error
                if case PullError.layerVerificationFailed(let expected, let actual) = error {
                    Logger.warning(
                        "Layer checksum mismatch (expected \(expected), got \(actual)); will re-download."
                    )
                }
                if attempt < maxRetries {
                    // Exponential backoff with jitter for retries. Task.sleep throws
                    // on cancellation, which ends the loop instead of retrying.
                    let baseDelay = Double(attempt) * retryBaseDelay
                    let jitter = Double.random(in: 0...1) * min(1, retryBaseDelay)
                    let delay = baseDelay + jitter
                    try await Task.sleep(nanoseconds: UInt64(delay * 1_000_000_000))

                    Logger.info("Retrying download (attempt \(attempt+1)/\(maxRetries)): \(digest)")
                }
            }
        }

        throw lastError ?? PullError.layerDownloadFailed(digest)
    }

    /// Session configuration for one layer download attempt.
    private func makeLayerSessionConfiguration() -> URLSessionConfiguration {
        let config = URLSessionConfiguration.default
        config.timeoutIntervalForRequest = 60
        config.timeoutIntervalForResource = 3600
        config.waitsForConnectivity = true
        config.httpMaximumConnectionsPerHost = 6
        config.httpShouldUsePipelining = true
        config.requestCachePolicy = .reloadIgnoringLocalCacheData
        config.httpAdditionalHeaders = ["Connection": "keep-alive"]

        // Check for TCP window size and optimize if possible
        if getTCPReceiveWindowSize() != nil {
            config.networkServiceType = .responsiveData
        }
        if let protocolClasses = urlProtocolClasses {
            config.protocolClasses = protocolClasses
        }
        return config
    }

    /// Copies a verified layer into the cache without ever exposing a partial
    /// file under the cached name: the copy goes to a hidden sibling first and
    /// is renamed into place once complete.
    func storeVerifiedLayer(from source: URL, inCacheAt cachedLayer: URL) throws {
        let fm = FileManager.default
        try fm.createDirectory(
            at: cachedLayer.deletingLastPathComponent(), withIntermediateDirectories: true)
        let staging = cachedLayer.deletingLastPathComponent().appendingPathComponent(
            ".\(cachedLayer.lastPathComponent)\(Self.cacheStagingMarker)\(UUID().uuidString)")
        defer { try? fm.removeItem(at: staging) }
        try fm.copyItem(at: source, to: staging)
        if fm.fileExists(atPath: cachedLayer.path) {
            _ = try fm.replaceItemAt(cachedLayer, withItemAt: staging)
        } else {
            try fm.moveItem(at: staging, to: cachedLayer)
        }
    }

    // Function removed as it's not applicable to the observed manifest format
    /*
    private func extractPartInfo(from mediaType: String) -> (partNum: Int, total: Int)? {
        let pattern = #"part\\.number=(\\d+);part\\.total=(\\d+)"#
        guard let regex = try? NSRegularExpression(pattern: pattern),
            let match = regex.firstMatch(
                in: mediaType,
                range: NSRange(mediaType.startIndex..., in: mediaType)
            ),
            let partNumRange = Range(match.range(at: 1), in: mediaType),
            let totalRange = Range(match.range(at: 2), in: mediaType),
            let partNum = Int(mediaType[partNumRange]),
            let total = Int(mediaType[totalRange])
        else {
            return nil
        }
        return (partNum, total)
    }
    */

    private func listRepositories() async throws -> [String] {
        var request = URLRequest(
            url: URL(string: "https://\(registry)/v2/\(organization)/repositories/list")!)
        request.setValue("application/json", forHTTPHeaderField: "Accept")

        let (data, response) = try await send(request)
        guard let httpResponse = response as? HTTPURLResponse else {
            throw PullError.manifestFetchFailed
        }

        if httpResponse.statusCode == 404 {
            return []
        }

        guard httpResponse.statusCode == 200 else {
            throw PullError.manifestFetchFailed
        }

        let repoList = try JSONDecoder().decode(RepositoryList.self, from: data)
        return repoList.repositories
    }

    func getImages() async throws -> [CachedImage] {
        Logger.info("Scanning for cached images in \(cacheDirectory.path)")
        var images: [CachedImage] = []
        let orgDir = cacheDirectory.appendingPathComponent(organization)

        if FileManager.default.fileExists(atPath: orgDir.path) {
            let contents = try FileManager.default.contentsOfDirectory(atPath: orgDir.path)
            Logger.info("Found \(contents.count) items in cache directory")

            for item in contents {
                let itemPath = orgDir.appendingPathComponent(item)
                var isDirectory: ObjCBool = false

                guard
                    FileManager.default.fileExists(
                        atPath: itemPath.path, isDirectory: &isDirectory),
                    isDirectory.boolValue
                else { continue }

                // First try to read metadata file
                let metadataPath = itemPath.appendingPathComponent("metadata.json")
                if let metadataData = try? Data(contentsOf: metadataPath),
                    let metadata = try? JSONDecoder().decode(ImageMetadata.self, from: metadataData)
                {
                    Logger.info(
                        "Found metadata for image",
                        metadata: [
                            "image": metadata.image,
                            "manifest_id": metadata.manifestId,
                        ])
                    images.append(
                        CachedImage(
                            repository: metadata.image,
                            imageId: String(metadata.manifestId.prefix(12)),
                            manifestId: metadata.manifestId
                        ))
                    continue
                }

                // Fallback to checking manifest if metadata doesn't exist
                Logger.info("No metadata found for \(item), checking manifest")
                let manifestPath = itemPath.appendingPathComponent("manifest.json")
                guard FileManager.default.fileExists(atPath: manifestPath.path),
                    let manifestData = try? Data(contentsOf: manifestPath),
                    let manifest = try? JSONDecoder().decode(Manifest.self, from: manifestData)
                else {
                    Logger.info("No valid manifest found for \(item)")
                    continue
                }

                let manifestId = item

                // Verify the manifest ID matches
                let currentManifestId = getManifestIdentifier(manifest, manifestDigest: "")
                Logger.info(
                    "Manifest check",
                    metadata: [
                        "item": item,
                        "current_manifest_id": currentManifestId,
                        "matches": "\(currentManifestId == manifestId)",
                    ])
                if currentManifestId == manifestId {
                    // Skip if we can't determine the repository name
                    // This should be rare since we now save metadata during pull
                    Logger.info("Skipping image without metadata: \(item)")
                    continue
                }
            }
        } else {
            Logger.info("Cache directory does not exist")
        }

        Logger.info("Found \(images.count) cached images")
        return images.sorted {
            $0.repository == $1.repository ? $0.imageId < $1.imageId : $0.repository < $1.repository
        }
    }

    private func listRemoteImageTags(repository: String) async throws -> [String] {
        var request = URLRequest(
            url: URL(string: "https://\(registry)/v2/\(organization)/\(repository)/tags/list")!)
        request.setValue("application/json", forHTTPHeaderField: "Accept")

        let (data, response) = try await send(request)
        guard let httpResponse = response as? HTTPURLResponse else {
            throw PullError.manifestFetchFailed
        }

        if httpResponse.statusCode == 404 {
            return []
        }

        guard httpResponse.statusCode == 200 else {
            throw PullError.manifestFetchFailed
        }

        let repoTags = try JSONDecoder().decode(RepositoryTags.self, from: data)
        return repoTags.tags
    }

    // Determine appropriate chunk size based on available system memory on macOS
    private func getOptimalChunkSize() -> Int {
        // Try to get system memory info
        var stats = vm_statistics64_data_t()
        var size = mach_msg_type_number_t(
            MemoryLayout<vm_statistics64_data_t>.size / MemoryLayout<integer_t>.size)
        let hostPort = mach_host_self()

        let result = withUnsafeMutablePointer(to: &stats) { statsPtr in
            statsPtr.withMemoryRebound(to: integer_t.self, capacity: Int(size)) { ptr in
                host_statistics64(hostPort, HOST_VM_INFO64, ptr, &size)
            }
        }

        // Define chunk size parameters
        let safeMinimumChunkSize = 128 * 1024  // Reduced minimum for constrained systems
        let defaultChunkSize = 512 * 1024  // Standard default / minimum for non-constrained
        let constrainedCap = 512 * 1024  // Lower cap for constrained systems
        let standardCap = 2 * 1024 * 1024  // Standard cap for non-constrained systems

        // If we can't get memory info, return a reasonable default
        guard result == KERN_SUCCESS else {
            Logger.info(
                "Could not get VM statistics, using default chunk size: \(defaultChunkSize) bytes")
            return defaultChunkSize
        }

        // Calculate free memory in bytes
        let pageSize = 4096  // Use a constant page size assumption
        let freeMemory = UInt64(stats.free_count) * UInt64(pageSize)
        let isConstrained = determineIfMemoryConstrained()  // Check if generally constrained

        // Extremely constrained (< 512MB free) -> use absolute minimum
        if freeMemory < 536_870_912 {  // 512MB
            Logger.info(
                "System extremely memory constrained (<512MB free), using minimum chunk size: \(safeMinimumChunkSize) bytes"
            )
            return safeMinimumChunkSize
        }

        // Generally constrained -> use adaptive size with lower cap
        if isConstrained {
            let adaptiveSize = min(
                max(Int(freeMemory / 1000), safeMinimumChunkSize), constrainedCap)
            Logger.info(
                "System memory constrained, using adaptive chunk size capped at \(constrainedCap) bytes: \(adaptiveSize) bytes"
            )
            return adaptiveSize
        }

        // Not constrained -> use original adaptive logic with standard cap
        let adaptiveSize = min(max(Int(freeMemory / 1000), defaultChunkSize), standardCap)
        Logger.info(
            "System has sufficient memory, using adaptive chunk size capped at \(standardCap) bytes: \(adaptiveSize) bytes"
        )
        return adaptiveSize
    }

    // Check if system is memory constrained for more aggressive memory management
    private func determineIfMemoryConstrained() -> Bool {
        var stats = vm_statistics64_data_t()
        var size = mach_msg_type_number_t(
            MemoryLayout<vm_statistics64_data_t>.size / MemoryLayout<integer_t>.size)
        let hostPort = mach_host_self()

        let result = withUnsafeMutablePointer(to: &stats) { statsPtr in
            statsPtr.withMemoryRebound(to: integer_t.self, capacity: Int(size)) { ptr in
                host_statistics64(hostPort, HOST_VM_INFO64, ptr, &size)
            }
        }

        guard result == KERN_SUCCESS else {
            // If we can't determine, assume constrained for safety
            return true
        }

        // Calculate free memory in bytes using a fixed page size
        // Standard page size on macOS is 4KB or 16KB
        let pageSize = 4096  // Use a constant instead of vm_kernel_page_size
        let freeMemory = UInt64(stats.free_count) * UInt64(pageSize)

        // Consider memory constrained if less than 2GB free
        return freeMemory < 2_147_483_648  // 2GB
    }

    // Helper method to determine network quality
    private func determineNetworkQuality() -> Int {
        // Default quality is medium (3)
        var quality = 3

        // A simple ping test to determine network quality
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/sbin/ping")
        process.arguments = ["-c", "3", "-q", self.registry]

        let outputPipe = Pipe()
        process.standardOutput = outputPipe
        process.standardError = outputPipe

        do {
            try process.run()
            process.waitUntilExit()

            let outputData = try outputPipe.fileHandleForReading.readToEnd() ?? Data()
            if let output = String(data: outputData, encoding: .utf8) {
                // Check for average ping time
                if let avgTimeRange = output.range(
                    of: "= [0-9.]+/([0-9.]+)/", options: .regularExpression)
                {
                    let avgSubstring = output[avgTimeRange]
                    if let avgString = avgSubstring.split(separator: "/").dropFirst().first,
                        let avgTime = Double(avgString)
                    {

                        // Classify network quality based on ping time
                        if avgTime < 50 {
                            quality = 5  // Excellent
                        } else if avgTime < 100 {
                            quality = 4  // Good
                        } else if avgTime < 200 {
                            quality = 3  // Average
                        } else if avgTime < 300 {
                            quality = 2  // Poor
                        } else {
                            quality = 1  // Very poor
                        }
                    }
                }
            }
        } catch {
            // Default to medium if ping fails
            Logger.info("Failed to determine network quality, using default settings")
        }

        return quality
    }

    // Helper method to calculate optimal concurrency based on system capabilities
    private func calculateOptimalConcurrency(memoryConstrained: Bool, networkQuality: Int) -> Int {
        // Base concurrency based on network quality (1-5)
        let baseThreads = min(networkQuality * 2, 8)

        if memoryConstrained {
            // Reduce concurrency for memory-constrained systems
            return max(2, baseThreads / 2)
        }

        // Physical cores available on the system
        let cores = ProcessInfo.processInfo.processorCount

        // Adaptive approach: 1-2 threads per core depending on network quality
        let threadsPerCore = (networkQuality >= 4) ? 2 : 1
        let systemBasedThreads = min(cores * threadsPerCore, 12)

        // Take the larger of network-based and system-based concurrency
        return max(baseThreads, systemBasedThreads)
    }

    // Helper to get optimal TCP window size
    private func getTCPReceiveWindowSize() -> Int? {
        // Try to query system TCP window size
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/sbin/sysctl")
        process.arguments = ["net.inet.tcp.recvspace"]

        let outputPipe = Pipe()
        process.standardOutput = outputPipe

        do {
            try process.run()
            process.waitUntilExit()

            let outputData = try outputPipe.fileHandleForReading.readToEnd() ?? Data()
            if let output = String(data: outputData, encoding: .utf8),
                let valueStr = output.split(separator: ":").last?.trimmingCharacters(
                    in: .whitespacesAndNewlines),
                let value = Int(valueStr)
            {
                return value
            }
        } catch {
            // Ignore errors, we'll use defaults
        }

        return nil
    }

    // Add helper to check media type and get decompress command
    private func getDecompressionCommand(for mediaType: String) -> String? {
        // Determine appropriate decompression command based on layer media type
        Logger.info("Determining decompression command for media type: \(mediaType)")

        // For the specific format that appears in our GHCR repository, skip decompression attempts
        // These files are labeled +lzfse but aren't actually in Apple Archive format
        if mediaType.contains("+lzfse;part.number=") {
            Logger.info("Detected LZFSE part file, using direct copy instead of decompression")
            return nil
        }

        // Check for LZFSE or Apple Archive format anywhere in the media type string
        // The format may include part information like: application/octet-stream+lzfse;part.number=1;part.total=38
        if mediaType.contains("+lzfse") || mediaType.contains("+aa") {
            // Apple Archive format requires special handling
            if let aaPath = findExecutablePath(for: "aa") {
                Logger.info("Found Apple Archive tool at: \(aaPath)")
                return "apple_archive:\(aaPath)"
            } else {
                Logger.error(
                    "Apple Archive tool (aa) not found in PATH, falling back to default path")

                // Check if the default path exists
                let defaultPath = "/usr/bin/aa"
                if FileManager.default.isExecutableFile(atPath: defaultPath) {
                    Logger.info("Default Apple Archive tool exists at: \(defaultPath)")
                } else {
                    Logger.error("Default Apple Archive tool not found at: \(defaultPath)")
                }

                return "apple_archive:/usr/bin/aa"
            }
        } else {
            Logger.info(
                "Unsupported media type: \(mediaType) - only Apple Archive (+lzfse/+aa) is supported"
            )
            return nil
        }
    }

    // Helper to find executables (optional, or hardcode paths)
    private func findExecutablePath(for executableName: String) -> String? {
        let pathEnv =
            ProcessInfo.processInfo.environment["PATH"]
            ?? "/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin:/opt/homebrew/bin"
        let paths = pathEnv.split(separator: ":")
        for path in paths {
            let executablePath = URL(fileURLWithPath: String(path)).appendingPathComponent(
                executableName
            ).path
            if FileManager.default.isExecutableFile(atPath: executablePath) {
                return executablePath
            }
        }
        return nil
    }

    // Helper function to extract uncompressed disk size from config.json
    private func getUncompressedSizeFromConfig(configPath: URL) -> UInt64? {
        guard FileManager.default.fileExists(atPath: configPath.path) else {
            Logger.info("Config file not found: \(configPath.path)")
            return nil
        }

        do {
            let configData = try Data(contentsOf: configPath)
            let decoder = JSONDecoder()
            let ociConfig = try decoder.decode(OCIConfig.self, from: configData)

            if let sizeString = ociConfig.annotations?.uncompressedSize,
                let size = UInt64(sizeString)
            {
                Logger.info("Found uncompressed disk size annotation: \(size) bytes")
                return size
            } else {
                Logger.info("No uncompressed disk size annotation found in config.json")
                return nil
            }
        } catch {
            Logger.error("Failed to parse config.json for uncompressed size: \(error)")
            return nil
        }
    }

    // Helper function to find formatted file with potential extensions
    private func findFormattedFile(tempFormatted: URL) -> URL? {
        // Check for the exact path first
        if FileManager.default.fileExists(atPath: tempFormatted.path) {
            return tempFormatted
        }

        // Check with .dmg extension
        let dmgPath = tempFormatted.path + ".dmg"
        if FileManager.default.fileExists(atPath: dmgPath) {
            return URL(fileURLWithPath: dmgPath)
        }

        // Check with .sparseimage extension
        let sparsePath = tempFormatted.path + ".sparseimage"
        if FileManager.default.fileExists(atPath: sparsePath) {
            return URL(fileURLWithPath: sparsePath)
        }

        // Try to find any file with the same basename
        do {
            let files = try FileManager.default.contentsOfDirectory(
                at: tempFormatted.deletingLastPathComponent(),
                includingPropertiesForKeys: nil)
            if let matchingFile = files.first(where: {
                $0.lastPathComponent.starts(with: tempFormatted.lastPathComponent)
            }) {
                return matchingFile
            }
        } catch {
            Logger.error("Failed to list directory contents: \(error)")
        }

        return nil
    }

    // Helper function to decompress LZFSE compressed disk image
    @discardableResult
    private func decompressLZFSEImage(inputPath: String, outputPath: String? = nil) -> Bool {
        Logger.info("Attempting to decompress LZFSE compressed disk image using sparse pipe...")

        let finalOutputPath = outputPath ?? inputPath  // If outputPath is nil, we'll overwrite input
        let tempFinalPath = finalOutputPath + ".ddsparse.tmp"  // Temporary name during dd operation

        // Ensure the temporary file doesn't exist from a previous failed run
        try? FileManager.default.removeItem(atPath: tempFinalPath)

        // Process 1: compression_tool
        let process1 = Process()
        process1.executableURL = URL(fileURLWithPath: "/usr/bin/compression_tool")
        process1.arguments = [
            "-decode",
            "-i", inputPath,
            "-o", "/dev/stdout",  // Write to standard output
        ]

        // Process 2: dd
        let process2 = Process()
        process2.executableURL = URL(fileURLWithPath: "/bin/dd")
        process2.arguments = [
            "if=/dev/stdin",  // Read from standard input
            "of=\(tempFinalPath)",  // Write to the temporary final path
            "conv=sparse",  // Use sparse conversion
            "bs=1m",  // Use a reasonable block size (e.g., 1MB)
        ]

        // Create pipes
        let pipe = Pipe()  // Connects process1 stdout to process2 stdin
        let errorPipe1 = Pipe()
        let errorPipe2 = Pipe()

        process1.standardOutput = pipe
        process1.standardError = errorPipe1

        process2.standardInput = pipe
        process2.standardError = errorPipe2

        do {
            Logger.info("Starting decompression pipe: compression_tool | dd conv=sparse...")
            // Start processes
            try process1.run()
            try process2.run()

            // Close the write end of the pipe for process2 to prevent hanging
            // This might not be strictly necessary if process1 exits cleanly, but safer.
            // Note: Accessing fileHandleForWriting after run can be tricky.
            // We rely on process1 exiting to signal EOF to process2.

            process1.waitUntilExit()
            process2.waitUntilExit()  // Wait for dd to finish processing the stream

            // --- Check for errors ---
            let errorData1 = errorPipe1.fileHandleForReading.readDataToEndOfFile()
            if !errorData1.isEmpty,
                let errorString = String(data: errorData1, encoding: .utf8)?.trimmingCharacters(
                    in: .whitespacesAndNewlines), !errorString.isEmpty
            {
                Logger.error("compression_tool stderr: \(errorString)")
            }
            let errorData2 = errorPipe2.fileHandleForReading.readDataToEndOfFile()
            if !errorData2.isEmpty,
                let errorString = String(data: errorData2, encoding: .utf8)?.trimmingCharacters(
                    in: .whitespacesAndNewlines), !errorString.isEmpty
            {
                // dd often reports blocks in/out to stderr, filter that if needed, but log for now
                Logger.info("dd stderr: \(errorString)")
            }

            // Check termination statuses
            let status1 = process1.terminationStatus
            let status2 = process2.terminationStatus

            if status1 != 0 || status2 != 0 {
                Logger.error(
                    "Pipe command failed. compression_tool status: \(status1), dd status: \(status2)"
                )
                try? FileManager.default.removeItem(atPath: tempFinalPath)  // Clean up failed attempt
                return false
            }

            // --- Validation ---
            if FileManager.default.fileExists(atPath: tempFinalPath) {
                let fileSize =
                    (try? FileManager.default.attributesOfItem(atPath: tempFinalPath)[.size]
                        as? UInt64) ?? 0
                let actualUsage = getActualDiskUsage(path: tempFinalPath)
                Logger.info(
                    "Piped decompression successful - Allocated: \(ByteCountFormatter.string(fromByteCount: Int64(fileSize), countStyle: .file)), Actual Usage: \(ByteCountFormatter.string(fromByteCount: Int64(actualUsage), countStyle: .file))"
                )

                // Basic header validation
                var isValid = false
                if let fileHandle = FileHandle(forReadingAtPath: tempFinalPath) {
                    if let data = try? fileHandle.read(upToCount: 512), data.count >= 512,
                        data[510] == 0x55 && data[511] == 0xAA
                    {
                        isValid = true
                    }
                    // Ensure handle is closed regardless of validation outcome
                    try? fileHandle.close()
                } else {
                    Logger.error(
                        "Validation Error: Could not open decompressed file handle for reading.")
                }

                if isValid {
                    Logger.info("Decompressed file appears to be a valid disk image.")

                    // Move the final file into place
                    // If outputPath was nil, we need to replace the original inputPath
                    if outputPath == nil {
                        // Backup original only if it's different from the temp path
                        if inputPath != tempFinalPath {
                            try? FileManager.default.copyItem(
                                at: URL(fileURLWithPath: inputPath),
                                to: URL(fileURLWithPath: inputPath + ".compressed.bak"))
                            try? FileManager.default.removeItem(at: URL(fileURLWithPath: inputPath))
                        }
                        try FileManager.default.moveItem(
                            at: URL(fileURLWithPath: tempFinalPath),
                            to: URL(fileURLWithPath: inputPath))
                        Logger.info("Replaced original file with sparsely decompressed version.")
                    } else {
                        // If outputPath was specified, move it there (overwrite if needed)
                        try? FileManager.default.removeItem(
                            at: URL(fileURLWithPath: finalOutputPath))  // Remove existing if overwriting
                        try FileManager.default.moveItem(
                            at: URL(fileURLWithPath: tempFinalPath),
                            to: URL(fileURLWithPath: finalOutputPath))
                        Logger.info("Moved sparsely decompressed file to: \(finalOutputPath)")
                    }
                    return true
                } else {
                    Logger.error(
                        "Validation failed: Decompressed file header is invalid or file couldn't be read. Cleaning up."
                    )
                    try? FileManager.default.removeItem(atPath: tempFinalPath)
                    return false
                }
            } else {
                Logger.error(
                    "Piped decompression failed: Output file '\(tempFinalPath)' not found after dd completed."
                )
                return false
            }

        } catch {
            Logger.error("Error running decompression pipe command: \(error)")
            try? FileManager.default.removeItem(atPath: tempFinalPath)  // Clean up on error
            return false
        }
    }

    // Helper function to get actual disk usage of a file
    private func getActualDiskUsage(path: String) -> UInt64 {
        let task = Process()
        task.executableURL = URL(fileURLWithPath: "/usr/bin/du")
        task.arguments = ["-k", path]  // -k for 1024-byte blocks

        let pipe = Pipe()
        task.standardOutput = pipe

        do {
            try task.run()
            task.waitUntilExit()

            let data = pipe.fileHandleForReading.readDataToEndOfFile()
            if let output = String(data: data, encoding: .utf8),
                let size = UInt64(output.split(separator: "\t").first ?? "0")
            {
                return size * 1024  // Convert from KB to bytes
            }
        } catch {
            Logger.error("Failed to get actual disk usage: \(error)")
        }

        return 0
    }

    // New push method
    public func push(
        vmDirPath: String,
        imageName: String,
        tags: [String],
        chunkSizeMb: Int = 512,
        verbose: Bool = false,
        dryRun: Bool = false,
        reassemble: Bool = false,
        singleLayer: Bool = false,
        legacy: Bool = false
    ) async throws {
        if !legacy {
            try await pushOCI(
                vmDirPath: vmDirPath,
                imageName: imageName,
                tags: tags,
                chunkSizeMb: chunkSizeMb,
                singleLayer: singleLayer,
                verbose: verbose,
                dryRun: dryRun
            )
            return
        }
        Logger.debug(
            "Pushing VM to registry",
            metadata: [
                "vm_path": vmDirPath,
                "imageName": imageName,
                "tags": "\(tags.joined(separator: ", "))",  // Log all tags
                "registry": registry,
                "organization": organization,
                "chunk_size": "\(chunkSizeMb)MB",
                "dry_run": "\(dryRun)",
                "reassemble": "\(reassemble)",
            ])

        // Check for credentials if not in dry-run mode
        if !dryRun {
            try requirePushCredentials()
        }

        // Remove tag parsing here, imageName is now passed directly
        // let components = image.split(separator: ":") ...
        // let imageTag = String(tag)

        // Get authentication token only if not in dry-run mode
        var token: String = ""
        if !dryRun {
            Logger.debug("Getting registry authentication token")
            token = try await getToken(
                repository: "\(self.organization)/\(imageName)",
                scopes: ["pull", "push"],
                requireAllScopes: true)  // Require push scope, don't fall back to pull-only
        } else {
            Logger.info("Dry run mode: skipping authentication token request")
        }

        // Create working directory inside the VM folder for caching/resuming
        let workDir = URL(fileURLWithPath: vmDirPath).appendingPathComponent(".lume_push_cache")
        try FileManager.default.createDirectory(at: workDir, withIntermediateDirectories: true)
        Logger.info("Using push cache directory: \(workDir.path)")

        // Get VM files that need to be pushed using vmDirPath
        let diskPath = URL(fileURLWithPath: vmDirPath).appendingPathComponent("disk.img")
        let configPath = URL(fileURLWithPath: vmDirPath).appendingPathComponent("config.json")
        let nvramPath = URL(fileURLWithPath: vmDirPath).appendingPathComponent("nvram.bin")

        var layers: [OCIManifestLayer] = []
        var uncompressedDiskSize: UInt64? = nil

        // Process config.json
        let cachedConfigPath = workDir.appendingPathComponent("config.json")
        var configDigest: String? = nil
        var configSize: Int? = nil

        if FileManager.default.fileExists(atPath: cachedConfigPath.path) {
            Logger.info("Using cached config.json")
            do {
                let configData = try Data(contentsOf: cachedConfigPath)
                configDigest = "sha256:" + configData.sha256String()
                configSize = configData.count
                // Try to get uncompressed disk size from cached config
                if let vmConfig = try? JSONDecoder().decode(VMConfig.self, from: configData) {
                    uncompressedDiskSize = vmConfig.diskSize
                    Logger.info(
                        "Found disk size in cached config: \(uncompressedDiskSize ?? 0) bytes")
                }
            } catch {
                Logger.error("Failed to read cached config.json: \(error). Will re-process.")
                // Force re-processing by leaving configDigest nil
            }
        } else if FileManager.default.fileExists(atPath: configPath.path) {
            Logger.info("Processing config.json")
            let configData = try Data(contentsOf: configPath)
            configDigest = "sha256:" + configData.sha256String()
            configSize = configData.count
            try configData.write(to: cachedConfigPath)  // Save to cache
            // Try to get uncompressed disk size from original config
            if let vmConfig = try? JSONDecoder().decode(VMConfig.self, from: configData) {
                uncompressedDiskSize = vmConfig.diskSize
                Logger.info("Found disk size in config: \(uncompressedDiskSize ?? 0) bytes")
            }
        }

        if var digest = configDigest, let size = configSize {  // Use 'var' to modify if uploaded
            if !dryRun {
                // Upload only if not in dry-run mode and blob doesn't exist
                if !(try await blobExists(
                    repository: "\(self.organization)/\(imageName)", digest: digest, token: token))
                {
                    Logger.info("Uploading config.json blob")
                    let configData = try Data(contentsOf: cachedConfigPath)  // Read from cache for upload
                    digest = try await uploadBlobFromData(
                        repository: "\(self.organization)/\(imageName)",
                        data: configData,
                        token: token
                    )
                } else {
                    Logger.info("Config blob already exists on registry")
                }
            }
            // Add config layer
            layers.append(
                OCIManifestLayer(
                    mediaType: "application/vnd.oci.image.config.v1+json",
                    size: size,
                    digest: digest
                ))
        }

        // Process nvram.bin
        let cachedNvramPath = workDir.appendingPathComponent("nvram.bin")
        var nvramDigest: String? = nil
        var nvramSize: Int? = nil

        if FileManager.default.fileExists(atPath: cachedNvramPath.path) {
            Logger.info("Using cached nvram.bin")
            do {
                let nvramData = try Data(contentsOf: cachedNvramPath)
                nvramDigest = "sha256:" + nvramData.sha256String()
                nvramSize = nvramData.count
            } catch {
                Logger.error("Failed to read cached nvram.bin: \(error). Will re-process.")
            }
        } else if FileManager.default.fileExists(atPath: nvramPath.path) {
            Logger.info("Processing nvram.bin")
            let nvramData = try Data(contentsOf: nvramPath)
            nvramDigest = "sha256:" + nvramData.sha256String()
            nvramSize = nvramData.count
            try nvramData.write(to: cachedNvramPath)  // Save to cache
        }

        if var digest = nvramDigest, let size = nvramSize {  // Use 'var'
            if !dryRun {
                // Upload only if not in dry-run mode and blob doesn't exist
                if !(try await blobExists(
                    repository: "\(self.organization)/\(imageName)", digest: digest, token: token))
                {
                    Logger.info("Uploading nvram.bin blob")
                    let nvramData = try Data(contentsOf: cachedNvramPath)  // Read from cache
                    digest = try await uploadBlobFromData(
                        repository: "\(self.organization)/\(imageName)",
                        data: nvramData,
                        token: token
                    )
                } else {
                    Logger.info("NVRAM blob already exists on registry")
                }
            }
            // Add nvram layer
            layers.append(
                OCIManifestLayer(
                    mediaType: "application/octet-stream",
                    size: size,
                    digest: digest
                ))
        }

        // Process disk.img
        if FileManager.default.fileExists(atPath: diskPath.path) {
            let diskAttributes = try FileManager.default.attributesOfItem(atPath: diskPath.path)
            let diskSize = diskAttributes[.size] as? UInt64 ?? 0
            let actualDiskSize = uncompressedDiskSize ?? diskSize
            Logger.info(
                "Processing disk.img in chunks",
                metadata: [
                    "disk_path": diskPath.path, "disk_size": "\(diskSize) bytes",
                    "actual_size": "\(actualDiskSize) bytes", "chunk_size": "\(chunkSizeMb)MB",
                ])
            let chunksDir = workDir.appendingPathComponent("disk.img.parts")
            try FileManager.default.createDirectory(
                at: chunksDir, withIntermediateDirectories: true)
            let chunkSizeBytes = chunkSizeMb * 1024 * 1024
            let totalChunks = Int((diskSize + UInt64(chunkSizeBytes) - 1) / UInt64(chunkSizeBytes))
            Logger.info("Splitting disk into \(totalChunks) chunks")
            let fileHandle = try FileHandle(forReadingFrom: diskPath)
            defer { try? fileHandle.close() }
            var pushedDiskLayers: [(index: Int, layer: OCIManifestLayer)] = []
            var diskChunks: [(index: Int, path: URL, digest: String)] = []

            try await withThrowingTaskGroup(of: (Int, OCIManifestLayer, URL, String).self) {
                group in
                let maxConcurrency = 4
                for chunkIndex in 0..<totalChunks {
                    if chunkIndex >= maxConcurrency {
                        if let res = try await group.next() {
                            pushedDiskLayers.append((res.0, res.1))
                            diskChunks.append((res.0, res.2, res.3))
                        }
                    }
                    group.addTask { [token, verbose, dryRun, organization, imageName] in
                        let chunkIndex = chunkIndex
                        let chunkPath = chunksDir.appendingPathComponent("chunk.\(chunkIndex)")
                        let metadataPath = chunksDir.appendingPathComponent(
                            "chunk_metadata.\(chunkIndex).json")
                        var layer: OCIManifestLayer? = nil
                        var finalCompressedDigest: String? = nil
                        if FileManager.default.fileExists(atPath: metadataPath.path),
                            FileManager.default.fileExists(atPath: chunkPath.path)
                        {
                            do {
                                let metadataData = try Data(contentsOf: metadataPath)
                                let metadata = try JSONDecoder().decode(
                                    ChunkMetadata.self, from: metadataData)
                                Logger.info(
                                    "Resuming chunk \(chunkIndex + 1)/\(totalChunks) from cache")
                                finalCompressedDigest = metadata.compressedDigest
                                if !dryRun {
                                    if !(try await self.blobExists(
                                        repository: "\(organization)/\(imageName)",
                                        digest: metadata.compressedDigest, token: token))
                                    {
                                        Logger.info("Uploading cached chunk \(chunkIndex + 1) blob")
                                        _ = try await self.uploadBlobFromPath(
                                            repository: "\(organization)/\(imageName)",
                                            path: chunkPath, digest: metadata.compressedDigest,
                                            token: token)
                                    } else {
                                        Logger.info(
                                            "Chunk \(chunkIndex + 1) blob already exists on registry"
                                        )
                                    }
                                }
                                layer = OCIManifestLayer(
                                    mediaType: "application/octet-stream+lz4",
                                    size: metadata.compressedSize,
                                    digest: metadata.compressedDigest,
                                    uncompressedSize: metadata.uncompressedSize,
                                    uncompressedContentDigest: metadata.uncompressedDigest)
                            } catch {
                                Logger.info(
                                    "Failed to load cached metadata/chunk for index \(chunkIndex): \(error). Re-processing."
                                )
                                finalCompressedDigest = nil
                                layer = nil
                            }
                        }
                        if layer == nil {
                            Logger.debug("Processing chunk \(chunkIndex + 1)/\(totalChunks)")
                            let localFileHandle = try FileHandle(forReadingFrom: diskPath)
                            defer { try? localFileHandle.close() }
                            try localFileHandle.seek(toOffset: UInt64(chunkIndex * chunkSizeBytes))
                            let chunkData =
                                try localFileHandle.read(upToCount: chunkSizeBytes) ?? Data()
                            let uncompressedSize = UInt64(chunkData.count)
                            let uncompressedDigest = "sha256:" + chunkData.sha256String()
                            let compressedData =
                                try (chunkData as NSData).compressed(using: .lz4) as Data
                            let compressedSize = compressedData.count
                            let compressedDigest = "sha256:" + compressedData.sha256String()
                            try compressedData.write(to: chunkPath)
                            let metadata = ChunkMetadata(
                                uncompressedDigest: uncompressedDigest,
                                uncompressedSize: uncompressedSize,
                                compressedDigest: compressedDigest, compressedSize: compressedSize)
                            let metadataData = try JSONEncoder().encode(metadata)
                            try metadataData.write(to: metadataPath)
                            finalCompressedDigest = compressedDigest
                            if !dryRun {
                                if !(try await self.blobExists(
                                    repository: "\(organization)/\(imageName)",
                                    digest: compressedDigest, token: token))
                                {
                                    Logger.info("Uploading processed chunk \(chunkIndex + 1) blob")
                                    _ = try await self.uploadBlobFromPath(
                                        repository: "\(organization)/\(imageName)", path: chunkPath,
                                        digest: compressedDigest, token: token)
                                } else {
                                    Logger.info(
                                        "Chunk \(chunkIndex + 1) blob already exists on registry (processed fresh)"
                                    )
                                }
                            }
                            layer = OCIManifestLayer(
                                mediaType: "application/octet-stream+lz4", size: compressedSize,
                                digest: compressedDigest, uncompressedSize: uncompressedSize,
                                uncompressedContentDigest: uncompressedDigest)
                        }
                        guard let finalLayer = layer, let finalDigest = finalCompressedDigest else {
                            throw PushError.blobUploadFailed
                        }
                        if verbose {
                            Logger.info("Finished chunk \(chunkIndex + 1)/\(totalChunks)")
                        }
                        return (chunkIndex, finalLayer, chunkPath, finalDigest)
                    }
                }
                for try await (index, layer, path, digest) in group {
                    pushedDiskLayers.append((index, layer))
                    diskChunks.append((index, path, digest))
                }
            }
            layers.append(
                contentsOf: pushedDiskLayers.sorted { $0.index < $1.index }.map { $0.layer })
            diskChunks.sort { $0.index < $1.index }
            Logger.info("All disk chunks processed successfully")

            // --- Calculate Total Upload Size & Initialize Tracker ---
            if !dryRun {
                var totalUploadSizeBytes: Int64 = 0
                var totalUploadFiles: Int = 0
                // Add config size if it exists
                if let size = configSize {
                    totalUploadSizeBytes += Int64(size)
                    totalUploadFiles += 1
                }
                // Add nvram size if it exists
                if let size = nvramSize {
                    totalUploadSizeBytes += Int64(size)
                    totalUploadFiles += 1
                }
                // Add sizes of all compressed disk chunks
                let allChunkSizes = diskChunks.compactMap {
                    try? FileManager.default.attributesOfItem(atPath: $0.path.path)[.size] as? Int64
                        ?? 0
                }
                totalUploadSizeBytes += allChunkSizes.reduce(0, +)
                totalUploadFiles += totalChunks  // Use totalChunks calculated earlier

                if totalUploadSizeBytes > 0 {
                    Logger.info(
                        "Uploading \(totalUploadFiles) files (\(ProgressFormat.bytes(totalUploadSizeBytes)))"
                    )
                    await uploadProgress.setTotal(totalUploadSizeBytes, files: totalUploadFiles)
                } else {
                    Logger.info("No files marked for upload.")
                }
            }
            // --- End Size Calculation & Init ---

            // Perform reassembly verification if requested in dry-run mode
            if dryRun && reassemble {
                Logger.info("=== REASSEMBLY MODE ===")
                Logger.info("Reassembling chunks to verify integrity...")
                let reassemblyDir = workDir.appendingPathComponent("reassembly")
                try FileManager.default.createDirectory(
                    at: reassemblyDir, withIntermediateDirectories: true)
                let reassembledFile = reassemblyDir.appendingPathComponent("reassembled_disk.img")

                // Pre-allocate a sparse file with the correct size
                Logger.info(
                    "Pre-allocating sparse file of \(ByteCountFormatter.string(fromByteCount: Int64(actualDiskSize), countStyle: .file))..."
                )
                if FileManager.default.fileExists(atPath: reassembledFile.path) {
                    try FileManager.default.removeItem(at: reassembledFile)
                }
                guard FileManager.default.createFile(atPath: reassembledFile.path, contents: nil)
                else {
                    throw PushError.fileCreationFailed(reassembledFile.path)
                }

                let outputHandle = try FileHandle(forWritingTo: reassembledFile)
                defer { try? outputHandle.close() }

                // Set the file size without writing data (creates a sparse file)
                try outputHandle.truncate(atOffset: actualDiskSize)

                // Track reassembly progress
                var reassemblyProgressLogger = ProgressLogger(threshold: 0.05)
                var currentOffset: UInt64 = 0

                // Process each chunk in order
                for (index, cachedChunkPath, _) in diskChunks.sorted(by: { $0.index < $1.index }) {
                    Logger.debug(
                        "Decompressing & writing part \(index + 1)/\(diskChunks.count): \(cachedChunkPath.lastPathComponent) at offset \(currentOffset)..."
                    )

                    // Always seek to the correct position
                    try outputHandle.seek(toOffset: currentOffset)

                    // Decompress and write the chunk
                    let decompressedBytesWritten = try decompressChunkAndWriteSparse(
                        inputPath: cachedChunkPath.path,
                        outputHandle: outputHandle,
                        startOffset: currentOffset
                    )

                    currentOffset += decompressedBytesWritten
                    reassemblyProgressLogger.logProgress(
                        current: Double(currentOffset) / Double(actualDiskSize),
                        context: "Reassembling"
                    )

                    // Ensure data is written before processing next part
                    try outputHandle.synchronize()
                }

                // Finalize progress
                reassemblyProgressLogger.logProgress(current: 1.0, context: "Reassembling")
                Logger.info("")  // Newline

                // Close handle before post-processing
                try outputHandle.close()

                // Optimize sparseness if on macOS
                let optimizedFile = reassemblyDir.appendingPathComponent("optimized_disk.img")
                if FileManager.default.fileExists(atPath: "/bin/cp") {
                    Logger.info("Optimizing sparse file representation...")

                    let process = Process()
                    process.executableURL = URL(fileURLWithPath: "/bin/cp")
                    process.arguments = ["-c", reassembledFile.path, optimizedFile.path]

                    do {
                        try process.run()
                        process.waitUntilExit()

                        if process.terminationStatus == 0 {
                            // Get sizes of original and optimized files
                            let optimizedSize =
                                (try? FileManager.default.attributesOfItem(
                                    atPath: optimizedFile.path)[.size] as? UInt64) ?? 0
                            let originalUsage = getActualDiskUsage(path: reassembledFile.path)
                            let optimizedUsage = getActualDiskUsage(path: optimizedFile.path)

                            Logger.info(
                                "Sparse optimization results: Before: \(ByteCountFormatter.string(fromByteCount: Int64(originalUsage), countStyle: .file)) actual usage, After: \(ByteCountFormatter.string(fromByteCount: Int64(optimizedUsage), countStyle: .file)) actual usage (Apparent size: \(ByteCountFormatter.string(fromByteCount: Int64(optimizedSize), countStyle: .file)))"
                            )

                            // Replace original with optimized version
                            try FileManager.default.removeItem(at: reassembledFile)
                            try FileManager.default.moveItem(
                                at: optimizedFile, to: reassembledFile)
                            Logger.info("Using sparse-optimized file for verification")
                        } else {
                            Logger.info(
                                "Sparse optimization failed, using original file for verification")
                            try? FileManager.default.removeItem(at: optimizedFile)
                        }
                    } catch {
                        Logger.info(
                            "Error during sparse optimization: \(error.localizedDescription)")
                        try? FileManager.default.removeItem(at: optimizedFile)
                    }
                }

                // Verification step
                Logger.info("Verifying reassembled file...")
                let originalSize = diskSize
                let originalDigest = calculateSHA256(filePath: diskPath.path)
                let reassembledAttributes = try FileManager.default.attributesOfItem(
                    atPath: reassembledFile.path)
                let reassembledSize = reassembledAttributes[.size] as? UInt64 ?? 0
                let reassembledDigest = calculateSHA256(filePath: reassembledFile.path)

                // Check actual disk usage
                let originalActualSize = getActualDiskUsage(path: diskPath.path)
                let reassembledActualSize = getActualDiskUsage(path: reassembledFile.path)

                // Report results
                Logger.info("Results:")
                Logger.info(
                    "  Original size: \(ByteCountFormatter.string(fromByteCount: Int64(originalSize), countStyle: .file)) (\(originalSize) bytes)"
                )
                Logger.info(
                    "  Reassembled size: \(ByteCountFormatter.string(fromByteCount: Int64(reassembledSize), countStyle: .file)) (\(reassembledSize) bytes)"
                )
                Logger.info("  Original digest: \(originalDigest)")
                Logger.info("  Reassembled digest: \(reassembledDigest)")
                Logger.info(
                    "  Original: Apparent size: \(ByteCountFormatter.string(fromByteCount: Int64(originalSize), countStyle: .file)), Actual disk usage: \(ByteCountFormatter.string(fromByteCount: Int64(originalActualSize), countStyle: .file))"
                )
                Logger.info(
                    "  Reassembled: Apparent size: \(ByteCountFormatter.string(fromByteCount: Int64(reassembledSize), countStyle: .file)), Actual disk usage: \(ByteCountFormatter.string(fromByteCount: Int64(reassembledActualSize), countStyle: .file))"
                )

                // Determine if verification was successful
                if originalDigest == reassembledDigest {
                    Logger.info("✅ VERIFICATION SUCCESSFUL: Files are identical")
                } else {
                    Logger.info("❌ VERIFICATION FAILED: Files differ")

                    if originalSize != reassembledSize {
                        Logger.info(
                            "  Size mismatch: Original \(originalSize) bytes, Reassembled \(reassembledSize) bytes"
                        )
                    }

                    // Check sparse file characteristics
                    Logger.info("Attempting to identify differences...")
                    Logger.info(
                        "NOTE: This might be a sparse file issue. The content may be identical, but sparse regions"
                    )
                    Logger.info(
                        "      may be handled differently between the original and reassembled files."
                    )

                    if originalActualSize > 0 {
                        let diffPercentage =
                            ((Double(reassembledActualSize) - Double(originalActualSize))
                                / Double(originalActualSize)) * 100.0
                        Logger.info(
                            "  Disk usage difference: \(String(format: "%.2f", diffPercentage))%")

                        if diffPercentage < -40 {
                            Logger.info(
                                "  ⚠️ WARNING: Reassembled disk uses significantly less space (>40% difference)."
                            )
                            Logger.info(
                                "  This indicates sparse regions weren't properly preserved and may affect VM functionality."
                            )
                        } else if diffPercentage < -10 {
                            Logger.info(
                                "  ⚠️ WARNING: Reassembled disk uses less space (10-40% difference)."
                            )
                            Logger.info(
                                "  Some sparse regions may not be properly preserved but VM might still function correctly."
                            )
                        } else if diffPercentage > 10 {
                            Logger.info(
                                "  ⚠️ WARNING: Reassembled disk uses more space (>10% difference).")
                            Logger.info(
                                "  This is unusual and may indicate improper sparse file handling.")
                        } else {
                            Logger.info(
                                "  ✓ Disk usage difference is minimal (<10%). VM likely to function correctly."
                            )
                        }
                    }

                    // Offer recovery option
                    if originalDigest != reassembledDigest {
                        Logger.info("")
                        Logger.info("===== ATTEMPTING RECOVERY ACTION =====")
                        Logger.info(
                            "Since verification failed, trying direct copy as a fallback method.")

                        let fallbackFile = reassemblyDir.appendingPathComponent("fallback_disk.img")
                        Logger.info("Creating fallback disk image at: \(fallbackFile.path)")

                        // Try rsync first
                        let rsyncProcess = Process()
                        rsyncProcess.executableURL = URL(fileURLWithPath: "/usr/bin/rsync")
                        rsyncProcess.arguments = [
                            "-aS", "--progress", diskPath.path, fallbackFile.path,
                        ]

                        do {
                            try rsyncProcess.run()
                            rsyncProcess.waitUntilExit()

                            if rsyncProcess.terminationStatus == 0 {
                                Logger.info(
                                    "Direct copy completed with rsync. Fallback image available at: \(fallbackFile.path)"
                                )
                            } else {
                                // Try cp -c as fallback
                                Logger.info("Rsync failed. Attempting with cp -c command...")
                                let cpProcess = Process()
                                cpProcess.executableURL = URL(fileURLWithPath: "/bin/cp")
                                cpProcess.arguments = ["-c", diskPath.path, fallbackFile.path]

                                try cpProcess.run()
                                cpProcess.waitUntilExit()

                                if cpProcess.terminationStatus == 0 {
                                    Logger.info(
                                        "Direct copy completed with cp -c. Fallback image available at: \(fallbackFile.path)"
                                    )
                                } else {
                                    Logger.info("All recovery attempts failed.")
                                }
                            }
                        } catch {
                            Logger.info(
                                "Error during recovery attempts: \(error.localizedDescription)")
                            Logger.info("All recovery attempts failed.")
                        }
                    }
                }

                Logger.info("Reassembled file is available at: \(reassembledFile.path)")
            }
        }

        // --- Manifest Creation & Push ---
        let manifest = createManifest(
            layers: layers,
            configLayerIndex: layers.firstIndex(where: {
                $0.mediaType == "application/vnd.oci.image.config.v1+json"
            }),
            uncompressedDiskSize: uncompressedDiskSize
        )

        // The uploads are done: leave their summary line above what follows.
        await uploadProgress.finish()

        // Push manifest only if not in dry-run mode
        if !dryRun {
            Logger.info("Pushing manifest(s)")
            // Serialize the manifest dictionary to Data first
            let manifestData = try JSONSerialization.data(
                withJSONObject: manifest, options: [.prettyPrinted, .sortedKeys])

            // Loop through tags to push the same manifest data
            for tag in tags {
                Logger.info("Pushing manifest for tag: \(tag)")
                try await pushManifest(
                    repository: "\(self.organization)/\(imageName)",
                    tag: tag,  // Use the current tag from the loop
                    manifest: manifestData,  // Pass the serialized Data
                    token: token  // Token should be in scope here now
                )
            }
        }

        // Clean up cache directory only on successful non-dry-run push
    }

    private func createManifest(
        layers: [OCIManifestLayer], configLayerIndex: Int?, uncompressedDiskSize: UInt64?
    ) -> [String: Any] {
        var manifest: [String: Any] = [
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "layers": layers.map { layer in
                var layerDict: [String: Any] = [
                    "mediaType": layer.mediaType,
                    "size": layer.size,
                    "digest": layer.digest,
                ]

                if let uncompressedSize = layer.uncompressedSize {
                    var annotations: [String: String] = [:]
                    annotations["org.trycua.lume.uncompressed-size"] = "\(uncompressedSize)"  // Updated prefix

                    if let digest = layer.uncompressedContentDigest {
                        annotations["org.trycua.lume.uncompressed-content-digest"] = digest  // Updated prefix
                    }

                    layerDict["annotations"] = annotations
                }

                return layerDict
            },
        ]

        // Add config reference if available
        if let configIndex = configLayerIndex {
            let configLayer = layers[configIndex]
            manifest["config"] = [
                "mediaType": configLayer.mediaType,
                "size": configLayer.size,
                "digest": configLayer.digest,
            ]
        }

        // Add annotations
        var annotations: [String: String] = [:]
        annotations["org.trycua.lume.upload-time"] = ISO8601DateFormatter().string(from: Date())  // Updated prefix

        if let diskSize = uncompressedDiskSize {
            annotations["org.trycua.lume.uncompressed-disk-size"] = "\(diskSize)"  // Updated prefix
        }

        manifest["annotations"] = annotations

        return manifest
    }

    func uploadBlobFromData(repository: String, data: Data, token: String) async throws
        -> String
    {
        // Calculate digest
        let digest = "sha256:" + data.sha256String()

        // Check if blob already exists
        if try await blobExists(repository: repository, digest: digest, token: token) {
            Logger.debug("Blob already exists: \(digest)")
            return digest
        }

        // Initiate upload
        let uploadURL = try await startBlobUpload(repository: repository, token: token)

        // Upload blob
        try await uploadBlob(url: uploadURL, data: data, digest: digest, token: token)

        // Report progress
        await uploadProgress.addProgress(Int64(data.count))

        return digest
    }

    func uploadBlobFromPath(
        repository: String, path: URL, digest: String, token: String,
        onProgress: (@Sendable (Int64, Int64) -> Void)? = nil
    ) async throws -> String {
        // Check if blob already exists
        if try await blobExists(repository: repository, digest: digest, token: token) {
            Logger.debug("Blob already exists: \(digest)")
            return digest
        }

        // Initiate upload
        let uploadURL = try await startBlobUpload(repository: repository, token: token)

        // Upload blob from file with progress tracking
        try await uploadBlobFromFile(
            url: uploadURL, filePath: path, digest: digest, token: token,
            onProgress: onProgress)

        // Report progress to legacy tracker
        let attrs = try FileManager.default.attributesOfItem(atPath: path.path)
        let size = attrs[.size] as? Int64 ?? 0
        await uploadProgress.addProgress(size)

        return digest
    }

    private func blobExists(repository: String, digest: String, token: String) async throws -> Bool
    {
        let url = URL(string: "https://\(registry)/v2/\(repository)/blobs/\(digest)")!
        var request = URLRequest(url: url)
        request.httpMethod = "HEAD"
        authorize(&request, token: token)

        let (_, response) = try await send(request)

        if let httpResponse = response as? HTTPURLResponse {
            return httpResponse.statusCode == 200
        }

        return false
    }

    private func startBlobUpload(repository: String, token: String) async throws -> URL {
        let url = URL(string: "https://\(registry)/v2/\(repository)/blobs/uploads/")!
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        authorize(&request, token: token)
        request.setValue("0", forHTTPHeaderField: "Content-Length")  // Explicitly set Content-Length to 0 for POST

        let (_, response) = try await send(request)

        guard let httpResponse = response as? HTTPURLResponse,
            httpResponse.statusCode == 202,
            let locationString = httpResponse.value(forHTTPHeaderField: "Location")
        else {
            // Log response details on failure
            let responseBody =
                String(
                    data: (try? await send(request).0) ?? Data(),
                    encoding: .utf8) ?? "(No Body)"
            Logger.error(
                "Failed to initiate blob upload. Status: \( (response as? HTTPURLResponse)?.statusCode ?? 0 ). Headers: \( (response as? HTTPURLResponse)?.allHeaderFields ?? [:] ). Body: \(responseBody)"
            )
            throw PushError.uploadInitiationFailed
        }

        // Construct the base URL for the registry
        guard let baseRegistryURL = URL(string: "https://\(registry)") else {
            Logger.error("Failed to create base registry URL from: \(registry)")
            throw PushError.invalidURL
        }

        // Create the final upload URL, resolving the location against the base URL
        guard let uploadURL = URL(string: locationString, relativeTo: baseRegistryURL) else {
            Logger.error(
                "Failed to create absolute upload URL from location: \(locationString) relative to base: \(baseRegistryURL.absoluteString)"
            )
            throw PushError.invalidURL
        }

        Logger.debug("Blob upload initiated. Upload URL: \(uploadURL.absoluteString)")
        return uploadURL.absoluteURL  // Ensure it's absolute
    }

    /// Upload a blob from a file path with real byte-level progress tracking.
    private func uploadBlobFromFile(
        url: URL, filePath: URL, digest: String, token: String,
        onProgress: (@Sendable (Int64, Int64) -> Void)? = nil
    ) async throws {
        var components = URLComponents(url: url, resolvingAgainstBaseURL: true)!
        var queryItems = components.queryItems ?? []
        queryItems.append(URLQueryItem(name: "digest", value: digest))
        components.queryItems = queryItems

        guard let uploadURL = components.url else {
            throw PushError.invalidURL
        }

        let attrs = try FileManager.default.attributesOfItem(atPath: filePath.path)
        let fileSize = attrs[.size] as? Int64 ?? 0

        var request = URLRequest(url: uploadURL)
        request.httpMethod = "PUT"
        request.timeoutInterval = 3600
        authorize(&request, token: token)
        request.setValue("application/octet-stream", forHTTPHeaderField: "Content-Type")
        request.setValue("\(fileSize)", forHTTPHeaderField: "Content-Length")

        let config = URLSessionConfiguration.default
        config.timeoutIntervalForRequest = 3600
        config.timeoutIntervalForResource = 7200

        let delegate = UploadProgressDelegate(
            totalBytes: fileSize, onProgress: onProgress)
        config.protocolClasses = urlProtocolClasses ?? config.protocolClasses
        let session = URLSession(configuration: config, delegate: delegate, delegateQueue: nil)
        defer { session.finishTasksAndInvalidate() }

        let (_, response) = try await session.upload(for: request, fromFile: filePath)

        guard let httpResponse = response as? HTTPURLResponse, httpResponse.statusCode == 201 else {
            throw PushError.blobUploadFailed
        }
    }

    private func uploadBlob(url: URL, data: Data, digest: String, token: String) async throws {
        var components = URLComponents(url: url, resolvingAgainstBaseURL: true)!

        // Add digest parameter
        var queryItems = components.queryItems ?? []
        queryItems.append(URLQueryItem(name: "digest", value: digest))
        components.queryItems = queryItems

        guard let uploadURL = components.url else {
            throw PushError.invalidURL
        }

        var request = URLRequest(url: uploadURL)
        request.httpMethod = "PUT"
        request.timeoutInterval = 3600  // 1 hour for large blob uploads
        authorize(&request, token: token)
        request.setValue("application/octet-stream", forHTTPHeaderField: "Content-Type")
        request.setValue("\(data.count)", forHTTPHeaderField: "Content-Length")
        request.httpBody = data

        let config = URLSessionConfiguration.default
        config.timeoutIntervalForRequest = 3600
        config.timeoutIntervalForResource = 7200
        config.protocolClasses = urlProtocolClasses ?? config.protocolClasses
        let session = URLSession(
            configuration: config, delegate: CredentialRedirectGuard(), delegateQueue: nil)
        defer { session.finishTasksAndInvalidate() }
        let (_, response) = try await session.data(for: request)

        guard let httpResponse = response as? HTTPURLResponse, httpResponse.statusCode == 201 else {
            throw PushError.blobUploadFailed
        }
    }

    func pushManifest(repository: String, tag: String, manifest: Data, token: String)
        async throws
    {
        let url = URL(string: "https://\(registry)/v2/\(repository)/manifests/\(tag)")!
        var request = URLRequest(url: url)
        request.httpMethod = "PUT"
        authorize(&request, token: token)
        request.setValue(
            "application/vnd.oci.image.manifest.v1+json", forHTTPHeaderField: "Content-Type")
        request.httpBody = manifest

        let (_, response) = try await send(request)

        guard let httpResponse = response as? HTTPURLResponse, httpResponse.statusCode == 201 else {
            throw PushError.manifestPushFailed
        }
    }

    private func resolveCredentials() -> RegistryCredentials? {
        RegistryCredentials.resolve(
            registry: registry, username: username, password: password, environment: environment)
    }

    /// Adds the registry token, but only to a request that goes to the registry.
    /// Upload URLs come from the registry's response and may name another host.
    private func authorize(_ request: inout URLRequest, token: String) {
        guard !token.isEmpty, let origin = HTTPOrigin(url: request.url),
            origin == HTTPOrigin(registry: registry)
        else { return }
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
    }

    /// Sends a registry request without letting a redirect carry its credentials away.
    private func send(_ request: URLRequest) async throws -> (Data, URLResponse) {
        let redirectGuard = CredentialRedirectGuard()
        guard let urlProtocolClasses else {
            return try await URLSession.shared.data(for: request, delegate: redirectGuard)
        }
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = urlProtocolClasses
        let session = URLSession(configuration: config)
        defer { session.finishTasksAndInvalidate() }
        return try await session.data(for: request, delegate: redirectGuard)
    }

    private func requirePushCredentials() throws {
        guard resolveCredentials() == nil else { return }
        if HTTPOrigin(registry: registry) == .ghcr {
            Logger.error(
                "Missing GitHub credentials. Set GITHUB_USERNAME and GITHUB_TOKEN env vars.")
            Logger.error("Your token must have 'packages:read' and 'packages:write' permissions")
        } else {
            Logger.error(
                "No credentials for \(registry). GITHUB_USERNAME and GITHUB_TOKEN are only used for ghcr.io."
            )
        }
        throw PushError.authenticationFailed
    }

    // Add these helper methods for dry-run and reassemble implementation

    // NEW Helper function using Compression framework and sparse writing
    private func decompressChunkAndWriteSparse(
        inputPath: String, outputHandle: FileHandle, startOffset: UInt64
    ) throws -> UInt64 {
        guard FileManager.default.fileExists(atPath: inputPath) else {
            throw PullError.layerDownloadFailed(
                URL(fileURLWithPath: inputPath).lastPathComponent)
        }

        let sourceData = try Data(
            contentsOf: URL(fileURLWithPath: inputPath), options: .alwaysMapped)
        var currentWriteOffset = startOffset
        var totalDecompressedBytes: UInt64 = 0
        var sourceReadOffset = 0  // Keep track of how much compressed data we've provided

        // Use the initializer with the readingFrom closure
        let filter = try InputFilter(.decompress, using: .lz4) { (length: Int) -> Data? in
            let bytesAvailable = sourceData.count - sourceReadOffset
            if bytesAvailable == 0 {
                return nil  // No more data
            }
            let bytesToRead = min(length, bytesAvailable)
            let chunk = sourceData.subdata(in: sourceReadOffset..<sourceReadOffset + bytesToRead)
            sourceReadOffset += bytesToRead
            return chunk
        }

        // Process the decompressed output by reading from the filter
        while let decompressedData = try filter.readData(ofLength: Self.holeGranularityBytes) {
            if Task.isCancelled { throw CancellationError() }
            if decompressedData.isEmpty { break }  // End of stream

            // Check if the chunk is all zeros
            if decompressedData.count == Self.holeGranularityBytes
                && decompressedData == Self.zeroChunk
            {
                // It's a zero chunk, just advance the offset, don't write
                currentWriteOffset += UInt64(decompressedData.count)
            } else {
                // Not a zero chunk (or a partial chunk at the end), write it
                try outputHandle.seek(toOffset: currentWriteOffset)
                try outputHandle.write(contentsOf: decompressedData)
                currentWriteOffset += UInt64(decompressedData.count)
            }
            totalDecompressedBytes += UInt64(decompressedData.count)
        }

        // No explicit finalize needed when initialized with source data

        return totalDecompressedBytes
    }

    // Helper function to calculate SHA256 hash of a file
    private func calculateSHA256(filePath: String) -> String {
        guard FileManager.default.fileExists(atPath: filePath) else {
            return "file-not-found"
        }

        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/shasum")
        process.arguments = ["-a", "256", filePath]

        let outputPipe = Pipe()
        process.standardOutput = outputPipe

        do {
            try process.run()
            process.waitUntilExit()

            if let data = try outputPipe.fileHandleForReading.readToEnd(),
                let output = String(data: data, encoding: .utf8)
            {
                return output.components(separatedBy: " ").first ?? "hash-calculation-failed"
            }
        } catch {
            Logger.error("SHA256 calculation failed: \(error)")
        }

        return "hash-calculation-failed"
    }

    // MARK: - OCI-Compliant Format Support

    /// Gzip-compress a file using in-process zlib (streaming, sparse-aware).
    /// Computes SHA256 digests for both uncompressed and compressed data in a single pass.
    private func gzipFile(
        inputPath: URL, outputPath: URL,
        onProgress: ((_ bytesRead: UInt64, _ totalBytes: UInt64) -> Void)? = nil
    ) throws -> (
        compressedDigest: String, compressedSize: Int,
        uncompressedDigest: String, uncompressedSize: UInt64
    ) {
        let inputHandle = try FileHandle(forReadingFrom: inputPath)
        defer { try? inputHandle.close() }

        let uncompressedAttrs = try FileManager.default.attributesOfItem(atPath: inputPath.path)
        let uncompressedSize = uncompressedAttrs[.size] as? UInt64 ?? 0

        FileManager.default.createFile(atPath: outputPath.path, contents: nil)
        let outputHandle = try FileHandle(forWritingTo: outputPath)
        defer { try? outputHandle.close() }

        // Initialize zlib with gzip format (windowBits = MAX_WBITS + 16 = 31)
        var stream = CZlib.z_stream()
        let initResult = CZlib.deflateInit2_(
            &stream,
            Z_DEFAULT_COMPRESSION,
            Z_DEFLATED,
            MAX_WBITS + 16,  // gzip header/trailer
            MAX_MEM_LEVEL,
            Z_DEFAULT_STRATEGY,
            ZLIB_VERSION,
            Int32(MemoryLayout<CZlib.z_stream>.size)
        )
        guard initResult == Z_OK else {
            throw PushError.blobUploadFailed
        }
        defer { CZlib.deflateEnd(&stream) }

        // SHA256 contexts for both uncompressed and compressed data
        var uncompCtx = CC_SHA256_CTX()
        CC_SHA256_Init(&uncompCtx)
        var compCtx = CC_SHA256_CTX()
        CC_SHA256_Init(&compCtx)

        let readSize = 4 * 1024 * 1024  // 4MB blocks (matches sparse granularity)
        let outputBufSize = readSize + 1024
        let outputBuf = UnsafeMutablePointer<UInt8>.allocate(capacity: outputBufSize)
        defer { outputBuf.deallocate() }
        var totalCompressed: Int = 0
        var totalRead: UInt64 = 0

        while true {
            let inputData = inputHandle.readData(ofLength: readSize)
            let isLast = inputData.count < readSize
            totalRead += UInt64(inputData.count)
            onProgress?(totalRead, uncompressedSize)

            // Update uncompressed digest
            inputData.withUnsafeBytes { ptr in
                if let base = ptr.baseAddress {
                    CC_SHA256_Update(&uncompCtx, base, CC_LONG(inputData.count))
                }
            }

            // Compress
            try inputData.withUnsafeBytes { inputPtr in
                stream.next_in = UnsafeMutablePointer<UInt8>(
                    mutating: inputPtr.baseAddress?.assumingMemoryBound(to: UInt8.self))
                stream.avail_in = UInt32(inputData.count)

                repeat {
                    stream.next_out = outputBuf
                    stream.avail_out = UInt32(outputBufSize)

                    let status = CZlib.deflate(&stream, isLast ? Z_FINISH : Z_NO_FLUSH)
                    guard status == Z_OK || status == Z_BUF_ERROR || status == Z_STREAM_END else {
                        throw PushError.blobUploadFailed
                    }

                    let produced = outputBufSize - Int(stream.avail_out)
                    if produced > 0 {
                        CC_SHA256_Update(&compCtx, outputBuf, CC_LONG(produced))
                        try outputHandle.write(contentsOf: Data(
                            bytesNoCopy: outputBuf, count: produced, deallocator: .none))
                        totalCompressed += produced
                    }
                } while stream.avail_out == 0
            }

            if isLast { break }
        }

        // Finalize digests
        var uncompHash = [UInt8](repeating: 0, count: Int(CC_SHA256_DIGEST_LENGTH))
        CC_SHA256_Final(&uncompHash, &uncompCtx)
        let uncompressedDigest = "sha256:" + uncompHash.map { String(format: "%02x", $0) }.joined()

        var compHash = [UInt8](repeating: 0, count: Int(CC_SHA256_DIGEST_LENGTH))
        CC_SHA256_Final(&compHash, &compCtx)
        let compressedDigest = "sha256:" + compHash.map { String(format: "%02x", $0) }.joined()

        return (compressedDigest, totalCompressed, uncompressedDigest, uncompressedSize)
    }

    /// Gunzip a file to an output path.
    private func gunzipFile(inputPath: URL, outputPath: URL) throws {
        FileManager.default.createFile(atPath: outputPath.path, contents: nil)
        let outputHandle = try FileHandle(forWritingTo: outputPath)

        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/gunzip")
        process.arguments = ["-c", inputPath.path]
        process.standardOutput = outputHandle

        try process.run()
        process.waitUntilExit()
        try outputHandle.close()

        guard process.terminationStatus == 0 else {
            throw PullError.layerDownloadFailed(inputPath.lastPathComponent)
        }
    }

    /// Build the OCI config JSON blob from a VMConfig.
    private func createOCIConfigData(_ vmConfig: VMConfig) throws -> Data {
        let hardwareModel = vmConfig.hardwareModel?.base64EncodedString() ?? ""
        let machineIdentifier = vmConfig.machineIdentifier?.base64EncodedString() ?? ""

        let configObj: [String: Any] = [
            "mediatype": OCIMediaType.config,
            "os": vmConfig.os,
            "hardwareModel": hardwareModel,
            "machineIdentifier": machineIdentifier,
            "storage": [
                ["mediatype": OCIMediaType.nvram, "file": "nvram.bin"],
                ["mediatype": OCIMediaType.disk,  "file": "disk.img"],
            ],
        ]
        return try JSONSerialization.data(
            withJSONObject: configObj, options: [.prettyPrinted, .sortedKeys])
    }

    /// Build an OCI manifest dictionary.
    private func createOCIManifest(
        configDigest: String, configSize: Int,
        nvramDigest: String, nvramSize: Int,
        diskDigest: String, diskSize: Int,
        uncompressedDiskDigest: String, uncompressedDiskSize: UInt64,
        vmConfig: VMConfig?
    ) -> [String: Any] {
        // Config entry (in manifest's "config" field)
        let configEntry: [String: Any] = [
            "mediaType": OCIMediaType.config,
            "digest": configDigest,
            "size": configSize,
            "annotations": ["org.opencontainers.image.title": "config.json"],
        ]

        // NVRAM layer — stored uncompressed, title annotation only
        let nvramLayer: [String: Any] = [
            "mediaType": OCIMediaType.nvram,
            "digest": nvramDigest,
            "size": nvramSize,
            "annotations": ["org.opencontainers.image.title": "nvram.bin"],
        ]

        // Disk layer — gzip-compressed with size/digest annotations
        let diskLayer: [String: Any] = [
            "mediaType": OCIMediaType.disk,
            "digest": diskDigest,
            "size": diskSize,
            "annotations": [
                "org.opencontainers.image.title": "disk.img",
                "org.trycua.lume.content.uncompressed-size": "\(uncompressedDiskSize)",
                "org.trycua.lume.content.uncompressed-digest": uncompressedDiskDigest,
            ],
        ]

        // Manifest-level annotations (preserve Lume config for round-trip pulls)
        var manifestAnnotations: [String: String] = [
            "org.trycua.lume.upload-time": ISO8601DateFormatter().string(from: Date()),
        ]
        if let cfg = vmConfig {
            manifestAnnotations["org.trycua.lume.os"] = cfg.os
            if let v = cfg.cpuCount    { manifestAnnotations["org.trycua.lume.cpu-count"]    = "\(v)" }
            if let v = cfg.memorySize  { manifestAnnotations["org.trycua.lume.memory-size"]  = "\(v)" }
            if let v = cfg.diskSize    { manifestAnnotations["org.trycua.lume.disk-size"]    = "\(v)" }
            manifestAnnotations["org.trycua.lume.display"]      = cfg.display.string
            manifestAnnotations["org.trycua.lume.network-mode"] = cfg.networkMode.description
        }

        return [
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": configEntry,
            "layers": [nvramLayer, diskLayer],
            "annotations": manifestAnnotations,
        ]
    }

    /// Build an OCI manifest with multiple disk chunk layers.
    private func createOCIManifest(
        configDigest: String, configSize: Int,
        nvramDigest: String, nvramSize: Int,
        diskChunks: [DiskChunkDescriptor],
        totalUncompressedSize: UInt64,
        vmConfig: VMConfig?
    ) -> [String: Any] {
        let configEntry: [String: Any] = [
            "mediaType": OCIMediaType.config,
            "digest": configDigest,
            "size": configSize,
            "annotations": ["org.opencontainers.image.title": "config.json"],
        ]

        let nvramLayer: [String: Any] = [
            "mediaType": OCIMediaType.nvram,
            "digest": nvramDigest,
            "size": nvramSize,
            "annotations": ["org.opencontainers.image.title": "nvram.bin"],
        ]

        let totalParts = diskChunks.count
        let diskChunkLayers: [[String: Any]] = diskChunks.sorted { $0.partNumber < $1.partNumber }
            .map { chunk in
                [
                    "mediaType": OCIMediaType.disk,
                    "digest": chunk.compressedDigest,
                    "size": chunk.compressedSize,
                    "annotations": [
                        "org.opencontainers.image.title": "disk.img.part.\(chunk.partNumber)",
                        "org.trycua.lume.content.uncompressed-size": "\(chunk.uncompressedSize)",
                        "org.trycua.lume.content.uncompressed-digest": chunk.uncompressedDigest,
                        OCIAnnotation.partNumber: "\(chunk.partNumber)",
                        OCIAnnotation.partTotal: "\(totalParts)",
                        OCIAnnotation.partOffset: "\(chunk.diskOffset)",
                        OCIAnnotation.chunkSize: "\(chunk.uncompressedSize)",
                    ],
                ]
            }

        var manifestAnnotations: [String: String] = [
            "org.trycua.lume.upload-time": ISO8601DateFormatter().string(from: Date()),
            "org.trycua.lume.total-uncompressed-size": "\(totalUncompressedSize)",
        ]
        if let cfg = vmConfig {
            manifestAnnotations["org.trycua.lume.os"] = cfg.os
            if let v = cfg.cpuCount    { manifestAnnotations["org.trycua.lume.cpu-count"]    = "\(v)" }
            if let v = cfg.memorySize  { manifestAnnotations["org.trycua.lume.memory-size"]  = "\(v)" }
            if let v = cfg.diskSize    { manifestAnnotations["org.trycua.lume.disk-size"]    = "\(v)" }
            manifestAnnotations["org.trycua.lume.display"]      = cfg.display.string
            manifestAnnotations["org.trycua.lume.network-mode"] = cfg.networkMode.description
        }

        return [
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": configEntry,
            "layers": [nvramLayer] + diskChunkLayers,
            "annotations": manifestAnnotations,
        ]
    }

    /// Push a VM in OCI-compliant format (kubelet-compatible).
    private func pushOCI(
        vmDirPath: String,
        imageName: String,
        tags: [String],
        chunkSizeMb: Int = 512,
        singleLayer: Bool = false,
        verbose: Bool,
        dryRun: Bool
    ) async throws {
        let chunkSize = UInt64(chunkSizeMb) * 1024 * 1024

        Logger.debug(
            "Pushing VM in OCI-compliant format\(singleLayer ? " (single-layer)" : " (chunked)")",
            metadata: [
                "vm_path": vmDirPath,
                "imageName": imageName,
                "tags": tags.joined(separator: ", "),
                "chunk_size": "\(chunkSizeMb)MB",
                "single_layer": "\(singleLayer)",
                "dry_run": "\(dryRun)",
            ])

        if !dryRun {
            try requirePushCredentials()
        }

        var token = ""
        if !dryRun {
            Logger.debug("Getting registry authentication token")
            token = try await getToken(
                repository: "\(self.organization)/\(imageName)",
                scopes: ["pull", "push"],
                requireAllScopes: true)
        }

        let vmDirURL   = URL(fileURLWithPath: vmDirPath)
        let diskPath   = vmDirURL.appendingPathComponent("disk.img")
        let nvramPath  = vmDirURL.appendingPathComponent("nvram.bin")
        let configPath = vmDirURL.appendingPathComponent("config.json")
        let workDir    = vmDirURL.appendingPathComponent(".lume_oci_push_cache")
        try FileManager.default.createDirectory(at: workDir, withIntermediateDirectories: true)

        let repository = "\(self.organization)/\(imageName)"

        // ── Config ──────────────────────────────────────────────────────────
        let vmConfig = try? JSONDecoder().decode(VMConfig.self, from: Data(contentsOf: configPath))
        let fallbackConfig = try VMConfig(os: "darwin", display: "1920x1080")
        let configData = try createOCIConfigData(vmConfig ?? fallbackConfig)
        let configDigest = "sha256:" + configData.sha256String()
        let configSize   = configData.count

        if !dryRun {
            if !(try await blobExists(repository: repository, digest: configDigest, token: token)) {
                Logger.debug("Uploading OCI config blob")
                _ = try await uploadBlobFromData(
                    repository: repository, data: configData, token: token)
            } else {
                Logger.debug("OCI config blob already exists")
            }
        }

        // ── NVRAM ────────────────────────────────────────────────────────────
        guard FileManager.default.fileExists(atPath: nvramPath.path) else {
            throw PushError.fileCreationFailed(nvramPath.path)
        }
        let nvramData   = try Data(contentsOf: nvramPath)
        let nvramDigest = "sha256:" + nvramData.sha256String()
        let nvramSize   = nvramData.count

        if !dryRun {
            if !(try await blobExists(repository: repository, digest: nvramDigest, token: token)) {
                Logger.debug("Uploading nvram blob")
                _ = try await uploadBlobFromData(
                    repository: repository, data: nvramData, token: token)
            } else {
                Logger.debug("NVRAM blob already exists")
            }
        }

        // ── Disk ─────────────────────────────────────────────────────────────
        guard FileManager.default.fileExists(atPath: diskPath.path) else {
            throw PushError.fileCreationFailed(diskPath.path)
        }

        let diskAttrs = try FileManager.default.attributesOfItem(atPath: diskPath.path)
        let diskSize = diskAttrs[.size] as? UInt64 ?? 0

        let manifest: [String: Any]

        if singleLayer {
            // ── Single-layer mode (kubelet-compatible, no chunking) ──────────
            Logger.debug("Disk size: \(diskSize) bytes, compressing as single layer")

            let singleProgress = LayerProgressDisplay()
            await singleProgress.setTotalUncompressed(Int64(diskSize))
            await singleProgress.addLayer(id: "config", label: "config.json", totalBytes: Int64(configSize))
            await singleProgress.markDone(id: "config")
            await singleProgress.addLayer(id: "nvram", label: "nvram.bin", totalBytes: Int64(nvramSize))
            await singleProgress.markDone(id: "nvram")
            await singleProgress.addLayer(id: "disk", label: "disk.img", totalBytes: Int64(diskSize))
            await singleProgress.updateStatus(id: "disk", status: .compressing)

            let gzDiskPath = workDir.appendingPathComponent("disk.img.gz")
            let (compDigest, compSize, uncompDigest, uncompSize) =
                try gzipFile(inputPath: diskPath, outputPath: gzDiskPath) { bytesRead, totalBytes in
                    Task {
                        await singleProgress.reportCompressBytes(id: "disk", Int64(bytesRead))
                        await singleProgress.updateProgress(
                            id: "disk", completedBytes: Int64(bytesRead),
                            totalBytes: Int64(totalBytes))
                    }
                }

            if !dryRun {
                if !(try await blobExists(repository: repository, digest: compDigest, token: token)) {
                    await singleProgress.registerUploadWork(compressedBytes: Int64(compSize), uncompressedBytes: Int64(uncompSize))
                    await singleProgress.updateStatus(id: "disk", status: .pushing)
                    await singleProgress.updateProgress(
                        id: "disk", completedBytes: 0, totalBytes: Int64(compSize))
                    _ = try await uploadBlobFromPath(
                        repository: repository,
                        path: gzDiskPath,
                        digest: compDigest,
                        token: token,
                        onProgress: { sent, total in
                            Task {
                                await singleProgress.reportUploadBytes(id: "disk", sent)
                                await singleProgress.updateProgress(
                                    id: "disk", completedBytes: sent, totalBytes: total)
                            }
                        })
                    await singleProgress.reportUploadDone(Int64(compSize))
                    await singleProgress.markDone(id: "disk", bytes: Int64(compSize))
                } else {
                    await singleProgress.markExists(id: "disk")
                }
            } else {
                await singleProgress.markDone(id: "disk", bytes: Int64(compSize))
            }

            await singleProgress.finish()

            try? FileManager.default.removeItem(at: gzDiskPath)

            manifest = createOCIManifest(
                configDigest: configDigest, configSize: configSize,
                nvramDigest: nvramDigest, nvramSize: nvramSize,
                diskDigest: compDigest, diskSize: compSize,
                uncompressedDiskDigest: uncompDigest, uncompressedDiskSize: uncompSize,
                vmConfig: vmConfig
            )

        } else {
            // ── Chunked mode (default, parallel) ─────────────────────────────
            let chunkCount = Int((diskSize + chunkSize - 1) / chunkSize)
            Logger.debug("Disk size: \(diskSize) bytes, splitting into \(chunkCount) chunks of \(chunkSizeMb) MB")

            let progress = LayerProgressDisplay()
            await progress.setTotalUncompressed(Int64(diskSize))
            await progress.addLayer(id: "config", label: "config.json", totalBytes: Int64(configSize))
            await progress.markDone(id: "config")
            await progress.addLayer(id: "nvram", label: "nvram.bin", totalBytes: Int64(nvramSize))
            await progress.markDone(id: "nvram")
            for i in 0..<chunkCount {
                let estSize = Int64(min(chunkSize, diskSize - UInt64(i) * chunkSize))
                await progress.addLayer(
                    id: "chunk-\(i)", label: "part \(i + 1)/\(chunkCount)",
                    totalBytes: estSize)
            }

            let chunkCollector = ChunkCollector(count: chunkCount)

            // Track seen digests for deduplication (content-addressable)
            let seenDigests = DigestTracker()

            // Compressed chunk ready for upload
            struct CompressedChunk: Sendable {
                let partNumber: Int
                let chunkId: String
                let gzPath: URL
                let compDigest: String
                let compSize: Int
                let uncompDigest: String
                let uncompSize: UInt64
                let diskOffset: UInt64
                let isDuplicate: Bool
            }

            let maxCompressWorkers = 4
            let maxUploadWorkers = 4
            let capturedToken = token

            // Channel connecting compress workers → upload workers
            let (uploadStream, uploadContinuation) = AsyncStream<CompressedChunk>.makeStream(
                bufferingPolicy: .unbounded)

            // ── Run compress + upload pipelines concurrently ──
            try await withThrowingTaskGroup(of: Void.self) { pipeline in

                // ── Compression pipeline: N parallel workers ──
                pipeline.addTask { [self] in
                    try await withThrowingTaskGroup(
                        of: CompressedChunk.self
                    ) { compressGroup in
                        var enqueued = 0

                        for partNumber in 0..<chunkCount {
                            // Throttle compress workers
                            if enqueued >= maxCompressWorkers {
                                if let result = try await compressGroup.next() {
                                    uploadContinuation.yield(result)
                                }
                            }

                            let offset = UInt64(partNumber) * chunkSize
                            let thisChunkSize = min(chunkSize, diskSize - offset)
                            let chunkId = "chunk-\(partNumber)"

                            compressGroup.addTask { [self] in
                                await progress.updateStatus(id: chunkId, status: .compressing)

                                let handle = try FileHandle(forReadingFrom: diskPath)
                                try handle.seek(toOffset: offset)
                                let chunkData = handle.readData(ofLength: Int(thisChunkSize))
                                try handle.close()

                                let chunkPath = workDir.appendingPathComponent(
                                    "disk.img.part.\(partNumber)")
                                let gzChunkPath = workDir.appendingPathComponent(
                                    "disk.img.part.\(partNumber).gz")
                                try chunkData.write(to: chunkPath)

                                let (compDigest, compSize, uncompDigest, uncompSize) =
                                    try self.gzipFile(
                                        inputPath: chunkPath, outputPath: gzChunkPath
                                    ) { bytesRead, totalBytes in
                                        Task {
                                            await progress.reportCompressBytes(
                                                id: chunkId, Int64(bytesRead))
                                            await progress.updateProgress(
                                                id: chunkId, completedBytes: Int64(bytesRead),
                                                totalBytes: Int64(totalBytes))
                                        }
                                    }

                                try? FileManager.default.removeItem(at: chunkPath)

                                let isDuplicate = await seenDigests.markSeen(digest: compDigest)
                                await progress.setDigest(id: chunkId, digest: compDigest)
                                if isDuplicate {
                                    await progress.registerSkipped(compressedBytes: Int64(compSize), uncompressedBytes: Int64(thisChunkSize))
                                    await progress.markExists(id: chunkId)
                                } else {
                                    await progress.updateStatus(
                                        id: chunkId, status: .waitingUpload)
                                }

                                return CompressedChunk(
                                    partNumber: partNumber,
                                    chunkId: chunkId,
                                    gzPath: gzChunkPath,
                                    compDigest: compDigest,
                                    compSize: compSize,
                                    uncompDigest: uncompDigest,
                                    uncompSize: uncompSize,
                                    diskOffset: offset,
                                    isDuplicate: isDuplicate
                                )
                            }
                            enqueued += 1
                        }

                        // Drain remaining compress results
                        for try await result in compressGroup {
                            uploadContinuation.yield(result)
                        }
                    }
                    // Signal no more chunks to upload
                    uploadContinuation.finish()
                }

                // ── Upload pipeline: N parallel workers consuming from queue ──
                pipeline.addTask { [self] in
                    try await withThrowingTaskGroup(
                        of: (Int, DiskChunkDescriptor).self
                    ) { uploadGroup in
                        var enqueued = 0

                        for await chunk in uploadStream {
                            let desc = DiskChunkDescriptor(
                                partNumber: chunk.partNumber,
                                compressedDigest: chunk.compDigest,
                                compressedSize: chunk.compSize,
                                uncompressedDigest: chunk.uncompDigest,
                                uncompressedSize: chunk.uncompSize,
                                diskOffset: chunk.diskOffset
                            )

                            // Duplicate or dry-run: no upload needed
                            if chunk.isDuplicate || dryRun {
                                if !chunk.isDuplicate {
                                    await progress.markDone(
                                        id: chunk.chunkId, bytes: Int64(chunk.compSize))
                                }
                                try? FileManager.default.removeItem(at: chunk.gzPath)
                                await chunkCollector.set(index: chunk.partNumber, desc: desc)
                                continue
                            }

                            // Throttle upload workers
                            if enqueued >= maxUploadWorkers {
                                if let (idx, d) = try await uploadGroup.next() {
                                    await chunkCollector.set(index: idx, desc: d)
                                }
                            }

                            let chunkCopy = chunk
                            uploadGroup.addTask { [self] in
                                let token = capturedToken
                                if !(try await self.blobExists(
                                    repository: repository, digest: chunkCopy.compDigest,
                                    token: token))
                                {
                                    await progress.registerUploadWork(compressedBytes: Int64(chunkCopy.compSize), uncompressedBytes: Int64(chunkCopy.uncompSize))
                                    await progress.updateStatus(
                                        id: chunkCopy.chunkId, status: .pushing)
                                    await progress.updateProgress(
                                        id: chunkCopy.chunkId, completedBytes: 0,
                                        totalBytes: Int64(chunkCopy.compSize))
                                    _ = try await self.uploadBlobFromPath(
                                        repository: repository,
                                        path: chunkCopy.gzPath,
                                        digest: chunkCopy.compDigest,
                                        token: token,
                                        onProgress: { sent, total in
                                            Task {
                                                await progress.reportUploadBytes(
                                                    id: chunkCopy.chunkId, sent)
                                                await progress.updateProgress(
                                                    id: chunkCopy.chunkId, completedBytes: sent,
                                                    totalBytes: total)
                                            }
                                        })
                                    await progress.reportUploadDone(Int64(chunkCopy.compSize))
                                    await progress.markDone(
                                        id: chunkCopy.chunkId, bytes: Int64(chunkCopy.compSize))
                                } else {
                                    await progress.registerSkipped(compressedBytes: Int64(chunkCopy.compSize), uncompressedBytes: Int64(chunkCopy.uncompSize))
                                    await progress.markExists(id: chunkCopy.chunkId)
                                }

                                try? FileManager.default.removeItem(at: chunkCopy.gzPath)

                                return (
                                    chunkCopy.partNumber,
                                    DiskChunkDescriptor(
                                        partNumber: chunkCopy.partNumber,
                                        compressedDigest: chunkCopy.compDigest,
                                        compressedSize: chunkCopy.compSize,
                                        uncompressedDigest: chunkCopy.uncompDigest,
                                        uncompressedSize: chunkCopy.uncompSize,
                                        diskOffset: chunkCopy.diskOffset
                                    )
                                )
                            }
                            enqueued += 1
                        }

                        // Drain remaining uploads
                        for try await (idx, desc) in uploadGroup {
                            await chunkCollector.set(index: idx, desc: desc)
                        }
                    }
                }
            }

            await progress.finish()

            // Never publish a manifest that leaves part of the disk out.
            let diskChunks = await chunkCollector.getAll()
            if let gap = diskChunkCoverageGap(
                diskChunks.map { (offset: $0.diskOffset, size: $0.uncompressedSize) }, total: diskSize)
            {
                let have = Swift.Set(diskChunks.map(\.partNumber))
                let missing = (0..<chunkCount).first { !have.contains($0) } ?? 0
                Logger.error(
                    "Disk chunks do not cover the disk; not pushing the manifest",
                    metadata: ["gap": gap, "chunks": "\(diskChunks.count)/\(chunkCount)"])
                throw PushError.missingPart(missing)
            }
            manifest = createOCIManifest(
                configDigest: configDigest, configSize: configSize,
                nvramDigest: nvramDigest, nvramSize: nvramSize,
                diskChunks: diskChunks,
                totalUncompressedSize: diskSize,
                vmConfig: vmConfig
            )
        }

        // ── Push manifest ────────────────────────────────────────────────────
        if !dryRun {
            let manifestData = try JSONSerialization.data(
                withJSONObject: manifest, options: [.prettyPrinted, .sortedKeys])
            for tag in tags {
                Logger.info("Pushing OCI manifest for tag: \(tag)")
                try await pushManifest(
                    repository: repository, tag: tag, manifest: manifestData, token: token)
            }
            Logger.info("OCI push complete\(singleLayer ? " (single layer)" : "")")
        } else {
            Logger.info("Dry-run complete — manifest not uploaded")
        }
    }

    private func downloadOCIChunkGroup(
        _ chunkGroup: OCIChunkGroup,
        repository: String,
        token: String,
        manifestId: String,
        tempDir: URL,
        pullProgress: LayerProgressDisplay
    ) async throws -> (String, URL) {
        for reference in chunkGroup.references {
            await pullProgress.updateStatus(
                id: "chunk-\(reference.index)", status: .downloading)
        }

        let chunk = chunkGroup.layer
        let cachedChunkPath = cachingEnabled
            ? getCachedLayerPath(manifestId: manifestId, digest: chunk.digest)
            : nil
        let blobDest = tempDir.appendingPathComponent(
            chunk.digest.replacingOccurrences(of: ":", with: "_") + ".gz")

        if let cached = cachedChunkPath,
            FileManager.default.fileExists(atPath: cached.path)
        {
            Logger.debug(
                "Chunk found in cache, skipping download (\(chunk.digest.prefix(19))…)"
            )
            await downloadProgress.addProgress(Int64(chunk.size))
            // Each pull gets its own path so the sibling `.raw` file created by
            // sparse decompression cannot race with another Lume process.
            try FileManager.default.copyItem(at: cached, to: blobDest)
        } else {
            let referenceIds = chunkGroup.references.map { "chunk-\($0.index)" }
            try await downloadLayer(
                repository: repository,
                digest: chunk.digest,
                mediaType: chunk.mediaType,
                token: token,
                to: blobDest,
                maxRetries: 5,
                progress: downloadProgress,
                onBytes: { bytes in
                    Task {
                        for id in referenceIds {
                            await pullProgress.updateProgress(id: id, completedBytes: bytes)
                        }
                    }
                }
            )
            if let cached = cachedChunkPath {
                try? storeVerifiedLayer(from: blobDest, inCacheAt: cached)
            }
        }

        return (chunk.digest, blobDest)
    }

    /// Pull an OCI-compliant image (kubelet format) into `destination` as a Lume VM directory.
    /// Returns the size its disk must have.
    private func pullOCI(
        manifest: Manifest,
        manifestId: String,
        imageName: String,
        repository: String,
        token: String,
        to destination: URL
    ) async throws -> UInt64 {
        // Refuse an incomplete image before its layers download.
        let layout = try OCIDiskLayout(manifest)
        guard let configLayer = manifest.config else {
            throw PullError.incompleteImage("it has no VM configuration")
        }
        guard
            let nvramLayer = manifest.layers.first(where: {
                $0.mediaType == OCIMediaType.nvram || $0.mediaType == OCIMediaType.formerNvram
            })
        else { throw PullError.incompleteImage("it has no nvram layer") }
        Logger.debug("Downloading OCI-compliant layers")
        try FileManager.default.createDirectory(
            at: destination, withIntermediateDirectories: true)

        // Ensure cache directory exists for this image when caching is enabled
        if cachingEnabled {
            let cacheDir = getImageCacheDirectory(manifestId: manifestId)
            try FileManager.default.createDirectory(at: cacheDir, withIntermediateDirectories: true)
            pruneUnusableCacheFiles(in: cacheDir, manifest: manifest)
        }

        let tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume_oci_\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }

        // ── Detect format: single-blob vs chunked ────────────────────────────
        let diskLayers = layout.layers
        let isChunked = diskLayers.count > 1
            || (diskLayers.count == 1 && diskLayers[0].annotations?[OCIAnnotation.partNumber] != nil)


        // Set total download size so progress % is meaningful
        let allLayers = manifest.layers + (manifest.config.map { [$0] } ?? [])
        let downloadableLayers = uniqueLayersByDigest(
            allLayers.filter { $0.mediaType != "application/vnd.oci.empty.v1+json" })
        let totalDownloadBytes = downloadableLayers.reduce(Int64(0)) {
            $0 + Int64($1.size)
        }
        let totalFiles = downloadableLayers.count
        var manifestLine = "Manifest: \(totalFiles) layers, \(ProgressFormat.bytes(totalDownloadBytes)) compressed"
        if let onDisk = manifest.annotations?["org.trycua.lume.total-uncompressed-size"]
            .flatMap(Int64.init)
        {
            manifestLine += " / \(ProgressFormat.bytes(onDisk)) on disk"
        }
        Logger.info(manifestLine)
        await downloadProgress.setTotal(totalDownloadBytes, files: totalFiles)

        // ── Download config & aux (shared by both paths) ─────────────────────
        let configData: Data
        do {
            let cachedConfigPath = cachingEnabled
                ? getCachedLayerPath(manifestId: manifestId, digest: configLayer.digest) : nil
            let blobDest: URL
            if let cached = cachedConfigPath,
                FileManager.default.fileExists(atPath: cached.path)
            {
                Logger.debug("Config layer found in cache, skipping download (\(configLayer.digest.prefix(19))…)")
                await downloadProgress.addProgress(Int64(configLayer.size))
                blobDest = cached
            } else {
                blobDest = tempDir.appendingPathComponent(
                    configLayer.digest.replacingOccurrences(of: ":", with: "_"))
                Logger.debug("Downloading config layer (\(configLayer.digest.prefix(19))…)")
                try await downloadLayer(
                    repository: repository,
                    digest: configLayer.digest,
                    mediaType: configLayer.mediaType,
                    token: token,
                    to: blobDest,
                    maxRetries: 5,
                    progress: downloadProgress
                )
                // Save to cache
                if let cached = cachedConfigPath {
                    try? storeVerifiedLayer(from: blobDest, inCacheAt: cached)
                }
            }
            configData = try Data(contentsOf: blobDest)
        }

        let nvramBlobPath: URL
        do {
            let cachedNvramPath = cachingEnabled
                ? getCachedLayerPath(manifestId: manifestId, digest: nvramLayer.digest) : nil
            let blobDest: URL
            if let cached = cachedNvramPath,
                FileManager.default.fileExists(atPath: cached.path)
            {
                Logger.debug("Nvram layer found in cache, skipping download (\(nvramLayer.digest.prefix(19))…)")
                await downloadProgress.addProgress(Int64(nvramLayer.size))
                blobDest = cached
            } else {
                blobDest = tempDir.appendingPathComponent(
                    nvramLayer.digest.replacingOccurrences(of: ":", with: "_"))
                Logger.debug("Downloading nvram layer (\(nvramLayer.digest.prefix(19))…)")
                try await downloadLayer(
                    repository: repository,
                    digest: nvramLayer.digest,
                    mediaType: nvramLayer.mediaType,
                    token: token,
                    to: blobDest,
                    maxRetries: 5,
                    progress: downloadProgress
                )
                // Save to cache
                if let cached = cachedNvramPath {
                    try? storeVerifiedLayer(from: blobDest, inCacheAt: cached)
                }
            }
            nvramBlobPath = blobDest
        }

        // ── Process config ────────────────────────────────────────────────────
        let ociConfig: LumeOCIConfig
        do {
            ociConfig = try JSONDecoder().decode(LumeOCIConfig.self, from: configData)
        } catch {
            throw PullError.incompleteImage("its VM configuration is not readable: \(error)")
        }
        let annotations = manifest.annotations
        let vmConfig = try VMConfig(
            os: ociConfig.os,
            cpuCount: annotations?["org.trycua.lume.cpu-count"].flatMap(Int.init),
            memorySize: annotations?["org.trycua.lume.memory-size"].flatMap(UInt64.init),
            diskSize: annotations?["org.trycua.lume.disk-size"].flatMap(UInt64.init)
                ?? layout.totalSize,
            display: annotations?["org.trycua.lume.display"] ?? "1920x1080",
            hardwareModel: Data(base64Encoded: ociConfig.hardwareModel),
            // The image's network-mode label is not read: see PulledImage.install.
            machineIdentifier: Data(base64Encoded: ociConfig.machineIdentifier)
        )

        // Write config.json
        let encoder = JSONEncoder()
        encoder.outputFormatting = .prettyPrinted
        try encoder.encode(vmConfig).write(to: destination.appendingPathComponent("config.json"))

        // ── Process nvram ────────────────────────────────────────────────────
        try FileManager.default.copyItem(
            at: nvramBlobPath, to: destination.appendingPathComponent("nvram.bin"))

        // ── Process disk ──────────────────────────────────────────────────────
        let diskDest = destination.appendingPathComponent("disk.img")

        if isChunked {
            // ── Chunked path: parallel download + sparse reassembly ──────────
            let sortedChunks = diskLayers
            let totalSize = layout.totalSize

            Logger.debug("Chunked disk: \(sortedChunks.count) parts, total uncompressed size: \(totalSize)")

            // Create sparse output file pre-sized to total
            FileManager.default.createFile(atPath: diskDest.path, contents: nil)
            let diskHandle = try FileHandle(forWritingTo: diskDest)
            try diskHandle.truncate(atOffset: totalSize)
            try diskHandle.close()

            let pullProgress = LayerProgressDisplay()
            for (idx, chunk) in sortedChunks.enumerated() {
                await pullProgress.addLayer(
                    id: "chunk-\(idx)",
                    label: "part \(idx + 1)/\(sortedChunks.count)",
                    totalBytes: Int64(chunk.size),
                    mode: .pull,
                    digest: chunk.digest)
            }

            let chunkGroups = groupOCIChunksByDigest(sortedChunks, offsets: layout.offsets)
            var unpackedSizes = [UInt64](repeating: 0, count: sortedChunks.count)
            let chunkGroupsByDigest = Dictionary(
                uniqueKeysWithValues: chunkGroups.map { ($0.layer.digest, $0) })
            if chunkGroups.count < sortedChunks.count {
                Logger.debug(
                    "Reusing \(chunkGroups.count) unique blobs across \(sortedChunks.count) disk parts"
                )
            }

            // Download up to four unique blobs concurrently. As each blob
            // arrives, write every logical part that references it before
            // removing the per-pull copy.
            try await withThrowingTaskGroup(of: (String, URL).self) { group in
                let initialCount = min(4, chunkGroups.count)
                for groupIndex in 0..<initialCount {
                    let chunkGroup = chunkGroups[groupIndex]
                    group.addTask {
                        try await self.downloadOCIChunkGroup(
                            chunkGroup,
                            repository: repository,
                            token: token,
                            manifestId: manifestId,
                            tempDir: tempDir,
                            pullProgress: pullProgress)
                    }
                }

                var nextGroupIndex = initialCount
                while let (completedDigest, completedPath) = try await group.next() {
                    try Task.checkCancellation()
                    guard let completedGroup = chunkGroupsByDigest[completedDigest] else {
                        throw PullError.reassemblyFailed(
                            "Downloaded an unexpected OCI blob \(completedDigest)")
                    }

                    // Keep downloads flowing while this blob is written out.
                    if nextGroupIndex < chunkGroups.count {
                        let chunkGroup = chunkGroups[nextGroupIndex]
                        nextGroupIndex += 1
                        group.addTask {
                            try await self.downloadOCIChunkGroup(
                                chunkGroup,
                                repository: repository,
                                token: token,
                                manifestId: manifestId,
                                tempDir: tempDir,
                                pullProgress: pullProgress)
                        }
                    }

                    // Decompress the blob once and write it at every part that uses it.
                    for reference in completedGroup.references {
                        await pullProgress.updateStatus(
                            id: "chunk-\(reference.index)", status: .decompressing)
                    }
                    let handle = try FileHandle(forWritingTo: diskDest)
                    do {
                        let unpacked = try gunzipChunkAndWriteSparse(
                            inputPath: completedPath,
                            outputHandle: handle,
                            startOffsets: completedGroup.references.map(\.offset))
                        try handle.close()
                        for reference in completedGroup.references {
                            unpackedSizes[reference.index] = unpacked
                        }
                    } catch {
                        try? handle.close()
                        throw error
                    }
                    for reference in completedGroup.references {
                        await pullProgress.markDone(id: "chunk-\(reference.index)")
                    }
                    try? FileManager.default.removeItem(at: completedPath)
                }
            }

            await pullProgress.finish()
            // The file has its full size from the start, so check what was written.
            try layout.requireCoverage(unpackedSizes)
            Logger.debug("Disk image reassembled from \(sortedChunks.count) chunks")

        } else if let singleDiskLayer = diskLayers.first {
            // ── Single-blob fallback (backward compat) ───────────────────────
            let cachedDiskPath = cachingEnabled
                ? getCachedLayerPath(manifestId: manifestId, digest: singleDiskLayer.digest) : nil
            let blobDest: URL
            if let cached = cachedDiskPath,
                FileManager.default.fileExists(atPath: cached.path)
            {
                Logger.debug(
                    "Single disk layer found in cache, skipping download (\(singleDiskLayer.digest.prefix(19))…)"
                )
                await downloadProgress.addProgress(Int64(singleDiskLayer.size))
                // Copy to a unique temp path to avoid sibling .raw race when
                // multiple pulls decompress the same cached file concurrently.
                let tmpCopy = tempDir.appendingPathComponent(UUID().uuidString + ".gz")
                try FileManager.default.copyItem(at: cached, to: tmpCopy)
                blobDest = tmpCopy
            } else {
                blobDest = tempDir.appendingPathComponent(
                    singleDiskLayer.digest.replacingOccurrences(of: ":", with: "_"))
                Logger.debug(
                    "Downloading single disk layer (\(singleDiskLayer.digest.prefix(19))…)")
                try await downloadLayer(
                    repository: repository,
                    digest: singleDiskLayer.digest,
                    mediaType: singleDiskLayer.mediaType,
                    token: token,
                    to: blobDest,
                    maxRetries: 5,
                    progress: downloadProgress
                )
                // Save to cache
                if let cached = cachedDiskPath {
                    try? storeVerifiedLayer(from: blobDest, inCacheAt: cached)
                }
            }

            if Self.isGzip(blobDest) {
                Logger.info("Decompressing disk image (gzip, sparse-aware)…")
                FileManager.default.createFile(atPath: diskDest.path, contents: nil)
                let diskHandle = try FileHandle(forWritingTo: diskDest)
                defer { try? diskHandle.close() }
                try diskHandle.truncate(atOffset: layout.totalSize)
                let unpacked = try gunzipChunkAndWriteSparse(
                    inputPath: blobDest, outputHandle: diskHandle, startOffset: 0)
                try layout.requireCoverage([unpacked])
                Logger.info("Disk image decompressed (sparse)")
            } else {
                try FileManager.default.copyItem(at: blobDest, to: diskDest)
                Logger.info("Saved disk.img (uncompressed)")
            }
        }

        // Register this OCI image in metadata so getImages() can discover it and
        // cleanupOldVersions can remove superseded manifests.
        if cachingEnabled {
            try cleanupOldVersions(currentManifestId: manifestId, image: imageName)
            try saveImageMetadata(image: imageName, manifestId: manifestId)
        }

        await downloadProgress.finish()
        Logger.debug("OCI pull complete")
        return layout.totalSize
    }

    private static func isGzip(_ file: URL) -> Bool {
        guard let handle = try? FileHandle(forReadingFrom: file) else { return false }
        defer { try? handle.close() }
        return (try? handle.read(upToCount: 2)) == Data([0x1f, 0x8b])
    }
}

/// Delegate that tracks upload byte progress via URLSession callbacks.
final class UploadProgressDelegate: NSObject, URLSessionTaskDelegate, @unchecked Sendable {
    private let totalBytes: Int64
    private let onProgress: (@Sendable (Int64, Int64) -> Void)?

    init(totalBytes: Int64, onProgress: (@Sendable (Int64, Int64) -> Void)?) {
        self.totalBytes = totalBytes
        self.onProgress = onProgress
    }

    func urlSession(
        _ session: URLSession, task: URLSessionTask,
        didSendBodyData bytesSent: Int64, totalBytesSent: Int64,
        totalBytesExpectedToSend: Int64
    ) {
        onProgress?(totalBytesSent, totalBytes)
    }

    func urlSession(
        _ session: URLSession, task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
        completionHandler: @escaping @Sendable (URLRequest?) -> Void
    ) {
        completionHandler(
            CredentialRedirectGuard.redirected(
                request, from: response.url, originalURL: task.originalRequest?.url))
    }
}

/// Thread-safe collector for chunk descriptors from parallel workers.
actor ChunkCollector {
    private var chunks: [DiskChunkDescriptor?]

    init(count: Int) {
        chunks = [DiskChunkDescriptor?](repeating: nil, count: count)
    }

    func set(index: Int, desc: DiskChunkDescriptor) {
        chunks[index] = desc
    }

    func getAll() -> [DiskChunkDescriptor] {
        chunks.compactMap { $0 }
    }
}


/// Tracks seen digests for content-addressable deduplication across chunks.
actor DigestTracker {
    private var seen: Swift.Set<String> = []

    /// Returns true if the digest was already seen (duplicate), false if first time.
    func markSeen(digest: String) -> Bool {
        if seen.contains(digest) {
            return true
        }
        seen.insert(digest)
        return false
    }
}
