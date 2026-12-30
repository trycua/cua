import Darwin
import Foundation
import Testing

@testable import CuaVZCore

/// The shape the Rust runtime writes (cua-vmm microvm/vz.rs).
let sample = """
    {"kernel":"/k/vmlinux","initrd":"/k/init.cpio","cmdline":"console=hvc0",
     "cpus":2,"memory_mb":2048,
     "disks":[{"path":"base.sqfs","read_only":true},{"path":"scratch.ext4","read_only":false}],
     "mac":"06:00:ac:10:00:02","machine_id":"machine-id","sockets":"/tmp/s",
     "console":"console.log",
     "network":{"gvproxy":"/bin/gvproxy","config":"gvproxy.yaml"},
     "forwards":[{"host":50000,"guest":3211}],"restore":"snap/vzstate"}
    """

@Test func theRuntimesConfigDecodes() throws {
    let c = try JSONDecoder().decode(VZConfig.self, from: Data(sample.utf8))
    #expect(c.memoryMB == 2048)
    #expect(
        c.disks == [.init(path: "base.sqfs", readOnly: true), .init(path: "scratch.ext4", readOnly: false)])
    #expect(c.network == .init(gvproxy: "/bin/gvproxy", config: "gvproxy.yaml"))
    #expect(c.forwards == [.init(host: 50000, guest: 3211)])
    #expect(c.restore == "snap/vzstate")
    #expect(c.problems() == [])
    // No network and no restore are optional.
    var j = try #require(try JSONSerialization.jsonObject(with: Data(sample.utf8)) as? [String: Any])
    j["network"] = nil
    j["restore"] = nil
    let bare = try JSONDecoder().decode(VZConfig.self, from: JSONSerialization.data(withJSONObject: j))
    #expect(bare.network == nil)
    #expect(bare.restore == nil)
}

@Test func theNetworkProgramMayBeNamedGatewayUnderSecureSpaces() throws {
    var j = try #require(try JSONSerialization.jsonObject(with: Data(sample.utf8)) as? [String: Any])
    j["network"] = ["gateway": "/bin/cua-netgw", "config": "netgw.json"]
    let c = try JSONDecoder().decode(VZConfig.self, from: JSONSerialization.data(withJSONObject: j))
    #expect(c.network == .init(gvproxy: "/bin/cua-netgw", config: "netgw.json"))
    // A config naming neither is refused, not guessed.
    j["network"] = ["config": "netgw.json"]
    #expect(throws: (any Error).self) {
        _ = try JSONDecoder().decode(VZConfig.self, from: JSONSerialization.data(withJSONObject: j))
    }
}

@Test func problemsAreReportedBeforeTheFrameworkSeesThem() throws {
    var c = try JSONDecoder().decode(VZConfig.self, from: Data(sample.utf8))
    c.sockets = "/" + String(repeating: "x", count: 100)
    #expect(c.problems().first?.contains("too long") == true, "\(c.problems())")
    c.sockets = "/tmp/s"
    c.cpus = 0
    c.disks = []
    #expect(c.problems().count == 2)
}

@Test func connectLines() {
    #expect(parseConnect("CONNECT 1024\n") == 1024)
    #expect(parseConnect("CONNECT 52") == 52)
    #expect(parseConnect("CONNECT") == nil)
    #expect(parseConnect("connect 1024") == nil)
    #expect(parseConnect("CONNECT x") == nil)
    #expect(parseConnect("CONNECT 1 2") == nil)
}

