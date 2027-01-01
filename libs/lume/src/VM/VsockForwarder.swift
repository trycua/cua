import Darwin
import Foundation

/// What `vsock.json` in a running VM's directory records: the host
/// loopback ports a run with `forwards` publishes, and whether the guest's
/// agent has answered on them yet. `get` and `list` (in any process) report
/// it, so a client knows to dial `127.0.0.1:<host>` instead of the VM's
/// address.
struct VsockSession: Codable, Equatable {
    /// Guest port (as a string, a JSON object key) to host loopback port.
    var forwards: [String: UInt16]
    /// The guest agent answered a ping: the forwards reach the guest.
    var agent: Bool
    /// The process that serves the forwards.
    var pid: Int32
}

/// Host loopback ports carried to a guest over its virtio socket device.
///
/// A macOS VM sits on Apple's shared VM network, where a host app's connect
/// to it is subject to macOS Local Network privacy and to a VPN's routes. A
/// vsock stream between this process (which owns the VM) and the guest
/// touches neither. For every forward this binds `127.0.0.1:0`; a
/// connection there opens a vsock stream to the guest agent
/// (`agentPort`), asks it to connect to the guest's own
/// `127.0.0.1:<guest port>` (`{"op":"forward","port":N}`, the protocol of
/// Cua's microVM init), and carries bytes both ways. A guest without the
/// agent answers nothing, so the connection closes at once and the client
/// keeps using the VM's address.
///
/// The guest is not trusted to answer or to keep reading: it has
/// `handshakeTimeout` to answer a request, a connection ends after
/// `idleTimeout` without a byte moving either way, and at most
/// `maxConnections` are open at a time (one thread each); more are closed
/// as they arrive.
final class VsockForwarder: @unchecked Sendable {
    /// The vsock port the guest agent listens on.
    static let agentPort: UInt32 = 1024

    static let defaultMaxConnections = 128
    static let defaultHandshakeTimeout: TimeInterval = 10
    /// Long enough for an idle shell or event stream.
    static let defaultIdleTimeout: TimeInterval = 60 * 60

    /// One vsock stream to the guest: its descriptor, and how to close it.
    struct Stream {
        let fd: Int32
        let close: @Sendable () -> Void
    }

    /// Opens a vsock stream to a guest port, or `nil`.
    typealias Connect = @Sendable (UInt32) -> Stream?

    /// Guest port to host loopback port.
    let forwards: [UInt16: UInt16]
    /// Each listener and the guest port it carries.
    private let listeners: [(fd: Int32, guest: UInt16)]
    private let connect: Connect
    private let maxConnections: Int
    private let handshakeTimeout: TimeInterval
    private let idleTimeout: TimeInterval
    private let lock = NSLock()
    private var active = 0
    private var stopped = false
    /// Becomes readable on `stop`, which wakes every connection's poll.
    private let stopPipe: (read: Int32, write: Int32)
    private var started = false

    /// Binds a loopback port for each of `guestPorts` (none is served yet).
    init(
        guestPorts: [UInt16],
        maxConnections: Int = defaultMaxConnections,
        handshakeTimeout: TimeInterval = defaultHandshakeTimeout,
        idleTimeout: TimeInterval = defaultIdleTimeout,
        connect: @escaping Connect
    ) throws {
        var pipeFDs: [Int32] = [-1, -1]
        guard pipe(&pipeFDs) == 0 else { throw VsockForwarderError.socket(errno) }
        for fd in pipeFDs { _ = fcntl(fd, F_SETFD, FD_CLOEXEC) }
        var forwards: [UInt16: UInt16] = [:]
        var listeners: [(fd: Int32, guest: UInt16)] = []
        do {
            for guest in Swift.Set(guestPorts) {
                let (fd, port) = try Self.listenLoopback()
                listeners.append((fd, guest))
                forwards[guest] = port
            }
        } catch {
            for l in listeners { Darwin.close(l.fd) }
            for fd in pipeFDs { Darwin.close(fd) }
            throw error
        }
        self.stopPipe = (pipeFDs[0], pipeFDs[1])
        self.maxConnections = max(1, maxConnections)
        self.handshakeTimeout = handshakeTimeout
        self.idleTimeout = idleTimeout
        self.forwards = forwards
        self.listeners = listeners
        self.connect = connect
    }

    deinit {
        // Never served: nothing else closes the listeners.
        if !started {
            for l in listeners { Darwin.close(l.fd) }
        }
        // Every connection holds the forwarder, so none is still polling.
        Darwin.close(stopPipe.read)
        Darwin.close(stopPipe.write)
    }

