import Darwin
import Foundation
import Testing

@testable import lume

/// A temporary directory for test sockets, short enough for `sun_path`.
private final class SocketDir {
    let path: String

    init() {
        var template = Array("/tmp/lvu.XXXXXX".utf8CString)
        let made = template.withUnsafeMutableBufferPointer { mkdtemp($0.baseAddress!) }
        precondition(made != nil)
        path = String(decoding: template.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }, as: UTF8.self)
    }

    deinit {
        if let names = try? FileManager.default.contentsOfDirectory(atPath: path) {
            for name in names { unlink(path + "/" + name) }
        }
        rmdir(path)
    }
}

/// A listening Unix stream socket bound at `path`.
private func listenUnix(_ path: String) -> Int32 {
    let fd = socket(AF_UNIX, SOCK_STREAM, 0)
    precondition(fd >= 0)
    var address = sockaddr_un()
    address.sun_family = sa_family_t(AF_UNIX)
    let bytes = Array(path.utf8)
    withUnsafeMutableBytes(of: &address.sun_path) { raw in
        raw.copyBytes(from: bytes)
        raw[bytes.count] = 0
    }
    let length = socklen_t(MemoryLayout.offset(of: \sockaddr_un.sun_path)! + bytes.count + 1)
    address.sun_len = UInt8(length)
    let bound = withUnsafePointer(to: &address) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(fd, $0, length) }
    }
    precondition(bound == 0 && listen(fd, 16) == 0)
    return fd
}

private func socketPair() -> (Int32, Int32) {
    var fds: [Int32] = [-1, -1]
    precondition(socketpair(AF_UNIX, SOCK_STREAM, 0, &fds) == 0)
    for fd in fds {
        var one: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, 4)
    }
    return (fds[0], fds[1])
}

/// Waits up to `seconds` for `fd` to be readable.
private func readable(_ fd: Int32, seconds: Double = 5) -> Bool {
    var p = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
    return poll(&p, 1, Int32(seconds * 1000)) == 1
}

/// Reads until EOF (or 5 s of silence).
private func readToEOF(_ fd: Int32) -> Data {
    var data = Data()
    var buf = [UInt8](repeating: 0, count: 4096)
    while readable(fd) {
        let n = read(fd, &buf, buf.count)
        if n <= 0 { break }
        data.append(contentsOf: buf[0..<n])
    }
    return data
}

private func writeAll(_ fd: Int32, _ data: Data) {
    #expect(VsockForwarder.writeAll(fd, data))
}

/// Accepts one connection on `listener` within 5 s.
private func acceptOne(_ listener: Int32) -> Int32? {
    guard readable(listener) else { return nil }
    let fd = accept(listener, nil, nil)
    guard fd >= 0 else { return nil }
    var one: Int32 = 1
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, 4)
    return fd
}

private func waitUntil(_ condition: () -> Bool) -> Bool {
    for _ in 0..<500 {
        if condition() { return true }
        usleep(10_000)
    }
    return condition()
}

private final class Counter: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0
    func add() { lock.lock(); count += 1; lock.unlock() }
    var value: Int { lock.lock(); defer { lock.unlock() }; return count }
}

@Suite("VsockUnixForward parsing")
struct VsockUnixForwardParsingTests {
    @Test("PORT=PATH parses")
    func parses() throws {
        let forward = try VsockUnixForward(argument: "6000=/tmp/app.sock")
        #expect(forward.port == 6000)
        #expect(forward.path == "/tmp/app.sock")
        #expect(try VsockUnixForward(argument: "1=/a").port == 1)
        #expect(try VsockUnixForward(argument: "65535=/a").port == 65535)
        // Only the first '=' separates; the rest belongs to the path.
        #expect(try VsockUnixForward(argument: "7=/tmp/a=b.sock").path == "/tmp/a=b.sock")
    }

    @Test("Bad ports are refused", arguments: [
        "0=/a", "65536=/a", "-1=/a", "+5=/a", " 5=/a", "0x10=/a", "abc=/a", "=/a",
        "99999999999999999999=/a", "4294967296=/a",
    ])
    func badPorts(_ argument: String) {
        #expect(throws: VsockUnixForwardError.self) { try VsockUnixForward(argument: argument) }
    }

