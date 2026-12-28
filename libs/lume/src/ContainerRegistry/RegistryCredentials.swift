// SPDX-License-Identifier: MIT

import Foundation

/// The scheme, host and port a request goes to. A credential issued for one
/// origin must never be sent to another.
struct HTTPOrigin: Equatable, Sendable {
    let scheme: String
    let host: String
    let port: Int

    static let ghcr = HTTPOrigin(scheme: "https", host: "ghcr.io", port: 443)

    private init(scheme: String, host: String, port: Int) {
        self.scheme = scheme
        self.host = host
        self.port = port
    }

    /// Nil unless `url` is an absolute http(s) URL with a host.
    init?(url: URL?) {
        guard let url, let scheme = url.scheme?.lowercased(),
            let host = url.host(percentEncoded: true)?.lowercased(), !host.isEmpty
        else { return nil }
        switch scheme {
        case "https": self.init(scheme: scheme, host: host, port: url.port ?? 443)
        case "http": self.init(scheme: scheme, host: host, port: url.port ?? 80)
        default: return nil
        }
    }

    /// The origin requests for `registry` go to. Reads the registry the same
    /// way the request URLs do, so "ghcr.io@example.com" is example.com.
    init?(registry: String) {
        self.init(url: URL(string: "https://\(registry)"))
    }
}

/// A username and password for a registry's token endpoint.
struct RegistryCredentials: Equatable, Sendable {
    let username: String
    let password: String

    /// Credentials the caller gave for this registry win. The GitHub variables
    /// in the environment are only ever used for ghcr.io.
    static func resolve(
        registry: String, username: String?, password: String?, environment: [String: String]
    ) -> RegistryCredentials? {
        if let explicit = RegistryCredentials(username, password) { return explicit }
        guard HTTPOrigin(registry: registry) == .ghcr else { return nil }
        return RegistryCredentials(
            environment["GITHUB_USERNAME"] ?? environment["GHCR_USERNAME"],
            environment["GITHUB_TOKEN"] ?? environment["GHCR_TOKEN"])
    }

    private init?(_ username: String?, _ password: String?) {
        guard let username, let password, !username.isEmpty, !password.isEmpty else { return nil }
        self.username = username
        self.password = password
    }

    var basicAuthorization: String {
        "Basic " + Data("\(username):\(password)".utf8).base64EncodedString()
    }
}

/// Removes credentials from redirects that leave the origin they were sent to.
/// Registries redirect blob downloads to storage hosts with presigned URLs,
/// which need no credential from us.
final class CredentialRedirectGuard: NSObject, URLSessionTaskDelegate {
    static let credentialHeaders = [
        "Authorization", "Proxy-Authorization", "Cookie", "X-API-Key",
    ]

    /// Credentials stay only while the whole redirect chain is on the origin of
    /// the first request; one that left it does not get them back.
    static func redirected(
        _ request: URLRequest, from source: URL?, originalURL: URL?
    ) -> URLRequest {
        if let target = HTTPOrigin(url: request.url), target == HTTPOrigin(url: source),
            target == HTTPOrigin(url: originalURL)
        {
            return request
        }
        var stripped = request
        for header in credentialHeaders {
            stripped.setValue(nil, forHTTPHeaderField: header)
        }
        return stripped
    }

    func urlSession(
        _ session: URLSession, task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse, newRequest request: URLRequest,
        completionHandler: @escaping @Sendable (URLRequest?) -> Void
    ) {
        completionHandler(
            Self.redirected(
                request, from: response.url, originalURL: task.originalRequest?.url))
    }
}
