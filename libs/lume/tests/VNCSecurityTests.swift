import ArgumentParser
import Darwin
import Foundation
import Testing

@testable import lume

private func temporaryVMDirectory() throws -> VMDirectory {
    let url = FileManager.default.temporaryDirectory
        .appendingPathComponent("lume-vnc-security-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
    return VMDirectory(Path(url.path))
}

private func mode(of url: URL) throws -> Int {
    let attributes = try FileManager.default.attributesOfItem(atPath: url.path)
    return try #require(attributes[.posixPermissions] as? Int)
}

// MARK: - Who can reach the server

@MainActor
@Suite(.serialized)
struct VNCListenerTests {
    /// Starts the system's own VNC server and returns the sockets it listens on.
    private func sockets(
        of service: DefaultVNCService, listen: VNCListen
    ) async throws -> [VNCListenerBinding.ListeningSocket] {
        try await service.start(port: 0, listen: listen, virtualMachine: nil)
        let url = try #require(service.url.flatMap(URLComponents.init(string:)))
        let port = try #require(url.port)
        return VNCListenerBinding.listeningSockets().filter { Int($0.port) == port }
    }

    @Test("the VNC server listens on 127.0.0.1 only by default")
    func loopbackByDefault() async throws {
        let directory = try temporaryVMDirectory()
        defer { try? FileManager.default.removeItem(at: directory.dir.url) }
        let service = DefaultVNCService(vmDirectory: directory)
        defer { service.stop() }

        try await service.start(port: 0, virtualMachine: nil)
        let url = try #require(service.url.flatMap(URLComponents.init(string:)))
        let port = try #require(url.port.flatMap(UInt16.init(exactly:)))
        let sockets = VNCListenerBinding.listeningSockets().filter { $0.port == port }
        #expect(sockets.map(\.address) == ["127.0.0.1"])
        try VNCListenerBinding.requireLoopback(port: port)
        #expect(url.password?.utf8.count == VNCPassword.length)
        #expect(try mode(of: directory.sessionsPath.url) == 0o600)
    }

    @Test("a requested port is on loopback too")
    func loopbackWithFixedPort() async throws {
        let directory = try temporaryVMDirectory()
        defer { try? FileManager.default.removeItem(at: directory.dir.url) }
        // A port that was free a moment ago.
        let probe = DefaultVNCService(vmDirectory: directory)
        let free = try #require(try await sockets(of: probe, listen: .loopback).first).port
        probe.stop()
        try await Task.sleep(nanoseconds: 200_000_000)

        let service = DefaultVNCService(vmDirectory: directory)
        defer { service.stop() }
        try await service.start(port: Int(free), virtualMachine: nil)
        let sockets = VNCListenerBinding.listeningSockets().filter { $0.port == free }
        #expect(sockets.map(\.address) == ["127.0.0.1"])
    }

    @Test("'all' opens one server to the network, and only that one, also when both start at once")
    func allIsPerServer() async throws {
        let openDirectory = try temporaryVMDirectory()
        let closedDirectory = try temporaryVMDirectory()
        defer {
            try? FileManager.default.removeItem(at: openDirectory.dir.url)
            try? FileManager.default.removeItem(at: closedDirectory.dir.url)
        }
        let open = DefaultVNCService(vmDirectory: openDirectory)
        let closed = DefaultVNCService(vmDirectory: closedDirectory)
        defer {
            open.stop()
            closed.stop()
        }

        async let openSockets = sockets(of: open, listen: .all)
        async let closedSockets = sockets(of: closed, listen: .loopback)
        let (reachable, local) = try await (openSockets, closedSockets)

        #expect(!reachable.isEmpty && reachable.allSatisfy { !$0.isLoopback })
        #expect(local.map(\.address) == ["127.0.0.1"])
        let port = try #require(reachable.first).port
        #expect(throws: VNCListenerBindingError.self) {
            try VNCListenerBinding.requireLoopback(port: port)
        }
    }

    @Test("a port nothing listens on is not accepted as loopback")
    func noListener() {
        #expect(throws: VNCListenerBindingError.self) {
            try VNCListenerBinding.requireLoopback(port: 0)
        }
    }

    @Test("an empty password is refused")
    func emptyPassword() async throws {
        let directory = try temporaryVMDirectory()
        defer { try? FileManager.default.removeItem(at: directory.dir.url) }
        let service = DefaultVNCService(vmDirectory: directory)
        await #expect(throws: VNCPasswordError.self) {
            try await service.start(port: 0, password: "", virtualMachine: nil)
        }
        #expect(!directory.sessionsPath.exists())
    }
}

@Test("--vnc-listen defaults to loopback, parses 'all', and conflicts with --vnc disabled")
func vncListenOption() throws {
    #expect(try Run.parse(["vm"]).vncListen == .loopback)
    #expect(try Run.parse(["vm", "--vnc-listen", "all"]).vncListen == .all)
    #expect(throws: (any Error).self) { try Run.parse(["vm", "--vnc-listen", "0.0.0.0"]) }
    #expect(
        VNCPolicy.conflictingOption(
            policy: .disabled, displayMode: .none, vncPort: 0, vncPassword: nil, vncListen: .all)
            == "--vnc-listen")
}

