import ArgumentParser
import Darwin
import Foundation
import NIOConcurrencyHelpers
import Network
import ObjectiveC

/// Which host addresses the VNC server accepts connections on.
enum VNCListen: String, CaseIterable, Codable, ExpressibleByArgument, Sendable {
    /// `127.0.0.1` only.
    case loopback
    /// Every host interface: the guest, the LAN and any VPN can connect.
    case all
}

enum VNCListenerBindingError: Error, LocalizedError {
    case unsupportedSystem
    case notLoopback(port: UInt16, addresses: [String])

    var errorDescription: String? {
        switch self {
        case .unsupportedSystem:
            return "This macOS version does not let Lume keep the VNC server on loopback. "
                + "Run with '--vnc disabled', or accept connections from the network with '--vnc-listen all'."
        case .notLoopback(let port, let addresses):
            let found = addresses.isEmpty ? "no listening socket" : addresses.joined(separator: ", ")
            return "The VNC server on port \(port) is not limited to loopback (\(found)); it was stopped."
        }
    }
}

/// Keeps the `_VZVNCServer` listener on loopback.
///
/// `_VZVNCServer` takes a port but no address, and binds the wildcard address
/// through Network.framework. Network.framework creates the listening socket
/// from the listener's `nw_parameters_t`, so the binding sets the required
/// local endpoint there, before the socket is bound. `requireLoopback` then
/// checks the sockets this process really listens on, so a macOS version that
/// creates them another way stops the server instead of exposing it.
@MainActor
enum VNCListenerBinding {
    /// Read on the framework's own queue while a listener is created.
    nonisolated private static let current = NIOLockedValueBox(VNCListen.loopback)
    private static let installed: Bool = install()
    private static var startInProgress = false

    /// Runs `start`, which must return only once the server listens, with the
    /// listeners it creates bound to `listen`. Starts are serialized: the
    /// binding applies to the whole process.
    static func withBinding<T>(
        _ listen: VNCListen, start: @MainActor () async throws -> T
    ) async throws -> T {
        guard installed || listen == .all else { throw VNCListenerBindingError.unsupportedSystem }
        while startInProgress {
            try await Task.sleep(nanoseconds: 10_000_000)
        }
        startInProgress = true
        current.withLockedValue { $0 = listen }
        defer {
            current.withLockedValue { $0 = .loopback }
            startInProgress = false
        }
        return try await start()
    }

    /// Throws unless every socket this process listens on at `port` is bound
    /// to loopback, and there is at least one.
    nonisolated static func requireLoopback(port: UInt16) throws {
        let sockets = listeningSockets().filter { $0.port == port }
        guard !sockets.isEmpty, sockets.allSatisfy(\.isLoopback) else {
            throw VNCListenerBindingError.notLoopback(port: port, addresses: sockets.map(\.address))
        }
    }

    // MARK: - Listener parameters

    private typealias Initializer = @convention(c) (
        UnsafeMutableRawPointer, Selector, UnsafeMutableRawPointer, UnsafeMutableRawPointer?
    ) -> UnsafeMutableRawPointer?
    private typealias InitializerBlock = @convention(block) (
        UnsafeMutableRawPointer, UnsafeMutableRawPointer, UnsafeMutableRawPointer?
    ) -> UnsafeMutableRawPointer?

    nonisolated private static func install() -> Bool {
        let selector = NSSelectorFromString("initWithParameters:delegate:")
        guard let listenerClass = NSClassFromString("nw_listener_inbox_socket"),
            let method = class_getInstanceMethod(listenerClass, selector),
            let encoding = method_getTypeEncoding(method),
            String(cString: encoding).filter({ !$0.isNumber }) == "@@:@@"
        else { return false }

        // Raw pointers keep ARC out of the call: the initializer consumes and
        // returns `self` exactly as the original does.
        let original = unsafeBitCast(method_getImplementation(method), to: Initializer.self)
        let block: InitializerBlock = { object, parameters, delegate in
            guard current.withLockedValue({ $0 }) == .loopback else {
                return original(object, selector, parameters, delegate)
            }
            let requested = unsafeBitCast(
                Unmanaged<AnyObject>.fromOpaque(parameters).takeUnretainedValue(),
                to: nw_parameters_t.self)
            let limited = loopbackParameters(from: requested)
            return withExtendedLifetime(limited) {
                original(
                    object, selector,
                    Unmanaged.passUnretained(limited as AnyObject).toOpaque(), delegate)
            }
        }
        method_setImplementation(method, imp_implementationWithBlock(block))
        return true
    }

