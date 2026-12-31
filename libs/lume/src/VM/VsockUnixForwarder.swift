import Darwin
import Foundation
import Virtualization

/// One `lume run --vsock-unix PORT=PATH` mapping: a guest connection to the
/// host (CID 2) on vsock `port` is carried to the host Unix stream socket at
/// `path`.
struct VsockUnixForward: Equatable, Sendable {
    let port: UInt32
    let path: String

    /// Vsock ports a mapping may use.
    static let validPorts: ClosedRange<UInt32> = 1...65535

    /// The longest path `sockaddr_un.sun_path` holds on Darwin, in bytes,
    /// leaving room for its terminating NUL.
    static let maxPathBytes = MemoryLayout.size(ofValue: sockaddr_un().sun_path) - 1

    init(port: UInt32, path: String) throws {
        guard Self.validPorts.contains(port) else {
            throw VsockUnixForwardError.invalidPort("\(port)")
        }
        try Self.validatePath(path)
        self.port = port
        self.path = path
    }

    /// Parses `PORT=PATH`.
    init(argument: String) throws {
        guard let equals = argument.firstIndex(of: "=") else {
            throw VsockUnixForwardError.malformed(argument)
        }
        let portText = String(argument[..<equals])
        let path = String(argument[argument.index(after: equals)...])
        // Digits only: no sign, whitespace or hex, and no overflow.
        guard !portText.isEmpty, portText.utf8.allSatisfy({ $0 >= 0x30 && $0 <= 0x39 }),
            let port = UInt32(portText)
        else {
            throw VsockUnixForwardError.invalidPort(portText)
        }
        try self.init(port: port, path: path)
    }

    static func validatePath(_ path: String) throws {
        guard !path.isEmpty else { throw VsockUnixForwardError.invalidPath(path, "it is empty") }
        guard !path.utf8.contains(0) else {
            throw VsockUnixForwardError.invalidPath(path, "it contains a NUL byte")
        }
        guard path.hasPrefix("/") else {
            throw VsockUnixForwardError.invalidPath(path, "it is not absolute")
        }
        guard path.utf8.count <= maxPathBytes else {
            throw VsockUnixForwardError.invalidPath(
                path, "it is longer than \(maxPathBytes) bytes, the Unix socket path limit")
        }
        guard !path.split(separator: "/").contains("..") else {
            throw VsockUnixForwardError.invalidPath(path, "it contains a '..' component")
        }
    }

    /// Rejects two mappings on one port, and a mapping on the guest time
    /// service's port.
    static func validate(_ forwards: [VsockUnixForward], guestTimePort: UInt32? = nil) throws {
        var seen = Swift.Set<UInt32>()
        for forward in forwards {
            guard seen.insert(forward.port).inserted else {
                throw VsockUnixForwardError.duplicatePort(forward.port)
            }
            if forward.port == guestTimePort {
                throw VsockUnixForwardError.portInUse(forward.port)
            }
        }
    }
}

enum VsockUnixForwardError: Error, Equatable, CustomStringConvertible {
    case malformed(String)
    case invalidPort(String)
    case invalidPath(String, String)
    case duplicatePort(UInt32)
    case portInUse(UInt32)

    var description: String {
        switch self {
        case .malformed(let argument):
            return "Invalid --vsock-unix '\(argument)'. Expected PORT=PATH, e.g. 5000=/tmp/app.sock."
        case .invalidPort(let port):
            return
                "Invalid --vsock-unix port '\(port)'. Expected \(VsockUnixForward.validPorts.lowerBound) to \(VsockUnixForward.validPorts.upperBound)."
        case .invalidPath(let path, let reason):
            return "Invalid --vsock-unix path '\(path)': \(reason)."
        case .duplicatePort(let port):
            return "--vsock-unix port \(port) is mapped more than once."
        case .portInUse(let port):
            return "--vsock-unix port \(port) is already used by --time-vsock."
        }
    }
}