@Test("the run API defaults to loopback and rejects unknown vncListen values")
func vncListenRequest() throws {
    func request(_ json: String) throws -> RunVMRequest {
        try JSONDecoder().decode(RunVMRequest.self, from: Data(json.utf8))
    }
    #expect(try request("{}").parsedVNCListen() == .loopback)
    #expect(try request(#"{"vncListen":"all"}"#).parsedVNCListen() == .all)
    #expect(throws: (any Error).self) { try request(#"{"vncListen":"any"}"#).parsedVNCListen() }
    #expect(throws: (any Error).self) {
        try request(#"{"vncListen":"all","vnc":"disabled","noDisplay":true}"#)
            .validatedVNCPolicy(noDisplayDefault: true)
    }
}

// MARK: - Password

@Test("generated passwords use all eight bytes VNC checks and do not repeat")
func generatedPasswords() {
    let passwords = (0..<2000).map { _ in VNCPassword.generate() }
    #expect(passwords.allSatisfy { $0.utf8.count == 8 && $0.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber) } })
    #expect(Swift.Set(passwords).count == passwords.count)
    // Every position varies; the old word lists shared most of their first bytes.
    for position in 0..<8 {
        let seen = Swift.Set(passwords.map { Array($0)[position] })
        #expect(seen.count > 50)
    }
}

@Test("the session URL carries any password unchanged")
func sessionURLRoundTrip() throws {
    for password in ["Abc12345", "p@ss:w/r", "a b%c#?&"] {
        let url = VNCPassword.sessionURL(password: password, port: 5901)
        let components = try #require(
            URLComponents(string: url.replacingOccurrences(of: "vnc://", with: "http://")))
        #expect(components.password == password)
        #expect(components.port == 5901)
        #expect(components.host == "127.0.0.1")
    }
}

@Test("a detached run never puts the VNC password in its child's arguments")
func detachedPassword() {
    for option in [["--vnc-password", "s3cret"], ["--vnc-password=s3cret"]] {
        let arguments = DetachedVMRunner.childArguments(
            from: ["/path/to/lume", "run", "vm", "--detach"] + option + ["--vnc-port", "5901"])
        #expect(arguments == ["run", "vm", "--vnc-port", "5901", "--display", "none"])
    }
}

@Test("a command's standard input is delivered and stays out of its arguments")
func standardInputReachesCommand() throws {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/bin/cat")
    let secret = Data(repeating: 0x61, count: 300_000)
    let result = try SystemSSHClient.runCommand(process, standardInput: secret, timeout: 10)
    #expect(result.exitCode == 0)
    #expect(result.output.utf8.count == secret.count)

    // A command that ends without reading must not take this process with it.
    let ignoring = Process()
    ignoring.executableURL = URL(fileURLWithPath: "/usr/bin/true")
    #expect(try SystemSSHClient.runCommand(ignoring, standardInput: secret, timeout: 10).exitCode == 0)
}

@MainActor
@Test("vncdotool gets the password in its environment, never in its arguments")
func vncdoPassword() throws {
    let directory = try temporaryVMDirectory()
    defer { try? FileManager.default.removeItem(at: directory.dir.url) }
    let log = directory.dir.url.appendingPathComponent("log")
    let executable = directory.dir.url.appendingPathComponent("vncdo")
    func install(version: String) throws {
        let script = """
            #!/bin/sh
            if [ "$1" = --version ]; then echo "\(version)"; exit 0; fi
            printf 'args=%s\\nenv=%s\\n' "$*" "$VNCDOTOOL_PASSWORD" > '\(log.path)'
            """
        try script.write(to: executable, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: executable.path)
    }

    try install(version: "vncdo 2.0.0")
    try VNCDriver.requirePasswordEnvironment(vncdo: executable.path)
    try VNCDriver(vncdo: executable.path, host: "127.0.0.1", port: 5999, password: "s3cret", screenshotDir: nil)
        .key("enter")
    let output = try String(contentsOf: log, encoding: .utf8)
    #expect(output.contains("env=s3cret"))
    #expect(!output.split(separator: "\n")[0].contains("s3cret"))

    for old in ["vncdo 1.4.2", "", "usage: vncdo"] {
        try install(version: old)
        #expect(throws: VNCDriverError.self) {
            try VNCDriver.requirePasswordEnvironment(vncdo: executable.path)
        }
    }
}

@Test("a private file replaces a link or a readable file instead of writing through it")
func privateFile() throws {
    let directory = try temporaryVMDirectory()
    defer { try? FileManager.default.removeItem(at: directory.dir.url) }
    let target = directory.dir.url.appendingPathComponent("target")
    let file = directory.dir.url.appendingPathComponent("secret")
    try Data("keep".utf8).write(to: target)
    try FileManager.default.createSymbolicLink(at: file, withDestinationURL: target)

    try PrivateFile.write(Data("one".utf8), to: file)
    #expect(try String(contentsOf: target, encoding: .utf8) == "keep")
    #expect(try String(contentsOf: file, encoding: .utf8) == "one")
    #expect(try mode(of: file) == 0o600)

    try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: file.path)
    try PrivateFile.write(Data("two".utf8), to: file)
    #expect(try mode(of: file) == 0o600)
    #expect(try FileManager.default.contentsOfDirectory(atPath: directory.dir.url.path).count == 2)
}
