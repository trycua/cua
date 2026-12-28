// SPDX-License-Identifier: MIT

import Foundation

/// The one place registry URLs are built and shown. Hosts, names and answers
/// come from the user or a server, so building one can fail but never crash.
/// Presigned storage URLs carry a credential in their query, so only the
/// redacted form of a URL may reach a log or an error.
enum RegistryURL {
    /// An absolute http(s) URL with a host. A relative `text` needs a `base`.
    static func make(_ text: String, relativeTo base: URL? = nil) throws -> URL {
        guard let url = URL(string: text, relativeTo: base)?.absoluteURL,
            HTTPOrigin(url: url) != nil, let host = url.host(percentEncoded: false),
            !host.unicodeScalars.contains(where: {
                CharacterSet.whitespacesAndNewlines.contains($0)
                    || CharacterSet.controlCharacters.contains($0)
            }), hasUsablePort(url)
        else { throw RegistryURLError.invalid(redacted(text)) }
        return url
    }

    /// `URL.port` is nil both without a port and with one out of range.
    private static func hasUsablePort(_ url: URL) -> Bool {
        let authority = url.absoluteString.drop { $0 != ":" }.dropFirst(3)
            .prefix { !"/?#".contains($0) }
        let hostAndPort = authority.split(separator: "@", omittingEmptySubsequences: false).last ?? ""
        let afterHost = hostAndPort.split(separator: "]", omittingEmptySubsequences: false).last ?? ""
        guard let colon = afterHost.lastIndex(of: ":") else { return true }
        return UInt16(afterHost[afterHost.index(after: colon)...]).map { $0 > 0 } ?? false
    }

    /// `pathAndQuery` on the OCI registry `host[:port]`.
    static func registry(_ registry: String, _ pathAndQuery: String = "") throws -> URL {
        // Any of these would send the request to another host or path than the one named.
        guard !registry.contains(where: { "@?#\\".contains($0) }) else {
            throw RegistryURLError.invalid(redacted("https://\(registry)"))
        }
        return try make("https://\(registry)\(pathAndQuery)")
    }

    /// `url` with `items` added to its query.
    static func adding(_ items: [URLQueryItem], to url: URL) throws -> URL {
        var components = URLComponents(url: url, resolvingAgainstBaseURL: true)
        let existing = components?.queryItems ?? []
        components?.queryItems = existing + items
        guard let result = components?.url else {
            throw RegistryURLError.invalid(redacted(url.absoluteString))
        }
        return result
    }

    /// Scheme, host and path only: no user, password, query or fragment.
    static func redacted(_ url: String) -> String {
        redactingURLs(in: String(url.prefix { $0 != "?" && $0 != "#" }))
    }

    /// `text`, such as a server's error body, with every URL in it redacted.
    /// Also matches URLs in JSON, where a slash can be written `\/`.
    static func redactingURLs(in text: String) -> String {
        let scheme = #"([A-Za-z][A-Za-z0-9+.-]*:(?:\\?/){2})"#
        return
            text
            .replacingOccurrences(
                of: scheme + #"[^\s"'<>/?#\\]*@"#, with: "$1", options: .regularExpression)
            .replacingOccurrences(
                of: scheme + #"([^\s"'<>?#]*)[?#][^\s"'<>]*"#, with: "$1$2",
                options: .regularExpression)
    }

    /// Runs a transfer. URLSession puts the failing URL, with its query, in its
    /// errors; what this throws keeps the code and message without the URL.
    static func withRedactedErrors<T>(_ transfer: () async throws -> T) async throws -> T {
        do { return try await transfer() } catch { throw redacted(error) }
    }

    static func redacted(_ error: Error) -> Error {
        let original = error as NSError
        guard original.domain == NSURLErrorDomain else { return error }
        return NSError(
            domain: original.domain, code: original.code,
            userInfo: [
                NSLocalizedDescriptionKey: redactingURLs(in: original.localizedDescription)
            ])
    }
}

enum RegistryURLError: Error, LocalizedError, Equatable {
    /// Holds the redacted text.
    case invalid(String)

    var errorDescription: String? {
        switch self {
        case .invalid(let url):
            return "Not a valid registry address: \(url.debugDescription)"
        }
    }
}
