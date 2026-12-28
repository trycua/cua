import Foundation

/// GCS-backed image registry that uses Richmond API for signed URLs
class GCSImageRegistry: ImageRegistry, @unchecked Sendable {
    private let config: GCSConfig
    private let urlSession: URLSession

    /// Chunk size for multipart uploads (100MB as per Richmond API)
    private static let chunkSize: Int = 100 * 1024 * 1024

    /// `urlProtocolClasses` lets tests serve the API locally.
    init(config: GCSConfig, urlProtocolClasses: [AnyClass]? = nil) throws {
        guard !config.apiUrl.isEmpty else {
            throw RegistryConfigError.invalidApiUrl(config.apiUrl)
        }
        guard !config.apiKey.isEmpty else {
            throw RegistryConfigError.missingApiKey
        }
        _ = try RegistryURL.make(config.apiUrl)
        self.config = config

        // Configure URLSession with reasonable timeouts
        let sessionConfig = URLSessionConfiguration.default
        sessionConfig.timeoutIntervalForRequest = 300 // 5 minutes
        sessionConfig.timeoutIntervalForResource = 3600 // 1 hour for large downloads
        if let urlProtocolClasses {
            sessionConfig.protocolClasses = urlProtocolClasses
        }
        // The API key goes in a custom header, which redirects would carry to any host.
        self.urlSession = URLSession(
            configuration: sessionConfig, delegate: CredentialRedirectGuard(), delegateQueue: nil)
    }

    // MARK: - ImageRegistry Protocol

    func pull(
        image: String,
        name: String?,
        locationName: String?,
        force: Bool = false,
        progressHandler: PullProgressHandler? = nil
    ) async throws -> VMDirectory {
        // Parse image name and tag
        let components = image.split(separator: ":")
        guard components.count == 2 else {
            throw GCSRegistryError.invalidImageFormat(image)
        }

        let imageName = String(components[0])
        let imageTag = String(components[1])
        let vmName = name ?? imageName
        try OCIReference.validateRepository(imageName)
        try OCIReference.validateTag(imageTag)

        Logger.info(
            "Pulling image from GCS",
            metadata: [
                "image": image,
                "name": vmName,
                "api_url": RegistryURL.redacted(config.apiUrl)
            ])

        // Get the VM directory
        let home = Home()
        let vmDir: VMDirectory
        if let locationName = locationName,
           locationName.contains("/") || locationName.contains("\\") {
            vmDir = try home.getVMDirectoryFromPath(vmName, storagePath: locationName)
        } else {
            vmDir = try home.getVMDirectory(vmName, storage: locationName)
        }

        if vmDir.exists() {
            // With force, the existing VM stays until the new one is complete.
            guard force else { throw VMError.alreadyExists(vmName) }
            try vmDir.requireUnused()
        }

        // Get signed download URL from Richmond API
        Logger.info("Getting download URL from API")
        let downloadInfo = try await getDownloadURL(imageName: imageName, tag: imageTag)

        Logger.info(
            "Got download URL",
            metadata: [
                "size_bytes": "\(downloadInfo.sizeBytes)",
                "expires_in": "\(downloadInfo.expiresIn)s"
            ])

        // Create temporary directory for download
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent("lume_gcs_\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer {
            try? FileManager.default.removeItem(at: tempDir)
        }

        let archivePath = tempDir.appendingPathComponent("image.tar.gz")

        // Download the image
        Logger.info("Downloading image from GCS")
        try await downloadFile(from: downloadInfo.url, to: archivePath, expectedSize: downloadInfo.sizeBytes)

        // The API is the only source of what the archive must be, so an image it
        // gives no checksum for cannot be trusted.
        guard let expectedChecksum = downloadInfo.checksum?.lowercased() else {
            throw GCSRegistryError.missingChecksum(image)
        }
        Logger.info("Verifying checksum")
        let actualChecksum = try sha256OfFile(at: archivePath)
        guard actualChecksum == expectedChecksum else {
            throw GCSRegistryError.checksumMismatch(
                expected: expectedChecksum, actual: actualChecksum)
        }
        Logger.info("Checksum verified")

        // Extract next to the VM directory, and move it into place when complete
        Logger.info("Extracting image")
        let staging = try VMStorage.createStaging(for: vmDir)
        defer { try? FileManager.default.removeItem(at: staging) }
        let vm = try VMImageArchive.extract(archivePath, to: staging)
        // The archive matched its checksum, so its disk has the size it was pushed with.
        try PulledImage.install(vm, as: vmDir, diskSize: nil, replacing: force)

        Logger.info("Pull complete", metadata: ["vm_path": vmDir.dir.path])

        return vmDir
    }

