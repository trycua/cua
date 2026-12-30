import CoreGraphics
import Darwin
import Foundation
import Network
import Testing

@testable import lume

/// A server on a loopback port that runs `serve` for one connection.
private func fakeServer(_ serve: @escaping @Sendable (Int32) -> Void) throws -> UInt16 {
    let (listener, port) = try VsockForwarder.listenLoopback()
    let thread = Thread {
        let fd = accept(listener, nil, nil)
        Darwin.close(listener)
        guard fd >= 0 else { return }
        var one: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, 4)
        serve(fd)
        Darwin.close(fd)
    }
    thread.start()
    return port
}

private func skip(_ fd: Int32, _ count: Int) {
    var buffer = [UInt8](repeating: 0, count: count)
    var left = count
    while left > 0 {
        let n = read(fd, &buffer, left)
        if n <= 0 { return }
        left -= n
    }
}

/// Waits until the client closes the connection.
private func holdOpen(_ fd: Int32) {
    var buffer = [UInt8](repeating: 0, count: 256)
    while read(fd, &buffer, buffer.count) > 0 {}
}

private func be16(_ value: UInt16) -> Data { withUnsafeBytes(of: value.bigEndian) { Data($0) } }
private func be32(_ value: UInt32) -> Data { withUnsafeBytes(of: value.bigEndian) { Data($0) } }