    @Test("Bad paths are refused")
    func badPaths() {
        let long = "/" + String(repeating: "a", count: VsockUnixForward.maxPathBytes)
        for argument in [
            "5000", "5000=", "5000=relative.sock", "5000=./a.sock", "5000=/tmp/../etc/x",
            "5000=/tmp/..", "5000=/a\u{0}b", "5000=" + long,
        ] {
            #expect(throws: VsockUnixForwardError.self, "\(argument)") {
                try VsockUnixForward(argument: argument)
            }
        }
        // Exactly at the limit is accepted; dots inside a name are fine.
        let atLimit = "/" + String(repeating: "a", count: VsockUnixForward.maxPathBytes - 1)
        #expect((try? VsockUnixForward(argument: "5000=" + atLimit)) != nil)
        #expect((try? VsockUnixForward(argument: "5000=/tmp/a..b/.c.sock")) != nil)
        #expect(VsockUnixForward.maxPathBytes == 103)
    }

    @Test("Duplicate ports and the time service's port are refused")
    func duplicates() throws {
        let a = try VsockUnixForward(port: 6000, path: "/tmp/a.sock")
        let b = try VsockUnixForward(port: 6000, path: "/tmp/b.sock")
        let c = try VsockUnixForward(port: 6001, path: "/tmp/a.sock")
        #expect(throws: VsockUnixForwardError.duplicatePort(6000)) {
            try VsockUnixForward.validate([a, b])
        }
        #expect(throws: VsockUnixForwardError.portInUse(6001)) {
            try VsockUnixForward.validate([a, c], guestTimePort: 6001)
        }
        try VsockUnixForward.validate([a, c], guestTimePort: 5000)
    }

    @Test("The run command parses and validates --vsock-unix")
    func runCommand() throws {
        let run = try Run.parse([
            "my-vm", "--vsock-unix", "6000=/tmp/a.sock", "--vsock-unix", "6001=/tmp/b.sock",
        ])
        try run.validate()
        #expect(try run.parsedVsockUnixForwards.map(\.port) == [6000, 6001])
        #expect(try Run.parse(["my-vm"]).vsockUnix.isEmpty)
        for args in [
            ["my-vm", "--vsock-unix", "0=/tmp/a.sock"],
            ["my-vm", "--vsock-unix", "6000=tmp/a.sock"],
            ["my-vm", "--vsock-unix", "6000=/tmp/a.sock", "--vsock-unix", "6000=/tmp/b.sock"],
            ["my-vm", "--vsock-unix", "5000=/tmp/a.sock", "--time-vsock", "5000"],
        ] {
            #expect(throws: (any Error).self, "\(args)") { try Run.parse(args).validate() }
        }
    }

    @Test("A mapping adds the socket device on a cold boot only")
    func socketDevice() throws {
        let forward = try VsockUnixForward(port: 6000, path: "/tmp/a.sock")
        #expect(VM.usesSocketDevice(
            forwards: [], vsockUnixForwards: [forward], hasSavedState: false, savedStateHasVsock: false))
        #expect(!VM.usesSocketDevice(
            forwards: [], vsockUnixForwards: [forward], hasSavedState: true, savedStateHasVsock: false))
        var context = VMVirtualizationServiceContext(
            cpuCount: 1, memorySize: 1, display: "1024x768", sharedDirectories: nil, mount: nil,
            hardwareModel: nil, machineIdentifier: nil, macAddress: "", diskPath: Path("/d"),
            nvramPath: Path("/n"), recoveryMode: false, usbMassStoragePaths: nil,
            additionalDiskPaths: nil, networkMode: .nat)
        #expect(!context.needsSocketDevice)
        context.vsockUnixForwards = [forward]
        #expect(context.needsSocketDevice)
    }
}

/// Whether every descriptor for the other end of the socket pair `fd`
/// belongs to is closed.
private func peerClosed(_ fd: Int32) -> Bool {
    var b: UInt8 = 0
    return send(fd, &b, 1, MSG_NOSIGNAL | MSG_DONTWAIT) < 0 && errno == EPIPE
}

private func openDescriptors() -> Int {
    (0..<getdtablesize()).filter { fcntl($0, F_GETFD) >= 0 }.count
}

