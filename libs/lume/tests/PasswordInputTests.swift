import ArgumentParser
import Foundation
import Testing

@testable import lume

private func withInput<T>(_ bytes: [UInt8], _ body: (Int32) throws -> T) throws -> T {
    let pipe = Pipe()
    try pipe.fileHandleForWriting.write(contentsOf: Data(bytes))
    try pipe.fileHandleForWriting.close()
    defer { try? pipe.fileHandleForReading.close() }
    return try body(pipe.fileHandleForReading.fileDescriptor)
}

private func readLine(_ input: String, maximumBytes: Int = 64) throws -> String {
    try withInput(Array(input.utf8)) {
        try PasswordInput.readLine(from: $0, maximumBytes: maximumBytes)
    }
}

private let passwordCommands: [[String]] = [
    ["pull", "image:latest", "--username", "alice"],
    ["cp", "file.txt", "my-vm:/tmp/file.txt"],
    ["ssh", "my-vm"],
    ["shutdown", "my-vm"],
    ["restart", "my-vm"],
]

@Test("a password line loses only its line ending", arguments: [
    ("secret\n", "secret"),
    ("secret\r\n", "secret"),
    ("secret", "secret"),
    ("  two words \t\n", "  two words \t"),
    ("secret\r\r\n", "secret\r"),
    ("secret\r", "secret\r"),
    ("p\u{e4}ss\n", "p\u{e4}ss"),
])
func passwordLineTrimming(input: String, expected: String) throws {
    let password = try readLine(input)
    #expect(password == expected)
}

@Test("only one line is consumed, so an interactive shell receives the rest")
func passwordReadLeavesFollowingInput() throws {
    try withInput(Array("secret\nls -la\nexit\n".utf8)) { descriptor in
        let password = try PasswordInput.readLine(from: descriptor)
        #expect(password == "secret")
        let rest = FileHandle(fileDescriptor: descriptor, closeOnDealloc: false).readDataToEndOfFile()
        #expect(String(decoding: rest, as: UTF8.self) == "ls -la\nexit\n")
    }
}

@Test("the password byte limit excludes the line ending")
func passwordLimit() throws {
    for input in ["12345678\r\n", "12345678\n", "12345678"] {
        let password = try readLine(input, maximumBytes: 8)
        #expect(password == "12345678")
    }
    for input in ["123456789", "123456789\n", "123456789\r\n", "1234567890123\n"] {
        #expect(throws: PasswordInputError.tooLong(limit: 8)) {
            try readLine(input, maximumBytes: 8)
        }
    }
}

@Test("missing, empty and undecodable passwords are refused")
func invalidPasswordInput() {
    #expect(throws: PasswordInputError.unavailable) { try readLine("") }
    #expect(throws: PasswordInputError.empty) { try readLine("\n") }
    #expect(throws: PasswordInputError.empty) { try readLine("\r\n") }
    #expect(throws: PasswordInputError.unavailable) { try PasswordInput.readLine(from: -1) }
    #expect(throws: PasswordInputError.notUTF8) {
        try withInput([0xff, 0xfe, 0x0a]) { try PasswordInput.readLine(from: $0) }
    }
}

@Test("--password still works, with a warning that does not hold the password")
func deprecatedPasswordWarns() throws {
    var warnings: [String] = []
    let password = try PasswordInput.resolve(
        password: "hunter2", passwordStdin: false,
        read: {
            Issue.record("standard input must not be read")
            return ""
        },
        warn: { warnings.append($0) })
    #expect(password == "hunter2")
    #expect(warnings.count == 1)
    #expect(warnings.first?.contains("--password-stdin") == true)
    #expect(warnings.first?.contains("hunter2") == false)
}

@Test("--password-stdin and the default password do not warn")
func supportedPasswordSourcesDoNotWarn() throws {
    var warnings: [String] = []
    let fromInput = try PasswordInput.resolve(
        password: nil, passwordStdin: true, read: { "from stdin" }, warn: { warnings.append($0) })
    #expect(fromInput == "from stdin")
    let absent = try PasswordInput.resolve(
        password: nil, passwordStdin: false, read: { "unused" }, warn: { warnings.append($0) })
    #expect(absent == nil)
    #expect(warnings.isEmpty)
    let guestDefault = try GuestPasswordOptions.parse([]).resolve()
    #expect(guestDefault == "lume")
}

@Test("every password command accepts each source and refuses both", arguments: passwordCommands)
func passwordCommandArguments(command: [String]) throws {
    _ = try Lume.parseAsRoot(command + ["--password-stdin"])
    _ = try Lume.parseAsRoot(command + ["--password", "hunter2"])
    do {
        _ = try Lume.parseAsRoot(command + ["--password", "hunter2", "--password-stdin"])
        Issue.record("both password sources were accepted")
    } catch {
        let message = Lume.message(for: error)
        #expect(message.contains("Use either --password or --password-stdin, not both."))
        #expect(!message.contains("hunter2"))
    }
}

@Test("the guest commands keep the -p short option", arguments: ["ssh", "shutdown", "restart"])
func guestPasswordShortOption(command: String) throws {
    let parsed = try Lume.parseAsRoot([command, "my-vm", "-p", "hunter2"])
    let options =
        (parsed as? SSH)?.passwordOptions ?? (parsed as? Shutdown)?.passwordOptions
        ?? (parsed as? Restart)?.passwordOptions
    #expect(options?.password == "hunter2")
}

@Test("pull --password-stdin requires a username")
func pullPasswordStdinRequiresUsername() {
    for username in [[], ["--username", ""]] {
        do {
            _ = try Lume.parseAsRoot(["pull", "image:latest", "--password-stdin"] + username)
            Issue.record("--password-stdin was accepted without a username")
        } catch {
            #expect(Lume.message(for: error).contains("--password-stdin requires --username."))
        }
    }
}

@Test("ssh passes a command's own --password-stdin through after --")
func sshRemotePasswordStdin() throws {
    let parsed = try Lume.parseAsRoot(["ssh", "my-vm", "--", "docker", "login", "--password-stdin"])
    let command = try #require(parsed as? SSH)
    #expect(!command.passwordOptions.passwordStdin)
    #expect(command.command.suffix(3) == ["docker", "login", "--password-stdin"])
}