/// Carries guest vsock connections on one port to a host Unix stream
/// socket (`lume run --vsock-unix PORT=PATH`), like the vsock port forwards
/// of other VM managers.
///
/// Each guest connection opens a new connection to `path`, so a host
/// service that restarts and binds `path` again is reached by the next
/// guest connection without restarting the VM. The path must name a socket
/// itself: a symbolic link, a missing path or a refused connection closes
/// the guest's connection at once. At most `maxConnections` connections
/// are open at a time; the framework refuses the guest's connect beyond
/// that. Each connection copies bytes both ways on one thread, passing an
/// end-of-stream on as a half-close (`shutdown(SHUT_WR)`), and closes both
/// ends when both directions have ended, on an error, after `idleTimeout`
/// with no traffic (when set), after `halfCloseTimeout` with no traffic once
/// one direction has ended (when set), or on `stop`.
///
/// A guest that reboots in place never ends its old connections, and its
/// ephemeral vsock ports start over, so a new connection can carry the source
/// port of one still open here. The new one replaces the old: the old copy is
/// woken and closed, and the new one starts only after that. The guest's
/// connection is always closed asynchronously on `vmQueue`; the copying uses
/// a duplicate of its descriptor.
final class VsockUnixForwarder: NSObject, VZVirtioSocketListenerDelegate, @unchecked Sendable {
    static let defaultMaxConnections = 8
    static let defaultHalfCloseTimeout: TimeInterval = 5

    let forward: VsockUnixForward
    let maxConnections: Int
    let idleTimeout: TimeInterval?
    let halfCloseTimeout: TimeInterval?

    /// The serial queue every guest connection is closed on.
    private let vmQueue: DispatchQueue
    private let lock = NSLock()
    /// Connections whose guest end is not closed yet, replaced ones included.
    private var active = 0
    /// How many of `active` a newer connection has replaced.
    private var replaced = 0
    /// The newest connection from each guest source port.
    private var bySourcePort: [UInt32: GuestConnection] = [:]
    private var stopped = false
    /// Becomes readable on `stop`, which wakes every connection's poll.
    private let stopPipe: (read: Int32, write: Int32)

    /// `vmQueue` is the VM's serial queue. Without one, connections are
    /// closed on a serial queue of the forwarder's own.
    init(
        forward: VsockUnixForward, maxConnections: Int = defaultMaxConnections,
        idleTimeout: TimeInterval? = nil,
        halfCloseTimeout: TimeInterval? = defaultHalfCloseTimeout,
        vmQueue: DispatchQueue? = nil
    ) throws {
        self.stopPipe = try Self.wakePipe()
        self.forward = forward
        self.maxConnections = max(1, maxConnections)
        self.idleTimeout = idleTimeout
        self.halfCloseTimeout = halfCloseTimeout
        self.vmQueue = vmQueue ?? DispatchQueue(label: "ai.cua.lume.vsock-unix.close")
    }

    /// A close-on-exec, non-blocking pipe whose read end wakes a poll.
    private static func wakePipe() throws -> (read: Int32, write: Int32) {
        var fds: [Int32] = [-1, -1]
        guard pipe(&fds) == 0 else { throw VsockForwarderError.socket(errno) }
        for fd in fds {
            _ = fcntl(fd, F_SETFD, FD_CLOEXEC)
            let flags = fcntl(fd, F_GETFL)
            if flags >= 0 { _ = fcntl(fd, F_SETFL, flags | O_NONBLOCK) }
        }
        return (fds[0], fds[1])
    }

    private static func wake(_ writeEnd: Int32) {
        var b: UInt8 = 1
        _ = Darwin.write(writeEnd, &b, 1)
    }

    /// One accepted guest connection, from `accept` until its guest end is
    /// closed on `vmQueue`.
    private final class GuestConnection: @unchecked Sendable {
        let sourcePort: UInt32?
        /// This connection's own duplicate of the guest descriptor.
        let guestFD: Int32
        /// Becomes readable when a newer connection replaces this one.
        let wakePipe: (read: Int32, write: Int32)
        /// Signalled once the guest end is closed.
        let closed = DispatchSemaphore(value: 0)
        /// Guarded by the forwarder's lock.
        var isReplaced = false
        /// Used on `vmQueue` only.
        private var close: (@Sendable () -> Void)?

        init(guestFD: Int32, sourcePort: UInt32?, close: @escaping @Sendable () -> Void) throws {
            let own = fcntl(guestFD, F_DUPFD_CLOEXEC, 0)
            guard own >= 0 else { throw VsockForwarderError.socket(errno) }
            do {
                self.wakePipe = try VsockUnixForwarder.wakePipe()
            } catch {
                Darwin.close(own)
                throw error
            }
            self.guestFD = own
            self.sourcePort = sourcePort
            self.close = close
        }