@Suite("VsockUnixForwarder", .serialized)
struct VsockUnixForwarderTests {
    @Test("Bytes flow both ways, and each end-of-stream passes on as a half-close")
    func echoAndHalfClose() throws {
        let dir = SocketDir()
        let path = dir.path + "/s"
        let listener = listenUnix(path)
        defer { close(listener) }
        let forwarder = try VsockUnixForwarder(forward: VsockUnixForward(port: 6000, path: path))
        defer { forwarder.stop() }

        let (guest, guestSide) = socketPair()
        defer { close(guest) }
        let taken1 = forwarder.accept(guestFD: guestSide, close: { close(guestSide) })
        #expect(taken1)
        let host = try #require(acceptOne(listener))
        defer { close(host) }

        // Guest to host, then the guest half-closes.
        let request = Data((0..<300_000).map { UInt8($0 % 251) })
        let writer = Thread { writeAll(guest, request); shutdown(guest, SHUT_WR) }
        writer.start()
        #expect(readToEOF(host) == request)

        // The host can still answer after the guest's half-close.
        writeAll(host, Data("pong".utf8))
        shutdown(host, SHUT_WR)
        #expect(readToEOF(guest) == Data("pong".utf8))
        #expect(waitUntil { forwarder.activeConnections == 0 })
    }

    @Test("The guest end is closed exactly once when each copy ends")
    func guestEndClosed() throws {
        let dir = SocketDir()
        let path = dir.path + "/s"
        let listener = listenUnix(path)
        defer { close(listener) }
        let forwarder = try VsockUnixForwarder(forward: VsockUnixForward(port: 6000, path: path))
        defer { forwarder.stop() }
        let closes = Counter()
        for _ in 0..<20 {
            let (guest, guestSide) = socketPair()
            let taken2 = forwarder.accept(guestFD: guestSide, close: { closes.add(); close(guestSide) })
            #expect(taken2)
            let host = try #require(acceptOne(listener))
            close(guest)
            // The guest's end of stream reaches the host, and the host's
            // close ends the copy.
            #expect(readToEOF(host).isEmpty)
            close(host)
        }
        #expect(waitUntil { forwarder.activeConnections == 0 })
        #expect(waitUntil { closes.value == 20 })
    }

    @Test("A peer that hangs up while the other side is idle ends the copy without spinning")
    func hangUpWithoutBusyLoop() throws {
        let dir = SocketDir()
        let path = dir.path + "/s"
        let listener = listenUnix(path)
        defer { close(listener) }
        let forwarder = try VsockUnixForwarder(forward: VsockUnixForward(port: 6000, path: path))
        defer { forwarder.stop() }
        let (guest, guestSide) = socketPair()
        defer { close(guest) }
        let taken3 = forwarder.accept(guestFD: guestSide, close: { close(guestSide) })
        #expect(taken3)
        let host = try #require(acceptOne(listener))
        // The host goes away for good while the guest has sent nothing.
        close(host)
        // The guest sees the end, and the forwarder closes its end once the
        // guest finishes too.
        #expect(readToEOF(guest).isEmpty)
        shutdown(guest, SHUT_WR)
        #expect(waitUntil { forwarder.activeConnections == 0 })
    }

    @Test("A host that hangs up while bytes are queued for it ends the copy")
    func hangUpWithQueuedBytes() throws {
        let (guest, guestSide) = socketPair()
        let (host, hostSide) = socketPair()
        var hostClosed = false
        let floodDone = DispatchSemaphore(value: 0)
        defer {
            if !hostClosed { close(host) }
            close(guest)
        }
        // Fill the guest-to-host path so bytes stay queued (never read by
        // the host), then have the host go away: Darwin reports POLLHUP
        // without POLLOUT on the write side.
        let done = DispatchSemaphore(value: 0)
        let pumpThread = Thread {
            VsockUnixForwarder.pump(guestSide, hostSide, idleTimeout: 30, bufferSize: 4096)
            done.signal()
        }
        pumpThread.start()
        let flood = Thread {
            defer { floodDone.signal() }
            let chunk = Data(repeating: 7, count: 65536)
            for _ in 0..<64 {
                if !VsockForwarder.writeAll(guest, chunk) { break }
            }
        }
        flood.start()
        usleep(300_000)
        close(host)
        hostClosed = true
        #expect(done.wait(timeout: .now() + 10) == .success)
        close(guestSide)
        close(hostSide)
        #expect(floodDone.wait(timeout: .now() + 10) == .success)
    }