    /// The session record for `agent`.
    func session(agent: Bool) -> VsockSession {
        VsockSession(
            forwards: Dictionary(
                uniqueKeysWithValues: forwards.map { (String($0.key), $0.value) }),
            agent: agent,
            pid: getpid())
    }

    /// Serves the forwards, and calls `onAgent` once the guest agent first
    /// answers a ping (checked every `interval` until `stop`).
    func start(interval: TimeInterval = 0.25, onAgent: @escaping @Sendable () -> Void) {
        lock.lock()
        started = true
        lock.unlock()
        for (fd, guest) in listeners {
            Self.serve(fd, name: "vsock forward \(guest)", stopped: { [weak self] in
                self?.isStopped ?? true
            }) { [weak self] c in
                guard let self else {
                    Darwin.close(c)
                    return
                }
                self.accept(c, guest: guest)
            }
        }
        let t = Thread { [weak self] in
            while let self, !self.isStopped {
                if self.ping() {
                    onAgent()
                    return
                }
                Thread.sleep(forTimeInterval: interval)
            }
        }
        t.name = "vsock agent ping"
        t.start()
    }

    /// Stops serving: each listener closes within half a second (its own
    /// thread closes it, so no descriptor is closed under a blocked
    /// `accept`), and open connections end at once.
    func stop() {
        lock.lock()
        let first = !stopped
        stopped = true
        lock.unlock()
        if first {
            var b: UInt8 = 1
            _ = write(stopPipe.write, &b, 1)
        }
    }

    /// Connections open now.
    var activeConnections: Int {
        lock.lock()
        defer { lock.unlock() }
        return active
    }

    private var isStopped: Bool {
        lock.lock()
        defer { lock.unlock() }
        return stopped
    }

    /// Whether the guest agent answers `{"op":"ping"}`.
    func ping() -> Bool {
        guard let s = connect(Self.agentPort) else { return false }
        defer { s.close() }
        return request(s.fd, Data("{\"op\":\"ping\"}\n".utf8))
    }

    /// Whether the agent on `fd` answers `line` with ok within
    /// `handshakeTimeout`.
    private func request(_ fd: Int32, _ line: Data) -> Bool {
        let deadline = ProcessInfo.processInfo.systemUptime + handshakeTimeout
        // A request is far smaller than the room a writable socket has.
        guard Self.wait(fd, for: POLLOUT, deadline: deadline, stopFD: stopPipe.read),
            Self.writeAll(fd, line),
            let reply = Self.readLine(fd, limit: 4096, deadline: deadline, stopFD: stopPipe.read)
        else { return false }
        return Self.isOK(reply)
    }

    /// Serves the accepted connection `c` on a thread of its own, or closes
    /// it when `maxConnections` are open.
    private func accept(_ c: Int32, guest: UInt16) {
        lock.lock()
        let admitted = !stopped && active < maxConnections
        if admitted { active += 1 }
        lock.unlock()
        guard admitted else {
            Darwin.close(c)
            Logger.info(
                "Refusing a vsock forward connection: too many open connections",
                metadata: ["port": "\(guest)", "limit": "\(maxConnections)"])
            return
        }
        let worker = Thread { [self] in
            serveForward(c, guest: guest)
            lock.lock()
            active -= 1
            lock.unlock()
        }
        worker.name = "vsock forward \(guest) connection"
        worker.start()
    }

    /// One connection to a forwarded port: the agent connects to the
    /// guest's own port, then bytes flow both ways until both ends are done,
    /// the connection idles out or `stop`. Closes `c`.
    func serveForward(_ c: Int32, guest: UInt16) {
        var one: Int32 = 1
        setsockopt(c, IPPROTO_TCP, TCP_NODELAY, &one, 4)
        defer { Darwin.close(c) }
        guard let s = connect(Self.agentPort) else { return }
        defer { s.close() }
        guard request(s.fd, Self.forwardRequest(guest)) else { return }
        VsockUnixForwarder.pump(c, s.fd, stopFD: stopPipe.read, idleTimeout: idleTimeout)
    }

    // MARK: - Protocol

    static func forwardRequest(_ port: UInt16) -> Data {
        Data("{\"op\":\"forward\",\"port\":\(port)}\n".utf8)
    }

