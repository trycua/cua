import Darwin
import Foundation
import Testing

@testable import lume

/// `read`, but only once there is something to read (or 30 s have passed, which
/// reads as the end). A `read` that blocks on a Unix socket pair can miss the
/// other end's shutdown on macOS and never return.
private func readReady(_ fd: Int32, _ buffer: inout [UInt8]) -> Int {
    var p = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
    guard poll(&p, 1, 30_000) > 0 else { return 0 }
    return read(fd, &buffer, buffer.count)
}

/// The peer may be gone when a test writes: an error, not a signal.
private func ignoreBrokenPipe(_ fd: Int32) {
    var one: Int32 = 1
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, 4)
}

/// A stand-in for the guest agent: each "vsock" connect is one end of a
/// Unix socket pair whose other end runs `agent` on a thread.
private func fakeConnect(
    agent: @escaping @Sendable (Int32) -> Void
) -> VsockForwarder.Connect {
    return { _ in
        var fds: [Int32] = [0, 0]
        guard socketpair(AF_UNIX, SOCK_STREAM, 0, &fds) == 0 else { return nil }
        let (host, guest) = (fds[0], fds[1])
        ignoreBrokenPipe(guest)
        let t = Thread {
            agent(guest)
            Darwin.close(guest)
        }
        t.start()
        return VsockForwarder.Stream(fd: host, close: { Darwin.close(host) })
    }
}

/// An agent that answers a ping, and a forward with an echo of what follows.
private let echoAgent: @Sendable (Int32) -> Void = { fd in
    guard let line = VsockForwarder.readLine(fd, limit: 4096) else { return }
    if line.contains("\"ping\"") {
        VsockForwarder.writeAll(fd, Data("{\"ok\":true}\n".utf8))
        return
    }
    guard line == "{\"op\":\"forward\",\"port\":3211}" else {
        VsockForwarder.writeAll(fd, Data("{\"ok\":false,\"error\":\"bad\"}\n".utf8))
        return
    }
    VsockForwarder.writeAll(fd, Data("{\"ok\":true}\n".utf8))
    var buf = [UInt8](repeating: 0, count: 1024)
    while true {
        let n = readReady(fd, &buf)
        if n <= 0 { break }
        VsockForwarder.writeAll(fd, Data(buf[0..<n]))
    }
    shutdown(fd, SHUT_WR)
}

private func dialLoopback(_ port: UInt16) -> Int32 {
    let fd = socket(AF_INET, SOCK_STREAM, 0)
    ignoreBrokenPipe(fd)
    var a = sockaddr_in()
    a.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
    a.sin_family = sa_family_t(AF_INET)
    a.sin_port = port.bigEndian
    a.sin_addr.s_addr = inet_addr("127.0.0.1")
    let rc = withUnsafePointer(to: &a) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            connect(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
        }
    }
    #expect(rc == 0)
    return fd
}

private func readAll(_ fd: Int32) -> String {
    var out: [UInt8] = []
    var buf = [UInt8](repeating: 0, count: 1024)
    while true {
        let n = readReady(fd, &buf)
        if n <= 0 { break }
        out.append(contentsOf: buf[0..<n])
    }
    return String(decoding: out, as: UTF8.self)
}

@Suite("Host port forwards over vsock")
struct VsockForwarderTests {
    @Test("A loopback connection reaches the guest port through the agent")
    func forwardsThroughTheAgent() throws {
        let forwarder = try VsockForwarder(guestPorts: [3211], connect: fakeConnect(agent: echoAgent))
        defer { forwarder.stop() }
        let host = try #require(forwarder.forwards[3211])
        #expect(host != 0 && host != 3211)
        forwarder.start(onAgent: {})
        let c = dialLoopback(host)
        defer { Darwin.close(c) }
        #expect(VsockForwarder.writeAll(c, Data("hello".utf8)))
        shutdown(c, SHUT_WR)
        #expect(readAll(c) == "hello")
    }