        /// Closes the guest end, the first time only. Letting go of `close`
        /// here also releases what it holds on `vmQueue`.
        func closeGuest() {
            guard let close else { return }
            self.close = nil
            Darwin.close(guestFD)
            close()
        }
    }

    deinit {
        // Every connection holds the forwarder, so none is still running.
        Darwin.close(stopPipe.read)
        Darwin.close(stopPipe.write)
    }

    /// Connections open now, until their guest end is closed.
    var activeConnections: Int {
        lock.lock()
        defer { lock.unlock() }
        return active
    }

    /// Ends every open connection and refuses new ones.
    func stop() {
        lock.lock()
        let first = !stopped
        stopped = true
        lock.unlock()
        if first { Self.wake(stopPipe.write) }
    }

    func listener(
        _ listener: VZVirtioSocketListener,
        shouldAcceptNewConnection connection: VZVirtioSocketConnection,
        from socketDevice: VZVirtioSocketDevice
    ) -> Bool {
        let box = VsockConnectionBox(connection)
        return accept(
            guestFD: connection.fileDescriptor, sourcePort: connection.sourcePort,
            close: { box.connection.close() })
    }

    /// Takes one guest connection (`guestFD`, closed by `close`), or
    /// returns `false` without touching it when stopped or full. When its
    /// descriptor cannot be duplicated, returns `false` and closes it.
    /// `close` runs once, on `vmQueue`, never before this returns when called
    /// there. Never blocks: the host connect and the copying run on a thread
    /// of their own.
    ///
    /// An open connection from the same `sourcePort` is replaced, and does
    /// not count toward `maxConnections`.
    func accept(
        guestFD: Int32, sourcePort: UInt32? = nil, close: @escaping @Sendable () -> Void
    ) -> Bool {
        guard guestFD >= 0 else {
            Logger.info(
                "Refusing a vsock-unix connection: the guest descriptor is invalid",
                metadata: ["port": "\(forward.port)"])
            return false
        }
        lock.lock()
        let previous = sourcePort.flatMap { bySourcePort[$0] }
        // Replaced connections end promptly, but each holds a thread until
        // then, so `active` has a bound of its own.
        guard !stopped, active < 2 * maxConnections,
            previous != nil || active - replaced < maxConnections
        else {
            let wasStopped = stopped
            lock.unlock()
            Logger.info(
                wasStopped
                    ? "Refusing a vsock-unix connection: the forward is stopped"
                    : "Refusing a vsock-unix connection: too many open connections",
                metadata: ["port": "\(forward.port)", "limit": "\(maxConnections)"])
            return false
        }
        let connection: GuestConnection
        do {
            connection = try GuestConnection(guestFD: guestFD, sourcePort: sourcePort, close: close)
        } catch {
            lock.unlock()
            Logger.info(
                "Refusing a vsock-unix connection: no descriptor for it",
                metadata: ["port": "\(forward.port)", "error": "\(error)"])
            vmQueue.async { close() }
            return false
        }
        active += 1
        if let previous {
            previous.isReplaced = true
            replaced += 1
            // Under the lock: `remove` closes the pipe.
            Self.wake(previous.wakePipe.write)
        }
        if let sourcePort { bySourcePort[sourcePort] = connection }
        lock.unlock()
        if previous != nil {
            Logger.info(
                "Replacing a vsock-unix connection: the guest reused its source port",
                metadata: ["port": "\(forward.port)", "sourcePort": "\(sourcePort ?? 0)"])
        }

        let t = Thread { [self] in
            // One connection per source port at a time.
            previous?.closed.wait()
            serve(connection)
            vmQueue.async { [self] in
                connection.closeGuest()
                remove(connection)
                connection.closed.signal()
            }
        }
        t.name = "vsock-unix \(forward.port)"
        t.start()
        return true
    }

