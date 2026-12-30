import Darwin
import Foundation
import Testing

@testable import lume

@Suite("Gateway sockets of VMs that share a folder")
struct GatewayNetworkTests {
    /// A short directory: a Unix socket path holds 103 bytes.
    private func withDirectory(_ body: (String) throws -> Void) throws {
        let directory = "/tmp/lume-gw-\(UUID().uuidString.prefix(8))"
        try FileManager.default.createDirectory(
            atPath: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(atPath: directory) }
        try body(directory)
    }

    private func datagramSocket() throws -> Int32 {
        let fd = socket(AF_UNIX, SOCK_DGRAM, 0)
        try #require(fd >= 0)
        return fd
    }

    private func gatewaySocket(_ path: String) throws -> Int32 {
        let fd = try datagramSocket()
        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        withUnsafeMutableBytes(of: &address.sun_path) { $0.copyBytes(from: Array(path.utf8)) }
        let bound = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        try #require(bound == 0)
        var timeout = timeval(tv_sec: 5, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))
        return fd
    }

    /// The next datagram on `fd`, and the address of its sender.
    private func receive(_ fd: Int32) -> (data: String, sender: sockaddr_un) {
        var buffer = [UInt8](repeating: 0, count: 64)
        var sender = sockaddr_un()
        var length = socklen_t(MemoryLayout<sockaddr_un>.size)
        let n = withUnsafeMutablePointer(to: &sender) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                recvfrom(fd, &buffer, buffer.count, 0, $0, &length)
            }
        }
        return (String(decoding: buffer.prefix(max(0, n)), as: UTF8.self), sender)
    }

    @Test("Two VMs of one process each get what the gateway sends them")
    func twoAttachments() throws {
        try withDirectory { directory in
            let gateway = try gatewaySocket(directory + "/net.sock")
            defer { close(gateway) }
            let first = try GatewayNetwork.attachment(socket: directory + "/net.sock")
            let firstPeer = receive(gateway)
            let second = try GatewayNetwork.attachment(socket: directory + "/net.sock")
            let secondPeer = receive(gateway)
            #expect(firstPeer.data == "VFKT" && secondPeer.data == "VFKT")

            for (index, text) in ["one", "two"].enumerated() {
                let peer = (index == 0 ? firstPeer : secondPeer).sender
                let sent = withUnsafePointer(to: peer) {
                    $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                        sendto(gateway, text, 3, 0, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
                    }
                }
                #expect(sent == 3)
                let fd = (index == 0 ? first : second).fileHandle.fileDescriptor
                var buffer = [UInt8](repeating: 0, count: 8)
                #expect(recv(fd, &buffer, buffer.count, MSG_DONTWAIT) == 3)
                #expect(String(decoding: buffer.prefix(3), as: UTF8.self) == text)
            }
        }
    }

    @Test("A name is taken over once its socket is closed")
    func staleNames() throws {
        try withDirectory { directory in
            let (first, second) = (try datagramSocket(), try datagramSocket())
            defer { close(second) }
            let firstPath = "\(directory)/lume-\(getpid()).sock"
            #expect(try GatewayNetwork.bindLocalSocket(first, directory: directory) == firstPath)
            #expect(
                try GatewayNetwork.bindLocalSocket(second, directory: directory)
                    == "\(directory)/lume-\(getpid())-1.sock")
            close(first)

            // A subprocess that another test is starting has a copy of the
            // closed socket for a moment, so the name may not be free at once.
            var path = ""
            let deadline = Date().addingTimeInterval(5)
            repeat {
                let next = try datagramSocket()
                path = try GatewayNetwork.bindLocalSocket(next, directory: directory)
                close(next)
            } while path != firstPath && Date() < deadline
            #expect(path == firstPath)
        }
    }

    @Test("VMs that start at the same time get different names")
    func concurrentBinds() throws {
        try withDirectory { directory in
            let sockets = try (0..<16).map { _ in try datagramSocket() }
            defer { sockets.forEach { close($0) } }
            let lock = NSLock()
            nonisolated(unsafe) var paths = Swift.Set<String>()
            DispatchQueue.concurrentPerform(iterations: sockets.count) { index in
                let path = try? GatewayNetwork.bindLocalSocket(sockets[index], directory: directory)
                lock.lock()
                if let path { paths.insert(path) }
                lock.unlock()
            }
            #expect(paths.count == sockets.count)
        }
    }

    @Test("A gateway that hangs up on a lease query is no address, not a SIGPIPE")
    func leaseQueryHangUp() throws {
        try withDirectory { directory in
            let path = directory + "/ctl.sock"
            let listener = socket(AF_UNIX, SOCK_STREAM, 0)
            try #require(listener >= 0)
            var address = sockaddr_un()
            address.sun_family = sa_family_t(AF_UNIX)
            withUnsafeMutableBytes(of: &address.sun_path) { $0.copyBytes(from: Array(path.utf8)) }
            let bound = withUnsafePointer(to: &address) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    bind(listener, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
                }
            }
            try #require(bound == 0 && listen(listener, 16) == 0)
            let queries = 500
            let done = DispatchSemaphore(value: 0)
            Thread {
                for _ in 0..<queries {
                    let connection = accept(listener, nil, nil)
                    if connection < 0 { break }
                    close(connection)
                }
                done.signal()
            }.start()
            for _ in 0..<queries {
                #expect(GatewayNetwork.leasedAddress(control: path, mac: "02:00:00:00:00:01") == nil)
            }
            done.wait()
            close(listener)
        }
    }

    @Test("A path beyond the Unix socket limit is an error, not a truncated name")
    func longPath() throws {
        let fd = try datagramSocket()
        defer { close(fd) }
        let directory = "/tmp/" + String(repeating: "x", count: 100)
        #expect(throws: GatewayNetwork.Failure.self) {
            try GatewayNetwork.bindLocalSocket(fd, directory: directory)
        }
    }
}