    static func isOK(_ reply: String) -> Bool {
        guard let data = reply.data(using: .utf8),
            let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return false }
        return object["ok"] as? Bool == true
    }

    // MARK: - Sockets

    /// A listening TCP socket on `127.0.0.1:0` and the port it got.
    static func listenLoopback() throws -> (Int32, UInt16) {
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else { throw VsockForwarderError.socket(errno) }
        var a = sockaddr_in()
        a.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        a.sin_family = sa_family_t(AF_INET)
        a.sin_port = 0
        a.sin_addr.s_addr = inet_addr("127.0.0.1")
        let bound = withUnsafePointer(to: &a) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard bound == 0, listen(fd, 128) == 0 else {
            let e = errno
            Darwin.close(fd)
            throw VsockForwarderError.socket(e)
        }
        var got = sockaddr_in()
        var len = socklen_t(MemoryLayout<sockaddr_in>.size)
        let named = withUnsafeMutablePointer(to: &got) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                getsockname(fd, $0, &len)
            }
        }
        guard named == 0 else {
            let e = errno
            Darwin.close(fd)
            throw VsockForwarderError.socket(e)
        }
        return (fd, UInt16(bigEndian: got.sin_port))
    }

    /// Accepts connections on `fd` until `stopped`, handing each to `handle`
    /// (which must not block), then closes `fd`.
    static func serve(
        _ fd: Int32, name: String, stopped: @escaping @Sendable () -> Bool,
        _ handle: @escaping @Sendable (Int32) -> Void
    ) {
        let t = Thread {
            defer { Darwin.close(fd) }
            while !stopped() {
                var p = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
                let ready = poll(&p, 1, 500)
                if ready < 0 && errno != EINTR { return }
                if ready <= 0 || stopped() { continue }
                let c = Darwin.accept(fd, nil, nil)
                if c < 0 {
                    if errno == EINTR || errno == ECONNABORTED || errno == EAGAIN { continue }
                    if [EMFILE, ENFILE, ENOBUFS, ENOMEM].contains(errno) {
                        // Out of descriptors for now, not for good.
                        Thread.sleep(forTimeInterval: 0.1)
                        continue
                    }
                    return
                }
                var one: Int32 = 1
                setsockopt(c, SOL_SOCKET, SO_NOSIGPIPE, &one, 4)
                handle(c)
            }
        }
        t.name = name
        t.start()
    }

    /// Whether `fd` becomes ready for `events` before `deadline` (system
    /// uptime; `nil` waits on) and before `stopFD` becomes readable.
    private static func wait(
        _ fd: Int32, for events: Int32, deadline: TimeInterval?, stopFD: Int32?
    ) -> Bool {
        while true {
            var timeout: Int32 = -1
            if let deadline {
                let left = deadline - ProcessInfo.processInfo.systemUptime
                if left <= 0 { return false }
                timeout = Int32(min(left * 1000, Double(Int32.max)).rounded(.up))
            }
            var fds = [
                pollfd(fd: fd, events: Int16(events), revents: 0),
                pollfd(fd: stopFD ?? -1, events: Int16(POLLIN), revents: 0),
            ]
            let ready = poll(&fds, 2, timeout)
            if ready < 0 && errno != EINTR { return false }
            if ready <= 0 { continue }
            if fds[1].revents != 0 { return false }
            return fds[0].revents & Int16(POLLNVAL) == 0
        }
    }

    /// One `\n`-terminated line (without it), byte by byte so nothing past
    /// it is consumed; `nil` on EOF, error, past `limit` or `deadline`, or
    /// once `stopFD` is readable.
    static func readLine(
        _ fd: Int32, limit: Int, deadline: TimeInterval? = nil, stopFD: Int32? = nil
    ) -> String? {
        var bytes: [UInt8] = []
        var b: UInt8 = 0
        while bytes.count < limit {
            guard wait(fd, for: POLLIN, deadline: deadline, stopFD: stopFD) else { return nil }
            let n = read(fd, &b, 1)
            if n < 0 && errno == EINTR { continue }
            if n <= 0 { return nil }
            if b == 0x0A { return String(decoding: bytes, as: UTF8.self) }
            bytes.append(b)
        }
        return nil
    }

    /// Writes all of `data` to the socket `fd`; `false` once the peer is gone.
    /// Every send passes MSG_NOSIGNAL: SO_NOSIGPIPE cannot be set on a socket
    /// whose peer has already closed, and a SIGPIPE ends this process and
    /// every VM it runs.
    @discardableResult
    static func writeAll(_ fd: Int32, _ data: Data) -> Bool {
        data.withUnsafeBytes { (buf: UnsafeRawBufferPointer) -> Bool in
            guard var p = buf.baseAddress else { return true }
            var left = buf.count
            while left > 0 {
                let n = send(fd, p, left, MSG_NOSIGNAL)
                if n < 0 && errno == EINTR { continue }
                if n <= 0 { return false }
                p += n
                left -= n
            }
            return true
        }
    }
}

enum VsockForwarderError: Error, CustomStringConvertible {
    case socket(Int32)

    var description: String {
        switch self {
        case .socket(let e): return "loopback listener: \(String(cString: strerror(e)))"
        }
    }
}