    @Test("Descriptors that are not open are refused")
    func invalidDescriptorRefused() throws {
        let dir = SocketDir()
        let forwarder = try VsockUnixForwarder(
            forward: VsockUnixForward(port: 6000, path: dir.path + "/s"))
        defer { forwarder.stop() }
        let takenInvalid = forwarder.accept(guestFD: -1, close: { @Sendable in })
        #expect(!takenInvalid)
        #expect(forwarder.activeConnections == 0)
    }

    @Test("Each connection reaches whatever listens at the path now")
    func reconnectAfterRebind() throws {
        let dir = SocketDir()
        let path = dir.path + "/s"
        let forwarder = try VsockUnixForwarder(forward: VsockUnixForward(port: 6000, path: path))
        defer { forwarder.stop() }

        for round in 0..<3 {
            unlink(path)
            let listener = listenUnix(path)
            let (guest, guestSide) = socketPair()
            let taken4 = forwarder.accept(guestFD: guestSide, close: { close(guestSide) })
            #expect(taken4)
            let host = try #require(acceptOne(listener))
            writeAll(guest, Data("round \(round)".utf8))
            shutdown(guest, SHUT_WR)
            #expect(readToEOF(host) == Data("round \(round)".utf8))
            close(host)
            close(guest)
            // The service stops: its socket goes away until the next round.
            close(listener)
        }

        // Nothing listens: the guest's connection closes at once.
        let (guest, guestSide) = socketPair()
        defer { close(guest) }
        let taken5 = forwarder.accept(guestFD: guestSide, close: { close(guestSide) })
        #expect(taken5)
        #expect(readToEOF(guest).isEmpty)
        #expect(waitUntil { forwarder.activeConnections == 0 })
    }

    @Test("A missing path, a symbolic link or a non-socket is refused")
    func refusesBadTargets() throws {
        let dir = SocketDir()
        let path = dir.path + "/s"
        let listener = listenUnix(path)
        defer { close(listener) }
        let link = dir.path + "/link"
        #expect(symlink(path, link) == 0)
        let file = dir.path + "/file"
        #expect(FileManager.default.createFile(atPath: file, contents: Data()))

        #expect(VsockUnixForwarder.connectUnix(path: dir.path + "/missing") == .failure(.missing(ENOENT)))
        #expect(VsockUnixForwarder.connectUnix(path: link) == .failure(.notSocket))
        #expect(VsockUnixForwarder.connectUnix(path: file) == .failure(.notSocket))
        #expect(VsockUnixForwarder.connectUnix(path: dir.path) == .failure(.notSocket))
        // Nothing was connected through the link.
        var p = pollfd(fd: listener, events: Int16(POLLIN), revents: 0)
        #expect(poll(&p, 1, 100) == 0)

        // Through the forwarder, a guest connection to a link is just closed.
        let forwarder = try VsockUnixForwarder(forward: VsockUnixForward(port: 6000, path: link))
        defer { forwarder.stop() }
        let (guest, guestSide) = socketPair()
        defer { close(guest) }
        let taken6 = forwarder.accept(guestFD: guestSide, close: { close(guestSide) })
        #expect(taken6)
        #expect(readToEOF(guest).isEmpty)
        #expect(poll(&p, 1, 100) == 0)

        if case .success(let fd) = VsockUnixForwarder.connectUnix(path: path) {
            close(fd)
        } else {
            Issue.record("A real socket should connect")
        }
    }