    func push(
        vmDirPath: String,
        imageName: String,
        tags: [String],
        chunkSizeMb: Int,
        verbose: Bool,
        dryRun: Bool,
        reassemble: Bool,
        singleLayer: Bool,
        legacy: Bool
    ) async throws {
        guard !tags.isEmpty else {
            throw GCSRegistryError.noTagsProvided
        }
        try OCIReference.validateRepository(imageName)
        for tag in tags { try OCIReference.validateTag(tag) }

        let vmDir = URL(fileURLWithPath: vmDirPath)
        guard FileManager.default.fileExists(atPath: vmDirPath) else {
            throw GCSRegistryError.vmDirectoryNotFound(vmDirPath)
        }

        Logger.info(
            "Pushing VM to GCS",
            metadata: [
                "vm_path": vmDirPath,
                "image_name": imageName,
                "tags": tags.joined(separator: ", "),
                "api_url": RegistryURL.redacted(config.apiUrl)
            ])

        // Create temporary directory for the archive
        let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent("lume_gcs_push_\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer {
            try? FileManager.default.removeItem(at: tempDir)
        }

        let archivePath = tempDir.appendingPathComponent("image.tar.gz")

        Logger.info("Creating archive")
        try VMImageArchive.create(from: vmDir, at: archivePath)

        // Calculate size and checksum
        let fileAttributes = try FileManager.default.attributesOfItem(atPath: archivePath.path)
        let fileSize = fileAttributes[.size] as! Int64
        let checksum = try sha256OfFile(at: archivePath)

        Logger.info(
            "Archive created",
            metadata: [
                "size_bytes": "\(fileSize)",
                "checksum": checksum
            ])

        if dryRun {
            Logger.info("Dry run mode - skipping upload")
            return
        }

        // Push to each tag
        for tag in tags {
            Logger.info("Uploading image", metadata: ["tag": tag])

            // Initiate upload
            let uploadSession = try await initiateUpload(
                imageName: imageName,
                tag: tag,
                sizeBytes: fileSize,
                checksum: checksum
            )

            Logger.info("Upload initiated", metadata: ["upload_id": uploadSession.uploadId])

            do {
                // Upload in chunks
                let parts = try await uploadInChunks(
                    imageName: imageName,
                    uploadId: uploadSession.uploadId,
                    filePath: archivePath,
                    fileSize: fileSize
                )

                // Complete upload
                try await completeUpload(
                    imageName: imageName,
                    uploadId: uploadSession.uploadId,
                    parts: parts
                )

                Logger.info("Upload complete", metadata: ["tag": tag])
            } catch {
                // Abort upload on failure
                Logger.error("Upload failed, aborting", metadata: ["error": "\(error)"])
                try? await abortUpload(imageName: imageName, uploadId: uploadSession.uploadId)
                throw error
            }
        }

        Logger.info("Push complete")
    }

    func getImages() async throws -> [CachedImage] {
        // Call Richmond API to list images
        let url = try RegistryURL.make("\(config.apiUrl)/v1/images")
        var request = URLRequest(url: url)
        request.setValue(config.apiKey, forHTTPHeaderField: "X-API-Key")

        let (data, response) = try await send(request)

        guard let httpResponse = response as? HTTPURLResponse else {
            throw GCSRegistryError.invalidResponse
        }

        guard httpResponse.statusCode == 200 else {
            throw GCSRegistryError.apiError(statusCode: httpResponse.statusCode, message: Self.message(data))
        }

        struct ListResponse: Codable {
            let images: [ImageInfo]
        }

        struct ImageInfo: Codable {
            let name: String
            let versions: [VersionInfo]?
        }

        struct VersionInfo: Codable {
            let tag: String
            let sizeBytes: Int64?
            let createdAt: String?

            enum CodingKeys: String, CodingKey {
                case tag
                case sizeBytes = "size_bytes"
                case createdAt = "created_at"
            }
        }

        let listResponse = try JSONDecoder().decode(ListResponse.self, from: data)

        // Convert to CachedImage format
        var images: [CachedImage] = []
        for imageInfo in listResponse.images {
            for version in imageInfo.versions ?? [] {
                images.append(CachedImage(
                    repository: imageInfo.name,
                    imageId: "\(imageInfo.name):\(version.tag)",
                    manifestId: "\(imageInfo.name):\(version.tag)"
                ))
            }
        }

        return images
    }

