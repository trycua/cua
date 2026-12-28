import Foundation

/// A registry answered with more than any token, manifest or API reply holds.
struct ResponseTooLargeError: Error, LocalizedError {
    let limit: Int

    var errorDescription: String? { "The registry's response is larger than \(limit) bytes" }
}

extension URLSession {
    /// The largest body `boundedData` accepts: the manifest size registries support.
    static let maxResponseBytes = 4 << 20

    /// `data(for:)` for a body that is held in memory: the transfer ends with an
    /// error once it exceeds `maxResponseBytes`, whatever length was announced.
    func boundedData(
        for request: URLRequest, delegate: (any URLSessionTaskDelegate)? = nil
    ) async throws -> (Data, URLResponse) {
        let (bytes, response) = try await bytes(for: request, delegate: delegate)
        var body = Data()
        do {
            for try await byte in bytes {
                guard body.count < Self.maxResponseBytes else {
                    throw ResponseTooLargeError(limit: Self.maxResponseBytes)
                }
                body.append(byte)
            }
        } catch {
            bytes.task.cancel()
            throw error
        }
        return (body, response)
    }
}