@Test func controlLinesAreOneJsonLine() throws {
    let line = ControlReply(ok: true, state: "paused", ms: 12).line()
    #expect(line.last == 0x0A)
    let back = try JSONDecoder().decode(ControlReply.self, from: line.dropLast())
    #expect(back == ControlReply(ok: true, state: "paused", ms: 12))
    let req = try JSONDecoder().decode(ControlRequest.self, from: Data(#"{"op":"save","path":"/x"}"#.utf8))
    #expect(req == ControlRequest(op: "save", path: "/x"))
}

@Test func readLineStopsAtTheNewline() {
    var fds: [Int32] = [0, 0]
    #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &fds) == 0)
    defer {
        close(fds[0])
        close(fds[1])
    }
    #expect(Sockets.writeAll(fds[1], Data("CONNECT 1024\nrest".utf8)))
    #expect(Sockets.readLine(fds[0]) == "CONNECT 1024")
    var buf = [UInt8](repeating: 0, count: 4)
    #expect(read(fds[0], &buf, 4) == 4)
    #expect(String(decoding: buf, as: UTF8.self) == "rest", "nothing past the line was consumed")
    shutdown(fds[1], SHUT_WR)
    #expect(Sockets.readLine(fds[0]) == nil, "EOF")
}

func readAll(_ fd: Int32) -> Data {
    var out = Data()
    var buf = [UInt8](repeating: 0, count: 8192)
    while true {
        let n = read(fd, &buf, buf.count)
        if n <= 0 { return out }
        out.append(contentsOf: buf[0..<n])
    }
}

@Test func spliceCarriesBothWaysAndHalfCloses() async {
    var a: [Int32] = [0, 0]
    var b: [Int32] = [0, 0]
    #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &a) == 0)
    #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &b) == 0)
    let (a0, a1, b0, b1) = (a[0], a[1], b[0], b[1])
    let ended = DispatchSemaphore(value: 0)
    Sockets.splice(a1, b1) {
        close(a1)
        close(b1)
        ended.signal()
    }
    let big = Data((0..<300_000).map { UInt8($0 % 251) })
    Thread {
        Sockets.writeAll(a0, big)
        shutdown(a0, SHUT_WR)
    }.start()
    #expect(readAll(b0) == big, "a to b, then EOF")
    #expect(Sockets.writeAll(b0, Data("pong".utf8)))
    shutdown(b0, SHUT_WR)
    #expect(String(decoding: readAll(a0), as: UTF8.self) == "pong")
    #expect(ended.wait(timeout: .now() + 5) == .success, "both directions ended")
    close(a0)
    close(b0)
}

/// A closed client and a guest server that never answers the end of its
/// stream: the connection must not be held for good.
@Test func spliceEndsAConnectionLeftHalfClosed() {
    var a: [Int32] = [0, 0]
    var b: [Int32] = [0, 0]
    #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &a) == 0)
    #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &b) == 0)
    let (a0, a1, b0, b1) = (a[0], a[1], b[0], b[1])
    let ended = DispatchSemaphore(value: 0)
    Sockets.splice(a1, b1, idle: 0.2) {
        close(a1)
        close(b1)
        ended.signal()
    }
    #expect(Sockets.writeAll(a0, Data("hi".utf8)))
    close(a0)
    #expect(readAll(b0) == Data("hi".utf8), "what was sent, then EOF")
    #expect(ended.wait(timeout: .now() + 10) == .success, "held after its client left")
    close(b0)
}

@Test func spliceCarriesASlowAnswerAfterTheEnd() {
    var a: [Int32] = [0, 0]
    var b: [Int32] = [0, 0]
    #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &a) == 0)
    #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &b) == 0)
    let (a0, a1, b0, b1) = (a[0], a[1], b[0], b[1])
    Sockets.splice(a1, b1, idle: 1) {
        close(a1)
        close(b1)
    }
    shutdown(a0, SHUT_WR)
    Thread {
        // Longer than the limit in all, never idle for it.
        for _ in 0..<12 {
            usleep(125_000)
            Sockets.writeAll(b0, Data("part ".utf8))
        }
        close(b0)
    }.start()
    #expect(
        String(decoding: readAll(a0), as: UTF8.self) == String(repeating: "part ", count: 12))
    close(a0)
}

/// A guest or client that sends half a line and then nothing.
@Test func readLineGivesUpOnASilentPeer() {
    var fds: [Int32] = [0, 0]
    #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &fds) == 0)
    let (mine, theirs) = (fds[0], fds[1])
    #expect(Sockets.writeAll(theirs, Data("{\"ok\"".utf8)))
    let ended = DispatchSemaphore(value: 0)
    Thread {
        #expect(Sockets.readLine(mine, within: 0.2) == nil)
        ended.signal()
    }.start()
    #expect(ended.wait(timeout: .now() + 10) == .success, "waited for good")
    close(theirs)
    close(mine)
}

@Test func loopbackListenersRefuseATakenPort() throws {
    let fd = try Sockets.listenLoopback(0)
    defer { close(fd) }
    var addr = sockaddr_in()
    var len = socklen_t(MemoryLayout<sockaddr_in>.size)
    _ = withUnsafeMutablePointer(to: &addr) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { getsockname(fd, $0, &len) }
    }
    let port = UInt16(bigEndian: addr.sin_port)
    #expect(throws: (any Error).self) { try Sockets.listenLoopback(port) }
}

@Test func logsAreReadableByTheirOwnerOnly() throws {
    let path = NSTemporaryDirectory() + "cua-vz-log-\(UUID().uuidString)"
    let older = path + ".1"
    defer {
        unlink(path)
        unlink(older)
    }
    // One an earlier version left readable by others.
    #expect(FileManager.default.createFile(
        atPath: path, contents: Data("old\n".utf8), attributes: [.posixPermissions: 0o644]))
    let fd = try Sockets.openLog(path)
    defer { close(fd) }
    #expect(Sockets.writeAll(fd, Data("new\n".utf8)))
    var st = stat()
    #expect(fstat(fd, &st) == 0)
    #expect(st.st_mode & 0o777 == 0o600)
    #expect(try String(contentsOfFile: path, encoding: .utf8) == "old\nnew\n")
    // Nor is the older copy the size limit makes.
    #expect(copyfile(path, older, nil, copyfile_flags_t(COPYFILE_DATA | COPYFILE_CLONE)) == 0)
    #expect(stat(older, &st) == 0)
    #expect(st.st_mode & 0o777 == 0o600)
}

@Test func aSavedMachineIdentifierIsNeverReplaced() throws {
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("cua-vz-id-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: dir) }
    let file = dir.appendingPathComponent("machine-id")
    let fresh = { Data("new".utf8) }

    // A restore needs the identifier its checkpoint was taken with.
    #expect(throws: (any Error).self) { _ = try MachineID.load(file, restoring: true, create: fresh) }
    #expect(!FileManager.default.fileExists(atPath: file.path))

    // The first boot makes one; later boots and restores read it.
    #expect(try MachineID.load(file, restoring: false) { Data("saved".utf8) } == Data("saved".utf8))
    #expect(try MachineID.load(file, restoring: false, create: fresh) == Data("saved".utf8))
    #expect(try MachineID.load(file, restoring: true, create: fresh) == Data("saved".utf8))

    // One that cannot be read is an error, not a missing one.
    try FileManager.default.setAttributes([.posixPermissions: 0], ofItemAtPath: file.path)
    #expect(throws: (any Error).self) { _ = try MachineID.load(file, restoring: false, create: fresh) }
    try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: file.path)
    #expect(try Data(contentsOf: file) == Data("saved".utf8))
}
