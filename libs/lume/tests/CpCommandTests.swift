import Foundation
import Testing

@testable import lume

@Test("cp parses VM:PATH references as remote endpoints")
func cpParsesRemoteEndpoints() {
    #expect(Cp.parseEndpoint("my-vm:/tmp/file") == .remote(vm: "my-vm", path: "/tmp/file"))
    #expect(Cp.parseEndpoint("my-vm:relative/path") == .remote(vm: "my-vm", path: "relative/path"))
    // Empty remote path (defaults to the guest home directory) is still remote.
    #expect(Cp.parseEndpoint("my-vm:") == .remote(vm: "my-vm", path: ""))
}

@Test("cp keeps host paths local even when they contain a colon")
func cpKeepsHostPathsLocal() {
    #expect(Cp.parseEndpoint("/tmp/file") == .local("/tmp/file"))
    #expect(Cp.parseEndpoint("./build.zip") == .local("./build.zip"))
    // A colon after a path separator is a local path, matching scp.
    #expect(Cp.parseEndpoint("/tmp/x:y") == .local("/tmp/x:y"))
    #expect(Cp.parseEndpoint("./a:b") == .local("./a:b"))
}

@Test("scp file-copy arguments target the host → guest direction")
func scpUploadArguments() throws {
    let client = SystemSSHClient(host: "192.168.64.24")
    let arguments = client.fileCopyArguments(
        localPath: "/tmp/source.txt", remotePath: "/tmp/dest file.txt", upload: true,
        recursive: false)
    let separator = try #require(arguments.firstIndex(of: "--"))

    #expect(!arguments.contains("-r"))
    #expect(arguments.contains("StrictHostKeyChecking=no"))
    #expect(arguments.contains("ServerAliveInterval=15"))
    #expect(
        Array(arguments[(separator + 1)...])
            == ["/tmp/source.txt", "lume@192.168.64.24:/tmp/dest file.txt"])
}

@Test("scp file-copy arguments carry -r and a port override for recursive copies")
func scpRecursiveArgumentsWithPort() throws {
    let client = SystemSSHClient(
        host: "192.168.64.24",
        port: 2222,
        user: "lume",
        password: "secret"
    )
    let arguments = client.fileCopyArguments(
        localPath: "/tmp/local.log", remotePath: "/tmp/out.log", upload: false, recursive: true)
    let separator = try #require(arguments.firstIndex(of: "--"))

    #expect(arguments.contains("-r"))
    #expect(arguments.contains("-P"))
    #expect(arguments.contains("2222"))
    // guest → host: the remote endpoint is the source, the host path the target.
    #expect(
        Array(arguments[(separator + 1)...])
            == ["lume@192.168.64.24:/tmp/out.log", "/tmp/local.log"])
}

/// Runs the system's scp with Lume's arguments against the system's SFTP
/// server, which takes the place of the connection to a guest.
@Test(
    "cp copies the named file in both directions",
    arguments: ["plain.txt", "with space.txt", "it's [1] * ? \\ $HOME.txt"])
func cpCopiesNamedFile(name: String) throws {
    let root = FileManager.default.temporaryDirectory
        .appendingPathComponent("lume-cp-\(UUID().uuidString)")
    let guest = root.appendingPathComponent("guest")
    try FileManager.default.createDirectory(at: guest, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: root) }
    let connection = root.appendingPathComponent("connection.sh")
    try Data("#!/bin/sh\nexec /usr/libexec/sftp-server\n".utf8).write(to: connection)
    try FileManager.default.setAttributes(
        [.posixPermissions: 0o700], ofItemAtPath: connection.path)

    let client = SystemSSHClient(host: "192.168.64.24")
    let remote = guest.appendingPathComponent(name)
    func copy(_ local: URL, upload: Bool) throws {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: SystemSSHClient.scpExecutablePath)
        process.arguments =
            ["-S", connection.path]
            + client.fileCopyArguments(
                localPath: local.path, remotePath: remote.path, upload: upload, recursive: false)
        let result = try SystemSSHClient.runCommand(process, timeout: 20)
        #expect(result.exitCode == 0, "\(result.output)")
    }

    let source = root.appendingPathComponent("source")
    try Data("content".utf8).write(to: source)
    try copy(source, upload: true)
    #expect(try FileManager.default.contentsOfDirectory(atPath: guest.path) == [name])

    let returned = root.appendingPathComponent("returned")
    try copy(returned, upload: false)
    #expect(try Data(contentsOf: returned) == Data("content".utf8))
}
