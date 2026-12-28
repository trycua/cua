import ArgumentParser
import Darwin
import Foundation

enum PasswordInputError: Error, LocalizedError, Equatable {
    case unavailable
    case empty
    case tooLong(limit: Int)
    case notUTF8

    var errorDescription: String? {
        switch self {
        case .unavailable: return "Could not read the password from standard input."
        case .empty: return "The password read from standard input is empty."
        case .tooLong(let limit):
            return "The password read from standard input is longer than \(limit) bytes."
        case .notUTF8: return "The password read from standard input is not valid UTF-8."
        }
    }
}

/// Reads passwords for `--password-stdin`. A process's arguments are readable
/// by every local user and end up in shell history; its standard input is not.
enum PasswordInput {
    /// Registry tokens can be a few kilobytes long.
    static let maximumBytes = 16 * 1024

    static let deprecationWarning =
        "Warning: --password is deprecated because other local users can read command arguments "
        + "and shells save them in their history. Use --password-stdin instead.\n"

    static func validate(password: String?, passwordStdin: Bool) throws {
        if password != nil && passwordStdin {
            throw ValidationError("Use either --password or --password-stdin, not both.")
        }
    }

    /// The password from standard input or `--password`, or nil when neither is used.
    static func resolve(
        password: String?,
        passwordStdin: Bool,
        read: () throws -> String = { try readFromStandardInput() },
        warn: (String) -> Void = { FileHandle.standardError.write(Data($0.utf8)) }
    ) throws -> String? {
        try validate(password: password, passwordStdin: passwordStdin)
        if passwordStdin { return try read() }
        if password != nil { warn(deprecationWarning) }
        return password
    }

    static func readFromStandardInput() throws -> String {
        isatty(STDIN_FILENO) == 1 ? try promptOnTerminal() : try readLine(from: STDIN_FILENO)
    }

    /// Reads one line and leaves everything after it unread, so an interactive
    /// `lume ssh` can pass the rest of standard input to the guest. Only the line
    /// ending is removed: spaces in a password are kept.
    static func readLine(from descriptor: Int32, maximumBytes: Int = maximumBytes) throws -> String {
        var bytes: [UInt8] = []
        var endedWithNewline = false
        while true {
            var byte: UInt8 = 0
            let count = Darwin.read(descriptor, &byte, 1)
            if count < 0 {
                if errno == EINTR { continue }
                throw PasswordInputError.unavailable
            }
            if count == 0 { break }
            if byte == UInt8(ascii: "\n") {
                endedWithNewline = true
                break
            }
            bytes.append(byte)
            // One extra byte is allowed for the "\r" of a "\r\n" line ending.
            if bytes.count > maximumBytes + 1 {
                throw PasswordInputError.tooLong(limit: maximumBytes)
            }
        }
        if bytes.isEmpty && !endedWithNewline { throw PasswordInputError.unavailable }
        if endedWithNewline && bytes.last == UInt8(ascii: "\r") { bytes.removeLast() }
        return try password(from: bytes, maximumBytes: maximumBytes)
    }

    /// Prompts without echo. `readpassphrase` is not used: it needs its own thread
    /// to receive the signal, so Control-C would do nothing in a threaded process.
    private static func promptOnTerminal() throws -> String {
        var original = termios()
        guard tcgetattr(STDIN_FILENO, &original) == 0 else { throw PasswordInputError.unavailable }
        let saved = original
        let restoreTerminal: @Sendable () -> Void = {
            var settings = saved
            tcsetattr(STDIN_FILENO, TCSAFLUSH, &settings)
            FileHandle.standardError.write(Data("\n".utf8))
        }

        // Installed before echo is turned off, so no signal can leave it off.
        let handlers = [SIGINT, SIGTERM, SIGHUP].map { number in
            let previous = signal(number, SIG_IGN)
            let source = DispatchSource.makeSignalSource(signal: number, queue: .global())
            source.setEventHandler {
                restoreTerminal()
                signal(number, SIG_DFL)
                kill(getpid(), number)
            }
            source.resume()
            return (number: number, previous: previous, source: source)
        }
        defer {
            for handler in handlers {
                handler.source.cancel()
                signal(handler.number, handler.previous)
            }
        }

        var noEcho = original
        noEcho.c_lflag &= ~tcflag_t(ECHO)
        guard tcsetattr(STDIN_FILENO, TCSAFLUSH, &noEcho) == 0 else {
            throw PasswordInputError.unavailable
        }
        defer { restoreTerminal() }
        FileHandle.standardError.write(Data("Password: ".utf8))
        return try readLine(from: STDIN_FILENO)
    }

    private static func password(from bytes: [UInt8], maximumBytes: Int) throws -> String {
        guard !bytes.isEmpty else { throw PasswordInputError.empty }
        guard bytes.count <= maximumBytes else {
            throw PasswordInputError.tooLong(limit: maximumBytes)
        }
        guard let password = String(bytes: bytes, encoding: .utf8) else {
            throw PasswordInputError.notUTF8
        }
        return password
    }
}

/// The guest password options shared by the commands that connect over SSH.
struct GuestPasswordOptions: ParsableArguments {
    static let defaultPassword = "lume"

    @Option(
        name: [.short, .long],
        help: "Guest password (default: lume). Deprecated: other local users can read it; use --password-stdin"
    )
    var password: String?

    @Flag(
        name: .customLong("password-stdin"),
        help: "Read the guest password as one line from standard input; prompts without echo on a terminal")
    var passwordStdin: Bool = false

    func validate() throws {
        try PasswordInput.validate(password: password, passwordStdin: passwordStdin)
    }

    func resolve() throws -> String {
        try PasswordInput.resolve(password: password, passwordStdin: passwordStdin)
            ?? Self.defaultPassword
    }
}
