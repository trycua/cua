import Foundation
import Network

enum HTTPError: Error {
    case internalError
    /// The named query parameter has no value, or one that is not valid UTF-8.
    case invalidQuery(String)
}

struct HTTPRequest {
    let method: String
    let path: String
    let headers: [String: String]
    let body: Data?

    /// Memberwise init used by the NIO handler (components already parsed).
    init(method: String, path: String, headers: [String: String], body: Data?) {
        self.method = method
        self.path = path
        self.headers = headers
        self.body = body
    }

    var pathWithoutQuery: String { String(path.prefix { $0 != "?" }) }

    /// The value of header `name`, matched without case. Repeated headers are
    /// joined with ", ", so a second value is never silently dropped.
    func header(_ name: String) -> String? {
        let values = headers.filter { $0.key.caseInsensitiveCompare(name) == .orderedSame }.values
        return values.isEmpty ? nil : values.joined(separator: ", ")
    }

    init?(data: Data) {
        guard let requestString = String(data: data, encoding: .utf8) else { return nil }
        let components = requestString.components(separatedBy: "\r\n\r\n")
        guard components.count >= 1 else { return nil }

        let headerLines = components[0].components(separatedBy: "\r\n")
        guard !headerLines.isEmpty else { return nil }
        
        // Parse request line
        let requestLine = headerLines[0].components(separatedBy: " ")
        guard requestLine.count >= 2 else { return nil }
        
        self.method = requestLine[0]
        self.path = requestLine[1]
        
        // Parse headers, joining duplicates (case-insensitively) with ", " so a
        // second header never overwrites the first.
        var headers: [String: String] = [:]
        for line in headerLines.dropFirst() {
            let headerComponents = line.split(
                separator: ":", maxSplits: 1, omittingEmptySubsequences: false
            ).map(String.init)
            if headerComponents.count == 2 {
                let name = headerComponents[0].trimmingCharacters(in: .whitespaces)
                guard !name.isEmpty else { continue }
                let value = headerComponents[1].trimmingCharacters(in: .whitespaces)
                if let existing = headers.keys.first(where: {
                    $0.caseInsensitiveCompare(name) == .orderedSame
                }) {
                    headers[existing] = "\(headers[existing]!), \(value)"
                } else {
                    headers[name] = value
                }
            }
        }
        self.headers = headers
        
        // Parse body if present
        if components.count > 1 {
            self.body = components[1].data(using: .utf8)
        } else {
            self.body = nil
        }
    }
}

struct HTTPResponse {
    enum StatusCode: Int {
        case ok = 200
        case accepted = 202
        case badRequest = 400
        case unauthorized = 401
        case forbidden = 403
        case conflict = 409
        case notFound = 404
        case payloadTooLarge = 413
        case unsupportedMediaType = 415
        case internalServerError = 500
        
        var description: String {
            switch self {
            case .ok: return "OK"
            case .accepted: return "Accepted"
            case .badRequest: return "Bad Request"
            case .unauthorized: return "Unauthorized"
            case .forbidden: return "Forbidden"
            case .conflict: return "Conflict"
            case .notFound: return "Not Found"
            case .payloadTooLarge: return "Payload Too Large"
            case .unsupportedMediaType: return "Unsupported Media Type"
            case .internalServerError: return "Internal Server Error"
            }
        }
    }
    
    let statusCode: StatusCode
    let headers: [String: String]
    let body: Data?
    
    init(statusCode: StatusCode, headers: [String: String] = [:], body: Data? = nil) {
        self.statusCode = statusCode
        self.headers = headers
        self.body = body
    }
    
    init(statusCode: StatusCode, body: String) {
        self.statusCode = statusCode
        self.headers = ["Content-Type": "text/plain"]
        self.body = body.data(using: .utf8)
    }
    
    func serialize() -> Data {
        var response = "HTTP/1.1 \(statusCode.rawValue) \(statusCode.description)\r\n"
        
        var headers = self.headers
        if let body = body {
            headers["Content-Length"] = "\(body.count)"
        }
        
        for (key, value) in headers {
            response += "\(key): \(value)\r\n"
        }
        
        response += "\r\n"
        
        var responseData = response.data(using: .utf8) ?? Data()
        if let body = body {
            responseData.append(body)
        }
        
        return responseData
    }
}

final class HTTPServer {
    let port: UInt16
    
    init(port: UInt16) {
        self.port = port
    }
}
