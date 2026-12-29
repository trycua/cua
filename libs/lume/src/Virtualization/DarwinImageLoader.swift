import Foundation
@preconcurrency import NIOConcurrencyHelpers
import Virtualization

/// Handles loading and validation of macOS restore images (IPSW files).
/// Provides functionality to:
/// - Fetch the latest supported macOS restore image URL
/// - Load and validate image requirements for VM creation
/// - Extract hardware model and auxiliary storage configuration
protocol ImageLoader: Sendable {
    typealias ImageRequirements = DarwinImageLoader.ImageRequirements
    func fetchLatestSupportedURL() async throws -> URL
    func loadImageRequirements(from url: URL) async throws -> ImageRequirements
    /// Downloads the image to a new file that the caller owns and removes.
    func downloadLatestImage() async throws -> Path
}

final class DarwinImageLoader: ImageLoader {
    struct ImageRequirements: Sendable {
        let hardwareModel: Data
        let minimumSupportedCPUCount: Int
        let minimumSupportedMemorySize: UInt64
    }
    
    enum ImageError: Error {
        case invalidImage
        case unsupportedConfiguration
        case downloadFailed
    }
    
    func fetchLatestSupportedURL() async throws -> URL {
        try await withCheckedThrowingContinuation { continuation in
            VZMacOSRestoreImage.fetchLatestSupported { result in
                switch result {
                case .success(let image):
                    continuation.resume(returning: image.url)
                case .failure(let error):
                    continuation.resume(throwing: error)
                }
            }
        }
    }
    
    func loadImageRequirements(from url: URL) async throws -> ImageRequirements {
        let image = try await VZMacOSRestoreImage.image(from: url)
        guard let requirements = image.mostFeaturefulSupportedConfiguration else {
            throw ImageError.unsupportedConfiguration
        }
        
        return ImageRequirements(
            hardwareModel: requirements.hardwareModel.dataRepresentation,
            minimumSupportedCPUCount: requirements.minimumSupportedCPUCount,
            minimumSupportedMemorySize: requirements.minimumSupportedMemorySize
        )
    }
    
    func downloadLatestImage() async throws -> Path {
        try await download(try await fetchLatestSupportedURL())
    }

    /// Downloads `url` to a file of its own, so that VMs created at the same
    /// time never replace or remove the image another one installs from.
    func download(
        _ url: URL, configuration: URLSessionConfiguration = .default
    ) async throws -> Path {
        let destination = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-\(UUID().uuidString).ipsw")
        let progress = NIOLockedValueBox(ProgressLogger(threshold: 0.01))
        do {
            _ = try await LayerDownload.run(
                request: URLRequest(url: url), configuration: configuration, to: destination,
                onBytes: { written, expected in
                    guard expected > 0 else { return }
                    progress.withLockedValue {
                        $0.logProgress(
                            current: Double(written) / Double(expected), context: "Downloading IPSW")
                    }
                })
        } catch {
            try? FileManager.default.removeItem(at: destination)
            throw error
        }
        Logger.info("Download completed: \(destination.path)")
        return Path(destination)
    }
}