/// The server's side of a handshake without a password, up to ServerInit.
private func serveHandshake(
    _ fd: Int32, width: UInt16, height: UInt16, nameLength: UInt32 = 2, name: String = "vm"
) {
    VsockForwarder.writeAll(fd, Data("RFB 003.008\n".utf8))
    skip(fd, 12)
    VsockForwarder.writeAll(fd, Data([1, 1]))
    skip(fd, 1)
    VsockForwarder.writeAll(fd, be32(0))
    skip(fd, 1)
    var message = be16(width) + be16(height)
    message += Data([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
    VsockForwarder.writeAll(fd, message + be32(nameLength) + Data(name.utf8))
}

private func rectangle(_ width: UInt16, _ height: UInt16, encoding: Int32) -> Data {
    be16(0) + be16(0) + be16(width) + be16(height) + be32(UInt32(bitPattern: encoding))
}

/// Serves one framebuffer request with `update`.
private func updateServer(
    width: UInt16 = 2, height: UInt16 = 2, rectangles: UInt16, _ update: Data
) throws -> UInt16 {
    try fakeServer { fd in
        serveHandshake(fd, width: width, height: height)
        skip(fd, 20 + 10)  // SetEncodings, FramebufferUpdateRequest
        VsockForwarder.writeAll(fd, Data([0, 0]) + be16(rectangles) + update)
        holdOpen(fd)
    }
}

@Suite("VNC client connections and message bounds")
struct VNCClientTests {
    private func client(_ port: UInt16, ioTimeout: TimeInterval = 5) -> VNCClient {
        VNCClient(
            host: "127.0.0.1", port: port, password: "", connectTimeout: 5, ioTimeout: ioTimeout)
    }

    /// The description of the `VNCClientError` that `body` throws.
    private func failure(_ body: () async throws -> Void) async -> String {
        do {
            try await body()
            Issue.record("Expected a VNCClientError")
            return ""
        } catch let error as VNCClientError {
            return error.localizedDescription
        } catch {
            Issue.record("Expected a VNCClientError, got \(error)")
            return ""
        }
    }

    // MARK: - Connecting

    @Test("States after the first settling one do not resume the connect again")
    func resumesOnce() async throws {
        let refused = NWError.posix(.ECONNRESET)
        let dropped = OneShotResult<Void>()
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            dropped.attach(continuation)
            for state in [NWConnection.State.setup, .preparing, .ready, .ready, .failed(refused),
                .waiting(refused), .cancelled]
            {
                VNCClient.handle(state, dropped)
            }
        }

        for first in [NWConnection.State.waiting(refused), .failed(refused), .cancelled] {
            await #expect(throws: VNCClientError.self) {
                let result = OneShotResult<Void>()
                try await withCheckedThrowingContinuation {
                    (continuation: CheckedContinuation<Void, Error>) in
                    // A state can also come before the continuation.
                    VNCClient.handle(first, result)
                    result.attach(continuation)
                    VNCClient.handle(.ready, result)
                    VNCClient.handle(.cancelled, result)
                }
            }
        }
    }

    @Test("Concurrent completions count once")
    func concurrentCompletions() {
        let result = OneShotResult<Int>()
        let lock = NSLock()
        nonisolated(unsafe) var first = 0
        DispatchQueue.concurrentPerform(iterations: 64) { index in
            guard result.complete(.success(index)) else { return }
            lock.lock()
            first += 1
            lock.unlock()
        }
        #expect(first == 1)
    }

    @Test("A server that drops the connection right after opening it does no harm")
    func droppedConnections() async throws {
        for _ in 0..<20 {
            let port = try fakeServer { fd in
                var linger = linger(l_onoff: 1, l_linger: 0)  // Reset, not close
                setsockopt(fd, SOL_SOCKET, SO_LINGER, &linger, socklen_t(MemoryLayout<linger>.size))
            }
            let client = client(port)
            do {
                try await client.connect()
                try await client.handshake()
                Issue.record("Expected the handshake to fail")
            } catch is VNCClientError {}
            await client.disconnect()
        }
    }

    @Test("A refused connection fails at once")
    func refused() async throws {
        let (listener, port) = try VsockForwarder.listenLoopback()
        Darwin.close(listener)
        let client = VNCClient(host: "127.0.0.1", port: port, password: "", connectTimeout: 60)
        let message = await failure { try await client.connect() }
        #expect(!message.contains("Timed out"))
        #expect(message.localizedCaseInsensitiveContains("refused"))
    }

    @Test("An unanswered connect times out, and a cancelled one ends")
    func unanswered() async throws {
        // TEST-NET-1: no host answers there.
        let slow = VNCClient(host: "192.0.2.1", port: 5900, password: "", connectTimeout: 0.3)
        let message = await failure { try await slow.connect() }
        #expect(message.contains("Timed out"))

        let task = Task {
            try await VNCClient(host: "192.0.2.1", port: 5900, password: "", connectTimeout: 60)
                .connect()
        }
        try await Task.sleep(for: .milliseconds(100))
        task.cancel()
        await #expect(throws: CancellationError.self) { try await task.value }
    }

    @Test("A server that accepts and stays silent times out")
    func silentServer() async throws {
        let client = client(try fakeServer(holdOpen), ioTimeout: 0.3)
        try await client.connect()
        let message = await failure { try await client.handshake() }
        #expect(message.contains("Timed out"))
    }

    // MARK: - Bounds

    @Test("A failure reason longer than the limit is refused")
    func oversizedReason() async throws {
        let client = client(
            try fakeServer { fd in
                VsockForwarder.writeAll(fd, Data("RFB 003.008\n".utf8) + Data([0]) + be32(.max))
                holdOpen(fd)
            })
        try await client.connect()
        let message = await failure { try await client.handshake() }
        #expect(message.contains("exceeds the limit"))
    }

    @Test("A screen or a name beyond the limits is refused")
    func oversizedServerInit() async throws {
        let screen = client(
            try fakeServer { fd in
                serveHandshake(fd, width: .max, height: .max)
                holdOpen(fd)
            })
        try await screen.connect()
        #expect(await failure { try await screen.handshake() }.contains("too large"))

        let name = client(
            try fakeServer { fd in
                serveHandshake(fd, width: 2, height: 2, nameLength: .max)
                holdOpen(fd)
            })
        try await name.connect()
        #expect(await failure { try await name.handshake() }.contains("exceeds the limit"))
    }

    @Test("An 8K screen is within the limit")
    func framebufferLimit() throws {
        #expect(try VNCClient.framebufferBytes(width: 7680, height: 4320) == 132_710_400)
        #expect(throws: VNCClientError.self) {
            try VNCClient.framebufferBytes(width: 16384, height: 4097)
        }
    }

    @Test("A rectangle, cursor or new screen size beyond the limit is refused",
          arguments: [Int32(0), -239, -223])
    func oversizedRectangle(encoding: Int32) async throws {
        let client = client(
            try updateServer(rectangles: 1, rectangle(.max, .max, encoding: encoding)))
        try await client.connect()
        try await client.handshake()
        let message = await failure { _ = try await client.captureFramebuffer() }
        #expect(message.contains("exceeds the limit") || message.contains("too large"))
    }

    @Test("A long name is read in full, and an update ends at its last rectangle")
    func capture() async throws {
        let pixels = Data(repeating: 7, count: 2 * 2 * 4)
        let port = try fakeServer { fd in
            serveHandshake(
                fd, width: 2, height: 2, nameLength: 2000, name: String(repeating: "n", count: 2000))
            skip(fd, 20 + 10)
            let update = rectangle(2, 2, encoding: 0) + pixels + rectangle(0, 0, encoding: -224)
            VsockForwarder.writeAll(fd, Data([0, 0]) + be16(.max) + update)
            holdOpen(fd)
        }
        let client = client(port)
        try await client.connect()
        try await client.handshake()
        let image = try await client.captureFramebuffer()
        #expect(image.width == 2 && image.height == 2)
        #expect(image.dataProvider?.data as Data? == pixels)
        await client.disconnect()
    }

    @Test("Messages the server sends before the update are passed over")
    func otherMessagesBeforeUpdate() async throws {
        let pixels = Data(repeating: 5, count: 2 * 2 * 4)
        let bell = Data([2])
        let cutText = Data([3, 0, 0, 0]) + be32(5) + Data("hello".utf8)
        let colourMap = Data([1, 0]) + be16(0) + be16(2) + Data(repeating: 0, count: 12)
        let port = try fakeServer { fd in
            serveHandshake(fd, width: 2, height: 2)
            skip(fd, 20 + 10)
            VsockForwarder.writeAll(
                fd,
                bell + cutText + colourMap + Data([0, 0]) + be16(1)
                    + rectangle(2, 2, encoding: 0) + pixels)
            holdOpen(fd)
        }
        let client = client(port)
        try await client.connect()
        try await client.handshake()
        let image = try await client.captureFramebuffer()
        #expect(image.dataProvider?.data as Data? == pixels)
        await client.disconnect()
    }

    @Test("Clipboard text beyond the limit is refused")
    func oversizedCutText() async throws {
        let port = try fakeServer { fd in
            serveHandshake(fd, width: 2, height: 2)
            skip(fd, 20 + 10)
            VsockForwarder.writeAll(fd, Data([3, 0, 0, 0]) + be32(.max))
            holdOpen(fd)
        }
        let client = client(port)
        try await client.connect()
        try await client.handshake()
        let message = await failure { _ = try await client.captureFramebuffer() }
        #expect(message.contains("exceeds the limit"))
    }

    @Test("A captured screen has the colours the server sent")
    func colours() async throws {
        // Blue, green, red, unused: the pixel format of `serveHandshake`.
        let red = Data([0, 0, 255, 0])
        let client = client(
            try updateServer(
                width: 1, height: 1, rectangles: 1, rectangle(1, 1, encoding: 0) + red))
        try await client.connect()
        try await client.handshake()
        let image = try await client.captureFramebuffer()

        var pixel = [UInt8](repeating: 0, count: 4)
        let context = try #require(
            CGContext(
                data: &pixel, width: 1, height: 1, bitsPerComponent: 8, bytesPerRow: 4,
                space: CGColorSpaceCreateDeviceRGB(),
                bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue))
        context.draw(image, in: CGRect(x: 0, y: 0, width: 1, height: 1))
        #expect(Array(pixel.prefix(3)) == [255, 0, 0])
        await client.disconnect()
    }

    @Test("A screen that grows within an update is captured at its new size")
    func resizedCapture() async throws {
        let pixels = Data(repeating: 9, count: 4 * 3 * 4)
        let client = client(
            try updateServer(
                rectangles: 2,
                rectangle(4, 3, encoding: -223) + rectangle(4, 3, encoding: 0) + pixels))
        try await client.connect()
        try await client.handshake()
        let image = try await client.captureFramebuffer()
        #expect(image.width == 4 && image.height == 3)
        #expect(image.dataProvider?.data as Data? == pixels)
    }
}