    @Test("Without the agent a connection closes at once")
    func noAgentClosesTheConnection() throws {
        let forwarder = try VsockForwarder(guestPorts: [3211], connect: { _ in nil })
        defer { forwarder.stop() }
        forwarder.start(onAgent: { Issue.record("no agent answered") })
        let c = dialLoopback(try #require(forwarder.forwards[3211]))
        defer { Darwin.close(c) }
        #expect(readAll(c) == "")
        #expect(!forwarder.ping())
    }

    @Test("The agent's first answer to a ping is reported once")
    func agentReadiness() throws {
        let forwarder = try VsockForwarder(guestPorts: [3211, 22], connect: fakeConnect(agent: echoAgent))
        defer { forwarder.stop() }
        let seen = DispatchSemaphore(value: 0)
        forwarder.start(interval: 0.01) { seen.signal() }
        #expect(seen.wait(timeout: .now() + 5) == .success)
        let session = forwarder.session(agent: true)
        #expect(session.agent)
        #expect(Swift.Set(session.forwards.keys) == ["3211", "22"])
        #expect(session.pid == getpid())
    }

    /// Whether `condition` holds within `seconds`.
    private func eventually(_ seconds: TimeInterval = 5, _ condition: () -> Bool) -> Bool {
        let deadline = Date().addingTimeInterval(seconds)
        while !condition() {
            if Date() > deadline { return false }
            Thread.sleep(forTimeInterval: 0.01)
        }
        return true
    }

    /// An agent that reads the request and then neither answers nor closes.
    private static let silentAgent: @Sendable (Int32) -> Void = { fd in
        var buf = [UInt8](repeating: 0, count: 1024)
        while readReady(fd, &buf) > 0 {}
    }

    @Test("A guest that hangs up before it is asked is an answer of no, not a SIGPIPE")
    func hangsUpAtOnce() throws {
        // The guest's end is closed before the forwarder has the stream, so
        // the kernel refuses SO_NOSIGPIPE on it (EINVAL). A signal would end
        // this process, and with it every VM a server runs.
        let connect: VsockForwarder.Connect = { _ in
            var fds: [Int32] = [0, 0]
            guard socketpair(AF_UNIX, SOCK_STREAM, 0, &fds) == 0 else { return nil }
            let host = fds[0]
            Darwin.close(fds[1])
            return VsockForwarder.Stream(fd: host, close: { Darwin.close(host) })
        }
        let forwarder = try VsockForwarder(guestPorts: [], connect: connect)
        #expect(!forwarder.ping())
    }

    @Test("A guest that never answers a request is given up on")
    func silentGuestTimesOut() throws {
        let forwarder = try VsockForwarder(
            guestPorts: [3211], handshakeTimeout: 0.2, connect: fakeConnect(agent: Self.silentAgent))
        defer { forwarder.stop() }
        let startedAt = Date()
        #expect(!forwarder.ping())
        forwarder.start(onAgent: { Issue.record("no agent answered") })
        let c = dialLoopback(try #require(forwarder.forwards[3211]))
        defer { Darwin.close(c) }
        #expect(readAll(c) == "")
        #expect(Date().timeIntervalSince(startedAt) < 5)
        #expect(eventually { forwarder.activeConnections == 0 })
    }

    @Test("A guest that drips an answer does not extend the deadline")
    func drippingGuestTimesOut() throws {
        let forwarder = try VsockForwarder(
            guestPorts: [3211], handshakeTimeout: 0.3,
            connect: fakeConnect(agent: { fd in
                while VsockForwarder.writeAll(fd, Data(" ".utf8)) {
                    Thread.sleep(forTimeInterval: 0.05)
                }
            }))
        defer { forwarder.stop() }
        let startedAt = Date()
        #expect(!forwarder.ping())
        #expect(Date().timeIntervalSince(startedAt) < 3)
    }

    @Test("Connections beyond the limit are closed, and a freed place is used again")
    func connectionLimit() throws {
        let forwarder = try VsockForwarder(
            guestPorts: [3211], maxConnections: 2, connect: fakeConnect(agent: echoAgent))
        defer { forwarder.stop() }
        let port = try #require(forwarder.forwards[3211])
        forwarder.start(onAgent: {})
        let first = dialLoopback(port)
        let second = dialLoopback(port)
        defer { Darwin.close(second) }
        #expect(eventually { forwarder.activeConnections == 2 })

        let refused = dialLoopback(port)
        #expect(readAll(refused) == "")
        Darwin.close(refused)
        #expect(forwarder.activeConnections == 2)

        Darwin.close(first)
        #expect(eventually { forwarder.activeConnections == 1 })
        let third = dialLoopback(port)
        defer { Darwin.close(third) }
        #expect(VsockForwarder.writeAll(third, Data("again".utf8)))
        shutdown(third, SHUT_WR)
        #expect(readAll(third) == "again")
    }

    @Test("A connection without traffic ends after the idle timeout")
    func idleTimeout() throws {
        let forwarder = try VsockForwarder(
            guestPorts: [3211], idleTimeout: 0.3, connect: fakeConnect(agent: echoAgent))
        defer { forwarder.stop() }
        forwarder.start(onAgent: {})
        let startedAt = Date()
        let c = dialLoopback(try #require(forwarder.forwards[3211]))
        defer { Darwin.close(c) }
        #expect(readAll(c) == "")
        #expect(Date().timeIntervalSince(startedAt) < 5)
        #expect(eventually { forwarder.activeConnections == 0 })
    }

    @Test("Stop ends an open connection and one still waiting for the guest")
    func stopEndsConnections() throws {
        for agent in [echoAgent, Self.silentAgent] {
            let forwarder = try VsockForwarder(guestPorts: [3211], connect: fakeConnect(agent: agent))
            forwarder.start(onAgent: {})
            let c = dialLoopback(try #require(forwarder.forwards[3211]))
            defer { Darwin.close(c) }
            #expect(eventually { forwarder.activeConnections == 1 })
            forwarder.stop()
            #expect(eventually(3) { forwarder.activeConnections == 0 })
        }
    }

    @Test("Replies and requests use the microVM init's protocol")
    func protocolLines() {
        #expect(VsockForwarder.isOK("{\"ok\":true}"))
        #expect(!VsockForwarder.isOK("{\"ok\":false,\"error\":\"refused\"}"))
        #expect(!VsockForwarder.isOK("garbage"))
        #expect(
            String(decoding: VsockForwarder.forwardRequest(3211), as: UTF8.self)
                == "{\"op\":\"forward\",\"port\":3211}\n")
    }

    @Test("A resume keeps the devices its state was saved with")
    func socketDeviceFollowsTheSavedState() {
        #expect(VM.usesSocketDevice(forwards: [3211], hasSavedState: false, savedStateHasVsock: false))
        #expect(VM.usesSocketDevice(forwards: [3211], hasSavedState: true, savedStateHasVsock: true))
        #expect(!VM.usesSocketDevice(forwards: [3211], hasSavedState: true, savedStateHasVsock: false))
        #expect(!VM.usesSocketDevice(forwards: [], hasSavedState: false, savedStateHasVsock: false))
    }

    @Test("The session and the state marker live in the VM directory")
    func directoryRecords() throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let dir = VMDirectory(Path(root.path))
        #expect(dir.loadVsockSession() == nil)
        let session = VsockSession(forwards: ["3211": 50123], agent: true, pid: 42)
        dir.saveVsockSession(session)
        #expect(dir.loadVsockSession() == session)
        dir.clearVsockSession()
        #expect(dir.loadVsockSession() == nil)

        dir.markSavedStateVsock(true)
        #expect(!dir.savedStateHasVsock(), "no state, no marker that counts")
        FileManager.default.createFile(atPath: dir.statePath.path, contents: Data())
        #expect(dir.savedStateHasVsock())
        try dir.discardSavedState()
        #expect(!dir.savedStateHasVsock())
        #expect(!dir.stateVsockPath.exists())
    }
}
