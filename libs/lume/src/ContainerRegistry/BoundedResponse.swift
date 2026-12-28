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
    /// Redirects go to `delegate`, or else to the delegate of the session.
    func boundedData(
        for request: URLRequest, delegate: (any URLSessionTaskDelegate)? = nil
    ) async throws -> (Data, URLResponse) {
        try Task.checkCancellation()
        let task = dataTask(with: request)
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                task.delegate = BoundedDataDelegate(
                    limit: Self.maxResponseBytes, redirectDelegate: delegate,
                    continuation: continuation)
                task.resume()
            }
        } onCancel: {
            task.cancel()
        }
    }
}

/// Collects the body of one data task as its chunks arrive. The limit is checked
/// on the delegate queue, so a transfer cannot run ahead of the check.
private final class BoundedDataDelegate: NSObject, URLSessionDataDelegate, @unchecked Sendable {
    private let limit: Int
    private let redirectDelegate: (any URLSessionTaskDelegate)?
    private let lock = NSLock()
    private var continuation: CheckedContinuation<(Data, URLResponse), any Error>?
    private var response: URLResponse?
    private var body = Data()
    private var tooLarge: ResponseTooLargeError?

    init(
        limit: Int, redirectDelegate: (any URLSessionTaskDelegate)?,
        continuation: CheckedContinuation<(Data, URLResponse), any Error>
    ) {
        self.limit = limit
        self.redirectDelegate = redirectDelegate
        self.continuation = continuation
    }

    func urlSession(
        _ session: URLSession, dataTask: URLSessionDataTask, didReceive response: URLResponse,
        completionHandler: @escaping @Sendable (URLSession.ResponseDisposition) -> Void
    ) {
        // A HEAD response announces the length of a blob that it does not carry.
        let hasBody = dataTask.originalRequest?.httpMethod != "HEAD"
        let allowed = lock.withLock {
            self.response = response
            if hasBody, response.expectedContentLength > Int64(limit) {
                tooLarge = ResponseTooLargeError(limit: limit)
            }
            return tooLarge == nil
        }
        completionHandler(allowed ? .allow : .cancel)
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        let exceeded = lock.withLock {
            guard tooLarge == nil else { return true }
            guard body.count + data.count <= limit else {
                tooLarge = ResponseTooLargeError(limit: limit)
                body = Data()
                return true
            }
            body.append(data)
            return false
        }
        if exceeded { dataTask.cancel() }
    }

    /// A task delegate hides the session's delegate, which may be the one that
    /// removes credentials from redirects, so both are asked.
    func urlSession(
        _ session: URLSession, task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
        completionHandler: @escaping @Sendable (URLRequest?) -> Void
    ) {
        for delegate in [redirectDelegate, session.delegate as? any URLSessionTaskDelegate] {
            let handled: Void? = delegate?.urlSession?(
                session, task: task, willPerformHTTPRedirection: response, newRequest: request,
                completionHandler: completionHandler)
            if handled != nil { return }
        }
        completionHandler(request)
    }

    func urlSession(
        _ session: URLSession, task: URLSessionTask, didCompleteWithError error: (any Error)?
    ) {
        let (continuation, result) = lock.withLock {
            defer { self.continuation = nil }
            let result: Result<(Data, URLResponse), any Error>
            if let failure = tooLarge ?? error {
                result = .failure(failure)
            } else if let response {
                result = .success((body, response))
            } else {
                result = .failure(URLError(.badServerResponse))
            }
            return (self.continuation, result)
        }
        continuation?.resume(with: result)
    }
}