    // MARK: - Private API Methods

    private struct DownloadInfo {
        let url: URL
        let sizeBytes: Int64
        let checksum: String?
        let expiresIn: Int
    }

    private func getDownloadURL(imageName: String, tag: String) async throws -> DownloadInfo {
        let url = try RegistryURL.adding(
            [URLQueryItem(name: "tag", value: tag)],
            to: RegistryURL.make("\(config.apiUrl)/v1/images/\(imageName)/download"))
        var request = URLRequest(url: url)
        request.setValue(config.apiKey, forHTTPHeaderField: "X-API-Key")

        let (data, response) = try await send(request)

        guard let httpResponse = response as? HTTPURLResponse else {
            throw GCSRegistryError.invalidResponse
        }

        guard httpResponse.statusCode == 200 else {
            if httpResponse.statusCode == 404 {
                throw GCSRegistryError.imageNotFound(imageName, tag)
            }
            throw GCSRegistryError.apiError(statusCode: httpResponse.statusCode, message: Self.message(data))
        }

        struct Response: Codable {
            let downloadUrl: String
            let expiresIn: Int
            let sizeBytes: Int64
            let checksumSha256: String?

            enum CodingKeys: String, CodingKey {
                case downloadUrl = "download_url"
                case expiresIn = "expires_in"
                case sizeBytes = "size_bytes"
                case checksumSha256 = "checksum_sha256"
            }
        }

        let downloadResponse = try JSONDecoder().decode(Response.self, from: data)

        return DownloadInfo(
            url: try RegistryURL.make(downloadResponse.downloadUrl),
            sizeBytes: downloadResponse.sizeBytes,
            checksum: downloadResponse.checksumSha256,
            expiresIn: downloadResponse.expiresIn
        )
    }

    private struct UploadSession {
        let uploadId: String
        let partSize: Int
    }

    private func initiateUpload(imageName: String, tag: String, sizeBytes: Int64, checksum: String) async throws -> UploadSession {
        let url = try RegistryURL.make("\(config.apiUrl)/v1/images/\(imageName)/upload")
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.setValue(config.apiKey, forHTTPHeaderField: "X-API-Key")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")

        let body: [String: Any] = [
            "tag": tag,
            "image_type": "lume",
            "size_bytes": sizeBytes,
            "checksum_sha256": checksum
        ]
        request.httpBody = try JSONSerialization.data(withJSONObject: body)

        let (data, response) = try await send(request)

        guard let httpResponse = response as? HTTPURLResponse else {
            throw GCSRegistryError.invalidResponse
        }

        guard httpResponse.statusCode == 200 else {
            throw GCSRegistryError.apiError(statusCode: httpResponse.statusCode, message: Self.message(data))
        }

        struct Response: Codable {
            let uploadId: String
            let partSize: Int?

            enum CodingKeys: String, CodingKey {
                case uploadId = "upload_id"
                case partSize = "part_size"
            }
        }

        let uploadResponse = try JSONDecoder().decode(Response.self, from: data)

        return UploadSession(
            uploadId: uploadResponse.uploadId,
            partSize: uploadResponse.partSize ?? GCSImageRegistry.chunkSize
        )
    }

    private struct PartInfo: Codable {
        let partNumber: Int
        let etag: String

        enum CodingKeys: String, CodingKey {
            case partNumber = "part_number"
            case etag
        }
    }

    private func uploadInChunks(imageName: String, uploadId: String, filePath: URL, fileSize: Int64) async throws -> [PartInfo] {
        let fileHandle = try FileHandle(forReadingFrom: filePath)
        defer { try? fileHandle.close() }

        var parts: [PartInfo] = []
        var partNumber = 1
        var bytesUploaded: Int64 = 0

        while bytesUploaded < fileSize {
            // Get signed URL for this part
            let partURL = try await getPartUploadURL(imageName: imageName, uploadId: uploadId, partNumber: partNumber)

            // Read chunk
            let chunkSize = min(GCSImageRegistry.chunkSize, Int(fileSize - bytesUploaded))
            guard let chunkData = try fileHandle.read(upToCount: chunkSize) else {
                break
            }

            // Upload chunk
            let etag = try await uploadPart(url: partURL, data: chunkData)

            parts.append(PartInfo(partNumber: partNumber, etag: etag))
            bytesUploaded += Int64(chunkData.count)
            partNumber += 1

            let progress = Double(bytesUploaded) / Double(fileSize) * 100
            Logger.info("Upload progress: \(String(format: "%.1f", progress))%")
        }

        return parts
    }