    /// Connects to the host socket and copies until the connection ends.
    private func serve(_ connection: GuestConnection) {
        // `stop` or a replacement may have come since `accept`; skip the
        // host connect then.
        lock.lock()
        let ended = stopped || connection.isReplaced
        lock.unlock()
        if ended { return }
        let host: Int32
        switch Self.connectUnix(path: forward.path) {
        case .success(let fd):
            host = fd
        case .failure(let error):
            Logger.info(
                "Closing a vsock-unix connection: the host socket is unavailable",
                metadata: [
                    "port": "\(forward.port)", "path": forward.path,
                    "error": error.description,
                ])
            return
        }
        defer { Darwin.close(host) }
        Self.pump(
            connection.guestFD, host, stopFD: stopPipe.read, cancelFD: connection.wakePipe.read,
            idleTimeout: idleTimeout, halfCloseTimeout: halfCloseTimeout)
    }

    /// Frees the slot of a connection whose guest end is closed.
    private func remove(_ connection: GuestConnection) {
        lock.lock()
        defer { lock.unlock() }
        active -= 1
        if connection.isReplaced {
            replaced -= 1
        } else if let sourcePort = connection.sourcePort {
            bySourcePort[sourcePort] = nil
        }
        Darwin.close(connection.wakePipe.read)
        Darwin.close(connection.wakePipe.write)
    }

    // MARK: - Host socket

    enum ConnectError: Error, Equatable, CustomStringConvertible {
        case missing(Int32)
        case notSocket
        case refused(Int32)

        var description: String {
            switch self {
            case .missing(let e): return "lstat: \(String(cString: strerror(e)))"
            case .notSocket: return "the path is not a socket (symbolic links are not followed)"
            case .refused(let e): return "connect: \(String(cString: strerror(e)))"
            }
        }
    }

