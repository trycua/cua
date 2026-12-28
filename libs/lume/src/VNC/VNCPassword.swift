import Darwin
import Foundation

enum VNCPasswordError: Error, LocalizedError {
    case empty

    var errorDescription: String? { "The VNC password cannot be empty." }
}

enum VNCPassword {
    /// Passes a password to a `lume run` child: a process's arguments are
    /// readable by every local user, its environment is not.
    static let environmentVariable = "LUME_VNC_PASSWORD"

    /// Classic VNC authentication uses only the first eight password bytes,
    /// so all of them are random.
    static let length = 8
    private static let characters = Array(
        "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789")

    static func generate() -> String {
        var generator = SystemRandomNumberGenerator()
        return String(
            (0..<length).map { _ in
                characters[Int.random(in: characters.indices, using: &generator)]
            })
    }

    /// The password from the environment, removed from it so no child process
    /// inherits it.
    static func takeFromEnvironment() -> String? {
        guard let value = getenv(environmentVariable) else { return nil }
        let password = String(cString: value)
        unsetenv(environmentVariable)
        return password
    }

    /// The session URL. The password is percent-encoded, so one that holds
    /// `@`, `/` or `:` still parses back to itself.
    static func sessionURL(password: String, port: UInt16) -> String {
        let unreserved = CharacterSet(
            charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-._~")
        let encoded = password.addingPercentEncoding(withAllowedCharacters: unreserved) ?? ""
        return "vnc://:\(encoded)@127.0.0.1:\(port)"
    }
}