    private func getPartUploadURL(imageName: String, uploadId: String, partNumber: Int) async throws -> URL {
        let url = try RegistryURL.make("\(config.apiUrl)/v1/images/\(imageName)/upload/\(try Self.pathComponent(uploadId))/part/\(partNumber)")
        var request = URLRequest(url: url)
        request.setValue(config.apiKey, forHTTPHeaderField: "X-API-Key")

        let (data, response) = try await send(request)

        guard let httpResponse = response as? HTTPURLResponse else {
            throw GCSRegistryError.invalidResponse
        }

        guard httpResponse.statusCode == 200 else {
            throw GCSRegistryError.apiError(statusCode: httpResponse.statusCode, message: Self.message(data))
        }

        struct Response: Codable {
            let uploadUrl: String

            enum CodingKeys: String, CodingKey {
                case uploadUrl = "upload_url"
            }
        }

        let partResponse = try JSONDecoder().decode(Response.self, from: data)

        return try RegistryURL.make(partResponse.uploadUrl)
    }

    private func uploadPart(url: URL, data: Data) async throws -> String {
        var request = URLRequest(url: url)
        request.httpMethod = "PUT"
        request.setValue("application/octet-stream", forHTTPHeaderField: "Content-Type")
        request.setValue("\(data.count)", forHTTPHeaderField: "Content-Length")

        let (_, response) = try await RegistryURL.withRedactedErrors {
            try await urlSession.upload(for: request, from: data)
        }

        guard let httpResponse = response as? HTTPURLResponse else {
            throw GCSRegistryError.invalidResponse
        }

        guard httpResponse.statusCode == 200 || httpResponse.statusCode == 201 else {
            throw GCSRegistryError.uploadFailed(partURL: RegistryURL.redacted(url.absoluteString), statusCode: httpResponse.statusCode)
        }

        // GCS returns ETag in response header
        return httpResponse.value(forHTTPHeaderField: "ETag") ?? ""
    }

    private func completeUpload(imageName: String, uploadId: String, parts: [PartInfo]) async throws {
        let url = try RegistryURL.make("\(config.apiUrl)/v1/images/\(imageName)/upload/\(try Self.pathComponent(uploadId))/complete")
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.setValue(config.apiKey, forHTTPHeaderField: "X-API-Key")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")

        let body = ["parts": parts.map { ["part_number": $0.partNumber, "etag": $0.etag] }]
        request.httpBody = try JSONSerialization.data(withJSONObject: body)

        let (data, response) = try await send(request)

        guard let httpResponse = response as? HTTPURLResponse else {
            throw GCSRegistryError.invalidResponse
        }

        guard httpResponse.statusCode == 200 else {
            throw GCSRegistryError.apiError(statusCode: httpResponse.statusCode, message: Self.message(data))
        }
    }

    private func abortUpload(imageName: String, uploadId: String) async throws {
        let url = try RegistryURL.make("\(config.apiUrl)/v1/images/\(imageName)/upload/\(try Self.pathComponent(uploadId))")
        var request = URLRequest(url: url)
        request.httpMethod = "DELETE"
        request.setValue(config.apiKey, forHTTPHeaderField: "X-API-Key")

        let (_, _) = try await send(request)
    }

    // MARK: - Private Helper Methods

    private func send(_ request: URLRequest) async throws -> (Data, URLResponse) {
        try await RegistryURL.withRedactedErrors { try await urlSession.data(for: request) }
    }

    /// The API's error text, which may quote a signed URL.
    private static func message(_ body: Data) -> String {
        String(data: body, encoding: .utf8).map(RegistryURL.redactingURLs) ?? "Unknown error"
    }

    /// An id from the API as one component of a path.
    private static func pathComponent(_ id: String) throws -> String {
        let allowed = CharacterSet.urlPathAllowed.subtracting(CharacterSet(charactersIn: "/"))
        guard !id.isEmpty, id != ".", id != "..",
            let encoded = id.addingPercentEncoding(withAllowedCharacters: allowed)
        else { throw GCSRegistryError.invalidResponse }
        return encoded
    }