    /// A connected Unix stream socket to `path` (close-on-exec, no SIGPIPE;
    /// `pump` makes it non-blocking). The path itself must be a socket: a
    /// symbolic link, even to a socket, is refused.
    ///
    /// `path` should live in a directory only the host user can write to:
    /// whoever can replace the socket there decides what the guest reaches.
    static func connectUnix(path: String) -> Result<Int32, ConnectError> {
        var st = stat()
        guard lstat(path, &st) == 0 else { return .failure(.missing(errno)) }
        guard (st.st_mode & S_IFMT) == S_IFSOCK else { return .failure(.notSocket) }

        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return .failure(.refused(errno)) }
        _ = fcntl(fd, F_SETFD, FD_CLOEXEC)
        var one: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))

        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8)
        guard bytes.count <= VsockUnixForward.maxPathBytes else {
            Darwin.close(fd)
            return .failure(.refused(ENAMETOOLONG))
        }
        withUnsafeMutableBytes(of: &address.sun_path) { raw in
            raw.copyBytes(from: bytes)
            raw[bytes.count] = 0
        }
        let length = socklen_t(MemoryLayout.offset(of: \sockaddr_un.sun_path)! + bytes.count + 1)
        address.sun_len = UInt8(length)
        // A blocking connect on a Unix socket returns at once: connected,
        // or refused when nothing listens or the backlog is full.
        var result: Int32
        repeat {
            result = withUnsafePointer(to: &address) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    Darwin.connect(fd, $0, length)
                }
            }
        } while result != 0 && errno == EINTR
        guard result == 0 else {
            let e = errno
            Darwin.close(fd)
            return .failure(.refused(e))
        }
        return .success(fd)
    }

    // MARK: - Copying

    /// Copies `a` to `b` and `b` to `a` on the calling thread until both
    /// directions have ended (each end-of-stream passed on as a
    /// half-close), either side fails, `stopFD` or `cancelFD` becomes
    /// readable, no byte moves for `idleTimeout`, or, once one direction has
    /// ended, no byte moves for `halfCloseTimeout`. Does not close `a` or `b`.
    ///
    /// Both descriptors are made non-blocking. A descriptor is polled only
    /// for what this side still wants from it (input while its buffer is
    /// empty, output while bytes wait for it), and is left out of the poll
    /// otherwise, so a hang-up nobody asked about (Darwin reports POLLHUP
    /// whatever the requested events) cannot spin the loop.
    static func pump(
        _ a: Int32, _ b: Int32, stopFD: Int32? = nil, cancelFD: Int32? = nil,
        idleTimeout: TimeInterval? = nil, halfCloseTimeout: TimeInterval? = nil,
        bufferSize: Int = 64 * 1024
    ) {
        for fd in [a, b] {
            let flags = fcntl(fd, F_GETFL)
            guard flags >= 0, fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0 else { return }
            var one: Int32 = 1
            setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))
        }

        /// One direction: bytes read from `from`, waiting to be written to `to`.
        struct Direction {
            let from: Int32
            let to: Int32
            var buffer: [UInt8]
            var start = 0
            var end = 0
            var eof = false
            var done = false
            var pending: Bool { end > start }
        }
        var directions = [
            Direction(from: a, to: b, buffer: [UInt8](repeating: 0, count: bufferSize)),
            Direction(from: b, to: a, buffer: [UInt8](repeating: 0, count: bufferSize)),
        ]
        // Monotonic: a wall-clock change must not end or extend a connection.
        // A byte moved, or a direction ended.
        var lastActivity = ProcessInfo.processInfo.systemUptime

        while !(directions[0].done && directions[1].done) {
            // Interest per descriptor.
            var interest: [Int32: Int16] = [a: 0, b: 0]
            for d in directions where !d.done {
                if d.pending {
                    interest[d.to]! |= Int16(POLLOUT)
                } else if !d.eof {
                    interest[d.from]! |= Int16(POLLIN)
                }
            }
            var fds = [
                pollfd(fd: interest[a]! != 0 ? a : -1, events: interest[a]!, revents: 0),
                pollfd(fd: interest[b]! != 0 ? b : -1, events: interest[b]!, revents: 0),
                pollfd(fd: stopFD ?? -1, events: Int16(POLLIN), revents: 0),
                pollfd(fd: cancelFD ?? -1, events: Int16(POLLIN), revents: 0),
            ]

            let halfClosed = directions[0].done || directions[1].done
            let limit = [idleTimeout, halfClosed ? halfCloseTimeout : nil].compactMap { $0 }.min()
            var timeout: Int32 = -1
            if let limit {
                let left = limit - (ProcessInfo.processInfo.systemUptime - lastActivity)
                if left <= 0 { return }
                timeout = Int32(min(left * 1000, Double(Int32.max)).rounded(.up))
            }
            let ready = poll(&fds, nfds_t(fds.count), timeout)
            if ready < 0 {
                if errno == EINTR { continue }
                return
            }
            if fds[2].revents != 0 || fds[3].revents != 0 { return }
            if ready == 0 { continue }  // The time check above ends it.

            func revents(_ fd: Int32) -> Int16 { fd == a ? fds[0].revents : fds[1].revents }
            // POLLNVAL means a descriptor this loop does not own was closed.
            if (fds[0].revents | fds[1].revents) & Int16(POLLNVAL) != 0 { return }

            for i in directions.indices where !directions[i].done {
                var d = directions[i]
                let outEvents = revents(d.to)
                let inEvents = revents(d.from)
                if d.pending {
                    guard outEvents & Int16(POLLOUT | POLLHUP | POLLERR) != 0 else { continue }
                    // POLLHUP or POLLERR without POLLOUT: the write side is
                    // gone; the send below reports it.
                    let n = d.buffer.withUnsafeBytes {
                        send(d.to, $0.baseAddress! + d.start, d.end - d.start, MSG_NOSIGNAL)
                    }
                    if n < 0 {
                        if errno == EINTR || errno == EAGAIN { continue }
                        return
                    }
                    if n == 0 { return }
                    d.start += n
                    lastActivity = ProcessInfo.processInfo.systemUptime
                    if !d.pending { d.start = 0; d.end = 0 }
                } else if !d.eof {
                    guard inEvents & Int16(POLLIN | POLLHUP | POLLERR) != 0 else { continue }
                    let n = d.buffer.withUnsafeMutableBytes {
                        recv(d.from, $0.baseAddress!, $0.count, 0)
                    }
                    if n < 0 {
                        if errno == EINTR || errno == EAGAIN { continue }
                        return
                    }
                    if n == 0 {
                        d.eof = true
                    } else {
                        d.start = 0
                        d.end = n
                        lastActivity = ProcessInfo.processInfo.systemUptime
                    }
                }
                if d.eof && !d.pending && !d.done {
                    // Pass the end of stream on; the peer may still send the
                    // other way.
                    shutdown(d.to, SHUT_WR)
                    d.done = true
                    lastActivity = ProcessInfo.processInfo.systemUptime
                }
                directions[i] = d
            }
        }
    }
}