    @Test("Connections beyond the limit are refused until one ends")
    func connectionCap() throws {
        let dir = SocketDir()
        let path = dir.path + "/s"
        let listener = listenUnix(path)
        defer { close(listener) }
        let forwarder = try VsockUnixForwarder(
            forward: VsockUnixForward(port: 6000, path: path), maxConnections: 2)
        defer { forwarder.stop() }

        var open: [(guest: Int32, host: Int32)] = []
        for _ in 0..<2 {
            let (guest, guestSide) = socketPair()
            let taken7 = forwarder.accept(guestFD: guestSide, close: { close(guestSide) })
            #expect(taken7)
            open.append((guest, try #require(acceptOne(listener))))
        }
        #expect(forwarder.activeConnections == 2)

        // A third is refused, and its descriptor is left to the caller.
        let (third, thirdSide) = socketPair()
        let taken8 = forwarder.accept(guestFD: thirdSide, close: { Issue.record("not taken") })
        #expect(!taken8)
        close(third)
        close(thirdSide)

        // One ends; a new connection is taken.
        close(open[0].guest)
        close(open[0].host)
        #expect(waitUntil { forwarder.activeConnections == 1 })
        let (fourth, fourthSide) = socketPair()
        let taken9 = forwarder.accept(guestFD: fourthSide, close: { close(fourthSide) })
        #expect(taken9)
        let fourthHost = try #require(acceptOne(listener))
        close(fourth)
        close(fourthHost)
        close(open[1].guest)
        close(open[1].host)
        #expect(waitUntil { forwarder.activeConnections == 0 })
    }

    @Test("Stopping ends open connections and refuses new ones")
    func stopEndsConnections() throws {
        let dir = SocketDir()
        let path = dir.path + "/s"
        let listener = listenUnix(path)
        defer { close(listener) }
        let forwarder = try VsockUnixForwarder(forward: VsockUnixForward(port: 6000, path: path))
        let (guest, guestSide) = socketPair()
        defer { close(guest) }
        let taken10 = forwarder.accept(guestFD: guestSide, close: { close(guestSide) })
        #expect(taken10)
        let host = try #require(acceptOne(listener))
        defer { close(host) }
        #expect(forwarder.activeConnections == 1)

        forwarder.stop()
        #expect(waitUntil { forwarder.activeConnections == 0 })
        #expect(readToEOF(guest).isEmpty)
        #expect(readToEOF(host).isEmpty)

        let (late, lateSide) = socketPair()
        let taken11 = forwarder.accept(guestFD: lateSide, close: { Issue.record("not taken") })
        #expect(!taken11)
        close(late)
        close(lateSide)
    }

    @Test("A connection with no traffic for the idle timeout is closed")
    func idleTimeout() throws {
        let (a, aPeer) = socketPair()
        let (b, bPeer) = socketPair()
        defer {
            close(a); close(aPeer); close(b); close(bPeer)
        }
        let start = Date()
        VsockUnixForwarder.pump(a, b, idleTimeout: 0.3)
        let elapsed = Date().timeIntervalSince(start)
        #expect(elapsed >= 0.25 && elapsed < 3)
    }

    @Test("A guest that never ends its side after the host closes is dropped")
    func halfOpenExpires() throws {
        let dir = SocketDir()
        let path = dir.path + "/s"
        let listener = listenUnix(path)
        defer { close(listener) }
        let forwarder = try VsockUnixForwarder(
            forward: VsockUnixForward(port: 6000, path: path), halfCloseTimeout: 0.5)
        defer { forwarder.stop() }
        #expect(forwarder.idleTimeout == nil)
        let closes = Counter()
        let (guest, guestSide) = socketPair()
        defer { close(guest) }
        let taken = forwarder.accept(guestFD: guestSide, close: { closes.add(); close(guestSide) })
        #expect(taken)
        let host = try #require(acceptOne(listener))

        let start = ProcessInfo.processInfo.systemUptime
        close(host)
        // The guest is told, and keeps its own side open.
        #expect(readToEOF(guest).isEmpty)
        #expect(waitUntil { forwarder.activeConnections == 0 })
        let elapsed = ProcessInfo.processInfo.systemUptime - start
        #expect(elapsed >= 0.45 && elapsed < 4)
        #expect(closes.value == 1)
        // The forwarder's duplicate is closed too, not only `guestSide`.
        #expect(peerClosed(guest))
    }

    @Test("A host that never ends its side after the guest closes is dropped")
    func halfOpenHostExpires() throws {
        let dir = SocketDir()
        let path = dir.path + "/s"
        let listener = listenUnix(path)
        defer { close(listener) }
        let forwarder = try VsockUnixForwarder(
            forward: VsockUnixForward(port: 6000, path: path), halfCloseTimeout: 0.3)
        defer { forwarder.stop() }
        let (guest, guestSide) = socketPair()
        let taken = forwarder.accept(guestFD: guestSide, close: { close(guestSide) })
        #expect(taken)
        let host = try #require(acceptOne(listener))
        defer { close(host) }
        close(guest)
        #expect(readToEOF(host).isEmpty)
        #expect(waitUntil { forwarder.activeConnections == 0 })
        #expect(peerClosed(host))
    }

    @Test("Traffic after a half-close keeps the connection open")
    func halfCloseTimeoutRestartsOnTraffic() throws {
        let (guest, guestSide) = socketPair()
        let (host, hostSide) = socketPair()
        defer { close(guest); close(guestSide); close(host); close(hostSide) }
        let done = DispatchSemaphore(value: 0)
        let pumpThread = Thread {
            VsockUnixForwarder.pump(guestSide, hostSide, halfCloseTimeout: 1)
            done.signal()
        }
        pumpThread.start()
        shutdown(guest, SHUT_WR)
        #expect(readToEOF(host).isEmpty)
        // The answer takes longer than the timeout, with no gap that long.
        for _ in 0..<10 {
            usleep(200_000)
            writeAll(host, Data("x".utf8))
        }
        shutdown(host, SHUT_WR)
        #expect(done.wait(timeout: .now() + 5) == .success)
        shutdown(guestSide, SHUT_WR)
        #expect(readToEOF(guest) == Data(repeating: UInt8(ascii: "x"), count: 10))
    }

    @Test("An idle connection with both sides open outlives the half-close timeout")
    func fullDuplexIdleStaysOpen() throws {
        let dir = SocketDir()
        let path = dir.path + "/s"
        let listener = listenUnix(path)
        defer { close(listener) }
        let forwarder = try VsockUnixForwarder(
            forward: VsockUnixForward(port: 6000, path: path), halfCloseTimeout: 0.1)
        defer { forwarder.stop() }
        let closes = Counter()
        let (guest, guestSide) = socketPair()
        defer { close(guest) }
        let taken = forwarder.accept(guestFD: guestSide, close: { closes.add(); close(guestSide) })
        #expect(taken)
        let host = try #require(acceptOne(listener))
        defer { close(host) }

        usleep(1_000_000)
        #expect(forwarder.activeConnections == 1)
        #expect(closes.value == 0)
        var buf = [UInt8](repeating: 0, count: 4)
        writeAll(guest, Data("ping".utf8))
        #expect(readable(host) && read(host, &buf, 4) == 4 && buf == Array("ping".utf8))
        writeAll(host, Data("pong".utf8))
        #expect(readable(guest) && read(guest, &buf, 4) == 4 && buf == Array("pong".utf8))
    }

    @Test("A connection the host refuses at once is closed later, on the VM's queue")
    func closesOnQueue() throws {
        let dir = SocketDir()
        let key = DispatchSpecificKey<Bool>()
        let queue = DispatchQueue(label: "vsock-unix test")
        queue.setSpecific(key: key, value: true)
        let forwarder = try VsockUnixForwarder(
            forward: VsockUnixForward(port: 6000, path: dir.path + "/missing"), vmQueue: queue)
        defer { forwarder.stop() }
        let closes = Counter()
        let closesOnQueue = Counter()
        let (guest, guestSide) = socketPair()
        defer { close(guest) }

        // As the framework does, accept on the queue. The refusal comes
        // while the queue is still busy with the accept.
        queue.sync {
            let taken = forwarder.accept(guestFD: guestSide, sourcePort: 1025, close: {
                closes.add()
                if DispatchQueue.getSpecific(key: key) == true { closesOnQueue.add() }
                close(guestSide)
            })
            #expect(taken)
            usleep(300_000)
            #expect(closes.value == 0)
            #expect(forwarder.activeConnections == 1)
        }
        #expect(waitUntil { forwarder.activeConnections == 0 })
        #expect(closes.value == 1)
        #expect(closesOnQueue.value == 1)
        #expect(peerClosed(guest))
    }

    @Test("A descriptor that cannot be duplicated is refused and closed on the VM's queue")
    func duplicateFailure() throws {
        let dir = SocketDir()
        let queue = DispatchQueue(label: "vsock-unix test")
        let forwarder = try VsockUnixForwarder(
            forward: VsockUnixForward(port: 6000, path: dir.path + "/s"), vmQueue: queue)
        defer { forwarder.stop() }
        let closes = Counter()
        queue.sync {
            // Past the descriptor table, so never open.
            let taken = forwarder.accept(
                guestFD: Int32.max, sourcePort: 1025, close: { closes.add() })
            #expect(!taken)
            #expect(closes.value == 0)
        }
        #expect(waitUntil { closes.value == 1 })
        #expect(forwarder.activeConnections == 0)
    }

    @Test("A reused source port replaces the open connection, even at the limit")
    func reusedSourcePort() throws {
        let dir = SocketDir()
        let path = dir.path + "/s"
        let listener = listenUnix(path)
        defer { close(listener) }
        let queue = DispatchQueue(label: "vsock-unix test")
        let forwarder = try VsockUnixForwarder(
            forward: VsockUnixForward(port: 6000, path: path), maxConnections: 1, vmQueue: queue)
        defer { forwarder.stop() }
        let closes = Counter()

        let (oldGuest, oldSide) = socketPair()
        defer { close(oldGuest) }
        let takenOld = forwarder.accept(
            guestFD: oldSide, sourcePort: 1025, close: { closes.add(); close(oldSide) })
        #expect(takenOld)
        let oldHost = try #require(acceptOne(listener))
        defer { close(oldHost) }

        // Another source port is a connection of its own: over the limit.
        let (other, otherSide) = socketPair()
        let takenOther = forwarder.accept(
            guestFD: otherSide, sourcePort: 1026, close: { Issue.record("not taken") })
        #expect(!takenOther)
        close(other)
        close(otherSide)

        let (newGuest, newSide) = socketPair()
        defer { close(newGuest) }
        try queue.sync {
            let takenNew = forwarder.accept(
                guestFD: newSide, sourcePort: 1025, close: { closes.add(); close(newSide) })
            #expect(takenNew)
            // The old copy ends, but the new one waits for the queue to
            // close the old connection.
            #expect(readToEOF(oldHost).isEmpty)
            try #require(!readable(listener, seconds: 0.3))
            #expect(closes.value == 0)
        }
        let newHost = try #require(acceptOne(listener))
        defer { close(newHost) }
        #expect(closes.value == 1)
        #expect(peerClosed(oldGuest))
        #expect(peerClosed(oldHost))
        #expect(forwarder.activeConnections == 1)

        // The replacement carries bytes both ways and frees its slot.
        writeAll(newGuest, Data("ping".utf8))
        shutdown(newGuest, SHUT_WR)
        #expect(readToEOF(newHost) == Data("ping".utf8))
        writeAll(newHost, Data("pong".utf8))
        shutdown(newHost, SHUT_WR)
        #expect(readToEOF(newGuest) == Data("pong".utf8))
        #expect(waitUntil { forwarder.activeConnections == 0 })
        #expect(closes.value == 2)
    }

    @Test("Repeated source port reuse leaks no slots or descriptors")
    func reusedSourcePortLeaksNothing() throws {
        let dir = SocketDir()
        let path = dir.path + "/s"
        let listener = listenUnix(path)
        defer { close(listener) }
        let forwarder = try VsockUnixForwarder(
            forward: VsockUnixForward(port: 6000, path: path), maxConnections: 2)
        defer { forwarder.stop() }
        let closes = Counter()
        let rounds = 100
        let before = openDescriptors()
        for round in 0..<rounds {
            let (guest, guestSide) = socketPair()
            let taken = forwarder.accept(
                guestFD: guestSide, sourcePort: 1025, close: { closes.add(); close(guestSide) })
            #expect(taken)
            let host = try #require(acceptOne(listener))
            // The next round replaces this connection while it is open here.
            #expect(waitUntil { forwarder.activeConnections == 1 && closes.value == round })
            if round == rounds - 1 { forwarder.stop() }
            let ends = Thread {
                _ = readToEOF(host)
                close(host)
                close(guest)
            }
            ends.start()
        }
        #expect(waitUntil { forwarder.activeConnections == 0 })
        #expect(closes.value == rounds)
        // Other suites open descriptors too; one leaked a round would be 100.
        #expect(waitUntil { openDescriptors() - before < rounds / 2 })
    }
}