    private func downloadFile(from url: URL, to destination: URL, expectedSize: Int64) async throws {
        let (tempURL, response) = try await RegistryURL.withRedactedErrors {
            try await urlSession.download(from: url)
        }

        guard let httpResponse = response as? HTTPURLResponse else {
            throw GCSRegistryError.invalidResponse
        }

        guard httpResponse.statusCode == 200 else {
            throw GCSRegistryError.downloadFailed(
                url: RegistryURL.redacted(url.absoluteString), statusCode: httpResponse.statusCode)
        }

        // Move to destination
        if FileManager.default.fileExists(atPath: destination.path) {
            try FileManager.default.removeItem(at: destination)
        }
        try FileManager.default.moveItem(at: tempURL, to: destination)

        // Verify size
        let attributes = try FileManager.default.attributesOfItem(atPath: destination.path)
        let actualSize = attributes[.size] as! Int64
        guard actualSize == expectedSize else {
            throw GCSRegistryError.sizeMismatch(expected: expectedSize, actual: actualSize)
        }
    }

    /// Where the VM's files are in an extracted archive: at its top, or in the
    /// one directory `push` puts them in.
    static func vmDirectory(in extracted: URL) throws -> URL {
        let names = try FileManager.default.contentsOfDirectory(atPath: extracted.path)
        guard names.count == 1 else { return extracted }
        let inner = extracted.appendingPathComponent(names[0], isDirectory: true)
        var isDirectory: ObjCBool = false
        _ = FileManager.default.fileExists(atPath: inner.path, isDirectory: &isDirectory)
        return isDirectory.boolValue ? inner : extracted
    }

    /// Refuses an image that holds a symbolic link, a device or any other
    /// special file: Lume would open whatever a link names on this host.
    static func requireOrdinaryFiles(in directory: URL) throws {
        guard
            let paths = FileManager.default.enumerator(atPath: directory.path)
        else { throw GCSRegistryError.extractionFailed(directory.path) }
        while let path = paths.nextObject() as? String {
            let type = paths.fileAttributes?[.type] as? FileAttributeType
            guard type == .typeRegular || type == .typeDirectory else {
                throw GCSRegistryError.unsupportedFile(path)
            }
        }
    }
}

// MARK: - Errors

public enum GCSRegistryError: Error, LocalizedError {
    case invalidImageFormat(String)
    case imageNotFound(String, String)
    case invalidResponse
    case apiError(statusCode: Int, message: String)
    case downloadFailed(url: String, statusCode: Int)
    case uploadFailed(partURL: String, statusCode: Int)
    case checksumMismatch(expected: String, actual: String)
    case missingChecksum(String)
    case sizeMismatch(expected: Int64, actual: Int64)
    case extractionFailed(String)
    case archiveCreationFailed(String)
    case unsupportedFile(String)
    case missingFile(String)
    case vmDirectoryNotFound(String)
    case noTagsProvided

    public var errorDescription: String? {
        switch self {
        case .invalidImageFormat(let image):
            return "Invalid image format '\(image)'. Expected format: name:tag"
        case .imageNotFound(let name, let tag):
            return "Image '\(name):\(tag)' not found in GCS registry"
        case .invalidResponse:
            return "Invalid response from API"
        case .apiError(let statusCode, let message):
            return "API error (HTTP \(statusCode)): \(message)"
        case .downloadFailed(let url, let statusCode):
            return "Download failed (HTTP \(statusCode)) from: \(url)"
        case .uploadFailed(let partURL, let statusCode):
            return "Upload failed (HTTP \(statusCode)) to: \(partURL)"
        case .checksumMismatch(let expected, let actual):
            return "Checksum mismatch. Expected: \(expected), Got: \(actual)"
        case .missingChecksum(let image):
            return "The registry gave no checksum for \(image), so the image cannot be verified"
        case .sizeMismatch(let expected, let actual):
            return "The downloaded image has \(actual) bytes instead of \(expected)"
        case .extractionFailed(let path):
            return "Failed to extract archive: \(path)"
        case .archiveCreationFailed(let path):
            return "Failed to create archive from: \(path)"
        case .unsupportedFile(let path):
            return "The image holds a file Lume does not accept (a link or a special file): \(path)"
        case .missingFile(let name):
            return "The VM has no \(name), so it cannot be pushed or pulled as an image"
        case .vmDirectoryNotFound(let path):
            return "VM directory not found: \(path)"
        case .noTagsProvided:
            return "At least one tag must be provided"
        }
    }
}