    nonisolated private static func loopbackParameters(from parameters: nw_parameters_t)
        -> nw_parameters_t
    {
        let port = nw_parameters_copy_local_endpoint(parameters).map(nw_endpoint_get_port) ?? 0
        let copy = nw_parameters_copy(parameters)
        nw_parameters_set_local_endpoint(copy, nw_endpoint_create_host("127.0.0.1", "\(port)"))
        return copy
    }

    // MARK: - Listening sockets

    struct ListeningSocket: Equatable {
        let address: String
        let port: UInt16
        let isLoopback: Bool
    }

    /// The TCP sockets this process accepts connections on.
    nonisolated static func listeningSockets() -> [ListeningSocket] {
        let entrySize = MemoryLayout<proc_fdinfo>.stride
        // Room for descriptors opened between the two calls.
        let needed = Int(proc_pidinfo(getpid(), PROC_PIDLISTFDS, 0, nil, 0)) / entrySize + 64
        var entries = [proc_fdinfo](repeating: proc_fdinfo(), count: needed)
        let filled = proc_pidinfo(
            getpid(), PROC_PIDLISTFDS, 0, &entries, Int32(needed * entrySize))
        guard filled > 0 else { return [] }
        return entries.prefix(Int(filled) / entrySize)
            .filter { $0.proc_fdtype == UInt32(PROX_FDTYPE_SOCKET) }
            .compactMap { listeningSocket(descriptor: $0.proc_fd) }
    }

    /// Asks the kernel for the TCP state: `getsockopt(SO_ACCEPTCONN)` is not
    /// supported on macOS.
    nonisolated private static func listeningSocket(descriptor: Int32) -> ListeningSocket? {
        var info = socket_fdinfo()
        let size = Int32(MemoryLayout<socket_fdinfo>.size)
        guard proc_pidfdinfo(getpid(), descriptor, PROC_PIDFDSOCKETINFO, &info, size) == size,
            info.psi.soi_kind == Int32(SOCKINFO_TCP),
            info.psi.soi_proto.pri_tcp.tcpsi_state == Int32(TSI_S_LISTEN)
        else { return nil }

        let local = info.psi.soi_proto.pri_tcp.tcpsi_ini
        let port = UInt16(bigEndian: UInt16(truncatingIfNeeded: local.insi_lport))
        // A socket that also takes IPv6 has both flags.
        if Int32(local.insi_vflag) == INI_IPV4 {
            let host = UInt32(bigEndian: local.insi_laddr.ina_46.i46a_addr4.s_addr)
            let octets = [24, 16, 8, 0].map { String((host >> $0) & 0xff) }
            return ListeningSocket(
                address: octets.joined(separator: "."), port: port, isLoopback: host >> 24 == 127)
        }
        var address = local.insi_laddr.ina_6
        let isLoopback = withUnsafeBytes(of: address) {
            $0.dropLast().allSatisfy { $0 == 0 } && $0.last == 1
        }
        var text = [CChar](repeating: 0, count: Int(INET6_ADDRSTRLEN))
        inet_ntop(AF_INET6, &address, &text, socklen_t(text.count))
        let end = text.firstIndex(of: 0) ?? text.endIndex
        return ListeningSocket(
            address: String(decoding: text[..<end].map(UInt8.init(bitPattern:)), as: UTF8.self),
            port: port, isLoopback: isLoopback)
    }
}
