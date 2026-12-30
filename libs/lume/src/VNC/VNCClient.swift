import Foundation
import Network
import CoreGraphics

/// A simple VNC client that connects to a VNC server and sends input events
/// This implements the RFB (Remote Frame Buffer) protocol for input
actor VNCClient {
    private var connection: NWConnection?
    private let host: String
    private let port: UInt16
    private let password: String
    private var isConnected = false
    private var frameBufferWidth: UInt16 = 1024
    private var frameBufferHeight: UInt16 = 768

    // Pixel format from server
    private var bitsPerPixel: UInt8 = 32
    private var depth: UInt8 = 24
    private var bigEndianFlag: UInt8 = 0
    private var redShift: UInt8 = 16
    private var greenShift: UInt8 = 8
    private var blueShift: UInt8 = 0

    /// The most bytes of a text (a failure reason, the desktop's name).
    static let maxTextBytes = 64 * 1024
    /// The most bytes of a framebuffer, and of the rectangles of one update.
    /// An 8K screen takes half of it.
    static let maxFramebufferBytes = 256 << 20
    private static let bytesPerPixel = 4

    private let connectTimeout: TimeInterval
    private let ioTimeout: TimeInterval

    /// `connectTimeout` bounds opening the connection, `ioTimeout` each
    /// message sent to or awaited from the server.
    init(
        host: String, port: UInt16, password: String,
        connectTimeout: TimeInterval = 10, ioTimeout: TimeInterval = 30
    ) {
        self.host = host
        self.port = port
        self.password = password
        self.connectTimeout = connectTimeout
        self.ioTimeout = ioTimeout
    }

    /// Connect to the VNC server
    func connect() async throws {
        guard let endpointPort = NWEndpoint.Port(rawValue: port) else {
            throw VNCClientError.connectionFailed("Invalid port \(port)")
        }
        let conn = NWConnection(host: NWEndpoint.Host(host), port: endpointPort, using: .tcp)
        connection = conn
        do {
            try await Self.once(
                on: conn, timeout: connectTimeout,
                timeoutError: .connectionFailed("Timed out after \(connectTimeout) seconds")
            ) { result in
                conn.stateUpdateHandler = { Self.handle($0, result) }
                conn.start(queue: .global())
            }
        } catch {
            Logger.error("VNC client connection failed", metadata: ["error": "\(error)"])
            conn.cancel()
            if connection === conn { connection = nil }
            throw error
        }
        Logger.debug("VNC client connected to server")
    }

    /// Completes `result` on the first state that settles a connect. A
    /// connection goes on changing state after that (it is dropped, or
    /// cancelled), which `result` ignores.
    static func handle(_ state: NWConnection.State, _ result: OneShotResult<Void>) {
        switch state {
        case .ready:
            result.complete(.success(()))
        case .waiting(let error):
            // Refused or unreachable. Network would wait for the path to
            // change, which for a server on this host it does not.
            result.complete(.failure(VNCClientError.connectionFailed("\(error)")))
        case .failed(let error):
            result.complete(.failure(VNCClientError.connectionFailed("\(error)")))
        case .cancelled:
            result.complete(.failure(VNCClientError.connectionFailed("Cancelled")))
        default:
            break
        }
    }

    /// Runs `start` and waits for it to complete its result. On `timeout`, or
    /// when the task is cancelled, fails and cancels `conn`: a reply that comes
    /// later would be taken for the next one.
    private static func once<Value: Sendable>(
        on conn: NWConnection, timeout: TimeInterval, timeoutError: VNCClientError,
        _ start: (OneShotResult<Value>) -> Void
    ) async throws -> Value {
        let result = OneShotResult<Value>()
        let timer = DispatchWorkItem {
            if result.complete(.failure(timeoutError)) { conn.cancel() }
        }
        DispatchQueue.global().asyncAfter(deadline: .now() + timeout, execute: timer)
        defer { timer.cancel() }
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                result.attach(continuation)
                start(result)
            }
        } onCancel: {
            if result.complete(.failure(CancellationError())) { conn.cancel() }
        }
    }

    /// Perform the VNC handshake (RFB protocol)
    func handshake() async throws {
        guard connection != nil else {
            throw VNCClientError.notConnected
        }

        // Read server protocol version (12 bytes: "RFB 003.008\n")
        let versionData = try await receive(length: 12)
        let versionString = String(data: versionData, encoding: .ascii) ?? ""
        Logger.debug("VNC server version", metadata: ["version": versionString.trimmingCharacters(in: .whitespacesAndNewlines)])

        // Send client protocol version
        let clientVersion = "RFB 003.008\n"
        try await send(data: clientVersion.data(using: .ascii)!)

        // Read security types
        let numSecTypes = try await receive(length: 1)
        let securityTypeCount = numSecTypes[0]

        if securityTypeCount == 0 {
            // Read error reason
            throw VNCClientError.securityError(try await receiveText())
        }

        let securityTypes = try await receive(length: Int(securityTypeCount))
        Logger.debug("VNC security types offered", metadata: ["types": securityTypes.map { String($0) }.joined(separator: ", ")])

        // Check for VNC Authentication (type 2) or None (type 1)
        if securityTypes.contains(2) {
            // Use VNC authentication
            try await send(data: Data([2]))
            try await performVNCAuth()
        } else if securityTypes.contains(1) {
            // Use no authentication
            try await send(data: Data([1]))
        } else {
            throw VNCClientError.securityError("No supported security type")
        }

        // Read security result (4 bytes)
        let resultData = try await receive(length: 4)
        let result = UInt32(bigEndian: resultData.withUnsafeBytes { $0.load(as: UInt32.self) })

        if result != 0 {
            // Authentication failed, try to read error message
            if let reason = try? await receiveText() {
                throw VNCClientError.authenticationFailed(reason)
            }
            throw VNCClientError.authenticationFailed("Security handshake failed")
        }

        Logger.debug("VNC authentication successful")

        // Send ClientInit (shared flag = 1 to allow other clients)
        try await send(data: Data([1]))

        // Read ServerInit header (24 bytes):
        // - 2 bytes: framebuffer-width
        // - 2 bytes: framebuffer-height
        // - 16 bytes: pixel-format
        // - 4 bytes: name-length
        let serverInit = try await receive(length: 24)
        frameBufferWidth = UInt16(bigEndian: serverInit.withUnsafeBytes { $0.load(fromByteOffset: 0, as: UInt16.self) })
        frameBufferHeight = UInt16(bigEndian: serverInit.withUnsafeBytes { $0.load(fromByteOffset: 2, as: UInt16.self) })

        // Parse pixel format (16 bytes at offset 4)
        // bits-per-pixel, depth, big-endian-flag, true-colour-flag,
        // red-max, green-max, blue-max, red-shift, green-shift, blue-shift
        self.bitsPerPixel = serverInit[4]
        self.depth = serverInit[5]
        self.bigEndianFlag = serverInit[6]
        let trueColourFlag = serverInit[7]
        let redMax = UInt16(bigEndian: serverInit.withUnsafeBytes { $0.load(fromByteOffset: 8, as: UInt16.self) })
        let greenMax = UInt16(bigEndian: serverInit.withUnsafeBytes { $0.load(fromByteOffset: 10, as: UInt16.self) })
        let blueMax = UInt16(bigEndian: serverInit.withUnsafeBytes { $0.load(fromByteOffset: 12, as: UInt16.self) })
        self.redShift = serverInit[14]
        self.greenShift = serverInit[15]
        self.blueShift = serverInit[16]

        _ = try Self.framebufferBytes(width: frameBufferWidth, height: frameBufferHeight)

        // Name length is at offset 20 in the ServerInit message
        let nameLen = UInt32(bigEndian: serverInit.withUnsafeBytes { $0.load(fromByteOffset: 20, as: UInt32.self) })
        Logger.debug("ServerInit received", metadata: [
            "width": "\(frameBufferWidth)",
            "height": "\(frameBufferHeight)",
            "bitsPerPixel": "\(bitsPerPixel)",
            "depth": "\(depth)",
            "bigEndian": "\(bigEndianFlag)",
            "trueColour": "\(trueColourFlag)",
            "redMax": "\(redMax)",
            "greenMax": "\(greenMax)",
            "blueMax": "\(blueMax)",
            "redShift": "\(redShift)",
            "greenShift": "\(greenShift)",
            "blueShift": "\(blueShift)",
            "nameLen": "\(nameLen)"
        ])

        // Read and discard the server name
        _ = try await receive(length: Int(nameLen), limit: Self.maxTextBytes)

        // Send SetEncodings message to request supported encodings
        // Message type 2: SetEncodings
        // Include pseudo-encodings that Apple's VNC server expects
        var encodingsMsg = Data(capacity: 20)
        encodingsMsg.append(2)  // Message type 2 = SetEncodings
        encodingsMsg.append(0)  // Padding
        encodingsMsg.append(contentsOf: withUnsafeBytes(of: UInt16(4).bigEndian) { Array($0) })  // Number of encodings
        // Raw encoding = 0 (must support)
        encodingsMsg.append(contentsOf: withUnsafeBytes(of: Int32(0).bigEndian) { Array($0) })
        // DesktopSize pseudo-encoding = -223 (Apple requires this)
        encodingsMsg.append(contentsOf: withUnsafeBytes(of: Int32(-223).bigEndian) { Array($0) })
        // Cursor pseudo-encoding = -239
        encodingsMsg.append(contentsOf: withUnsafeBytes(of: Int32(-239).bigEndian) { Array($0) })
        // LastRect pseudo-encoding = -224
        encodingsMsg.append(contentsOf: withUnsafeBytes(of: Int32(-224).bigEndian) { Array($0) })
        try await send(data: encodingsMsg)
        Logger.debug("Sent SetEncodings request")

        Logger.info("VNC handshake complete", metadata: [
            "width": "\(frameBufferWidth)",
            "height": "\(frameBufferHeight)"
        ])

        isConnected = true
    }

    /// Perform VNC authentication using DES challenge-response
    private func performVNCAuth() async throws {
        // Read 16-byte challenge
        let challenge = try await receive(length: 16)

        // Prepare the password (must be exactly 8 bytes, padded with zeros)
        var keyBytes = [UInt8](repeating: 0, count: 8)
        let passwordBytes = Array(password.utf8)
        for i in 0..<min(8, passwordBytes.count) {
            keyBytes[i] = passwordBytes[i]
        }

        // VNC uses a modified DES where each byte of the key is bit-reversed
        let reversedKey = keyBytes.map { reverseBits($0) }

        // Encrypt the challenge using DES-ECB
        let response = try desEncrypt(challenge: Array(challenge), key: reversedKey)

        try await send(data: Data(response))
    }

    /// Reverse bits in a byte (VNC's quirky DES key format)
    private func reverseBits(_ byte: UInt8) -> UInt8 {
        var result: UInt8 = 0
        var b = byte
        for _ in 0..<8 {
            result = (result << 1) | (b & 1)
            b >>= 1
        }
        return result
    }

    /// Simple DES encryption for VNC authentication
    /// Uses CommonCrypto under the hood
    private func desEncrypt(challenge: [UInt8], key: [UInt8]) throws -> [UInt8] {
        var outBuffer = [UInt8](repeating: 0, count: 16)
        var outLength = 0

        // Use CCCrypt for DES-ECB encryption
        let status = key.withUnsafeBytes { keyPtr in
            challenge.withUnsafeBytes { dataPtr in
                outBuffer.withUnsafeMutableBytes { outPtr in
                    CCCrypt(
                        CCOperation(kCCEncrypt),
                        CCAlgorithm(kCCAlgorithmDES),
                        CCOptions(kCCOptionECBMode),
                        keyPtr.baseAddress, 8,
                        nil,
                        dataPtr.baseAddress, 16,
                        outPtr.baseAddress, 16,
                        &outLength
                    )
                }
            }
        }

        if status != kCCSuccess {
            throw VNCClientError.encryptionFailed
        }

        return outBuffer
    }

    /// Send a pointer (mouse) event
    /// Button mask: bit 0 = left, bit 1 = middle, bit 2 = right
    func sendPointerEvent(x: UInt16, y: UInt16, buttonMask: UInt8) async throws {
        guard isConnected else {
            throw VNCClientError.notConnected
        }

        // RFB PointerEvent: message-type (1) + button-mask (1) + x-position (2) + y-position (2)
        var data = Data(capacity: 6)
        data.append(5) // Message type 5 = PointerEvent
        data.append(buttonMask)
        data.append(contentsOf: withUnsafeBytes(of: x.bigEndian) { Array($0) })
        data.append(contentsOf: withUnsafeBytes(of: y.bigEndian) { Array($0) })

        try await send(data: data)
        Logger.debug("Sent VNC pointer event", metadata: [
            "x": "\(x)",
            "y": "\(y)",
            "buttonMask": "\(buttonMask)"
        ])
    }

    /// Send a key event
    /// Key is an X11 keysym
    func sendKeyEvent(key: UInt32, down: Bool) async throws {
        guard isConnected else {
            throw VNCClientError.notConnected
        }

        // RFB KeyEvent: message-type (1) + down-flag (1) + padding (2) + key (4)
        var data = Data(capacity: 8)
        data.append(4) // Message type 4 = KeyEvent
        data.append(down ? 1 : 0) // Down flag
        data.append(contentsOf: [0, 0]) // Padding
        data.append(contentsOf: withUnsafeBytes(of: key.bigEndian) { Array($0) })

        try await send(data: data)
        Logger.debug("Sent VNC key event", metadata: [
            "key": "0x\(String(key, radix: 16))",
            "down": "\(down)"
        ])
    }

    /// Get framebuffer dimensions
    func getFrameBufferSize() -> (width: UInt16, height: UInt16) {
        return (frameBufferWidth, frameBufferHeight)
    }

    /// Request and receive a framebuffer update from the VNC server
    /// Returns the framebuffer as a CGImage
    func captureFramebuffer() async throws -> CGImage {
        guard isConnected else {
            Logger.debug("VNCClient.captureFramebuffer: not connected")
            throw VNCClientError.notConnected
        }

        Logger.debug("VNCClient.captureFramebuffer: requesting framebuffer", metadata: [
            "width": "\(frameBufferWidth)",
            "height": "\(frameBufferHeight)"
        ])

        // Send FramebufferUpdateRequest
        // Message type 3: request full framebuffer
        var request = Data(capacity: 10)
        request.append(3)  // Message type 3 = FramebufferUpdateRequest
        request.append(0)  // Incremental = 0 (request full update)
        request.append(contentsOf: withUnsafeBytes(of: UInt16(0).bigEndian) { Array($0) })  // x-position
        request.append(contentsOf: withUnsafeBytes(of: UInt16(0).bigEndian) { Array($0) })  // y-position
        request.append(contentsOf: withUnsafeBytes(of: frameBufferWidth.bigEndian) { Array($0) })  // width
        request.append(contentsOf: withUnsafeBytes(of: frameBufferHeight.bigEndian) { Array($0) })  // height

        try await send(data: request)

        try await skipToFramebufferUpdate()

        // The rest of the FramebufferUpdate header: padding (1) + rectangles (2)
        let header = try await receive(length: 3)
        let numRectangles = UInt16(header[1]) << 8 | UInt16(header[2])

        // Allocate pixel buffer (BGRA format, 4 bytes per pixel)
        let bytesPerPixel = Self.bytesPerPixel
        var stride = Int(frameBufferWidth) * bytesPerPixel
        var pixelData = [UInt8](
            repeating: 0,
            count: try Self.framebufferBytes(width: frameBufferWidth, height: frameBufferHeight))
        // What the rest of this update may take
        var payloadLeft = Self.maxFramebufferBytes

        // Process each rectangle
        rectangles: for _ in 0..<numRectangles {
            // Rectangle header: x (2) + y (2) + width (2) + height (2) + encoding (4) = 12 bytes
            let rectHeader = try await receive(length: 12)

            let x = UInt16(bigEndian: rectHeader.withUnsafeBytes { $0.load(fromByteOffset: 0, as: UInt16.self) })
            let y = UInt16(bigEndian: rectHeader.withUnsafeBytes { $0.load(fromByteOffset: 2, as: UInt16.self) })
            let width = UInt16(bigEndian: rectHeader.withUnsafeBytes { $0.load(fromByteOffset: 4, as: UInt16.self) })
            let height = UInt16(bigEndian: rectHeader.withUnsafeBytes { $0.load(fromByteOffset: 6, as: UInt16.self) })
            let encoding = Int32(bigEndian: rectHeader.withUnsafeBytes { $0.load(fromByteOffset: 8, as: Int32.self) })

            // Handle different encodings
            switch encoding {
            case 0:  // Raw encoding
                let rectPixelCount = Int(width) * Int(height) * bytesPerPixel
                let rectData = try await receive(length: rectPixelCount, limit: payloadLeft)
                payloadLeft -= rectPixelCount

                // Copy rectangle data into the pixel buffer
                for row in 0..<Int(height) {
                    let srcOffset = row * Int(width) * bytesPerPixel
                    let dstY = Int(y) + row
                    let dstOffset = dstY * stride + Int(x) * bytesPerPixel

                    for col in 0..<Int(width) * bytesPerPixel {
                        if dstOffset + col < pixelData.count && srcOffset + col < rectData.count {
                            pixelData[dstOffset + col] = rectData[srcOffset + col]
                        }
                    }
                }

            case -239:  // Cursor pseudo-encoding
                // Cursor data: pixels (width * height * bytesPerPixel) + bitmask ((width+7)/8 * height)
                let cursorPixels = Int(width) * Int(height) * bytesPerPixel
                let bitmaskRowBytes = (Int(width) + 7) / 8
                let cursorBitmask = bitmaskRowBytes * Int(height)
                _ = try await receive(length: cursorPixels + cursorBitmask, limit: payloadLeft)
                payloadLeft -= cursorPixels + cursorBitmask
                Logger.debug("Skipped cursor encoding", metadata: ["width": "\(width)", "height": "\(height)"])

            case -223:  // DesktopSize pseudo-encoding
                // No additional data, just updates dimensions. The rectangles
                // that follow are of the new size.
                if width != frameBufferWidth || height != frameBufferHeight {
                    let bytes = try Self.framebufferBytes(width: width, height: height)
                    frameBufferWidth = width
                    frameBufferHeight = height
                    stride = Int(width) * bytesPerPixel
                    pixelData = [UInt8](repeating: 0, count: bytes)
                }
                Logger.debug("Desktop size changed", metadata: ["width": "\(width)", "height": "\(height)"])

            case -224:  // LastRect pseudo-encoding
                // No additional data, signals end of rectangles
                Logger.debug("LastRect encoding received")
                break rectangles

            default:
                // For unsupported encodings, log and skip
                Logger.debug("Unsupported VNC encoding (skipping)", metadata: ["encoding": "\(encoding)"])
                // Try to continue instead of throwing - some encodings have no extra data
            }
        }

        // Create CGImage from pixel data
        // Determine the correct pixel format based on server's pixel format
        // VNC typically sends pixels as: [padding/alpha][R][G][B] or [B][G][R][padding/alpha]
        // depending on the shift values
        let colorSpace = CGColorSpaceCreateDeviceRGB()

        // Determine bitmap info based on server pixel format
        // Common formats from Apple VNC:
        // - redShift=16, greenShift=8, blueShift=0 = ARGB/XRGB (alpha/skip first, big endian within pixel)
        // - redShift=0, greenShift=8, blueShift=16 = BGRA/BGRX (alpha/skip last)
        let bitmapInfo: CGBitmapInfo
        if redShift == 16 && greenShift == 8 && blueShift == 0 {
            // ARGB format - standard macOS format
            // In memory: [A/X][R][G][B] for big endian, [B][G][R][A/X] for little endian
            if bigEndianFlag != 0 {
                bitmapInfo = CGBitmapInfo(rawValue: CGImageAlphaInfo.noneSkipFirst.rawValue | CGBitmapInfo.byteOrder32Big.rawValue)
            } else {
                // Little endian: bytes are [B][G][R][X], an XRGB word
                bitmapInfo = CGBitmapInfo(rawValue: CGImageAlphaInfo.noneSkipFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue)
            }
        } else if redShift == 0 && greenShift == 8 && blueShift == 16 {
            // RGBA/RGBX format
            bitmapInfo = CGBitmapInfo(rawValue: CGImageAlphaInfo.noneSkipLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue)
        } else {
            // Default fallback - assume little endian BGRA
            Logger.debug("Unknown pixel format, using default", metadata: [
                "redShift": "\(redShift)",
                "greenShift": "\(greenShift)",
                "blueShift": "\(blueShift)"
            ])
            bitmapInfo = CGBitmapInfo(rawValue: CGImageAlphaInfo.noneSkipFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue)
        }

        guard let provider = CGDataProvider(data: Data(pixelData) as CFData),
              let cgImage = CGImage(
                  width: Int(frameBufferWidth),
                  height: Int(frameBufferHeight),
                  bitsPerComponent: 8,
                  bitsPerPixel: 32,
                  bytesPerRow: stride,
                  space: colorSpace,
                  bitmapInfo: bitmapInfo,
                  provider: provider,
                  decode: nil,
                  shouldInterpolate: false,
                  intent: .defaultIntent
              ) else {
            throw VNCClientError.receiveFailed("Failed to create CGImage from framebuffer")
        }

        return cgImage
    }

    /// Reads up to and including the type of the next FramebufferUpdate. The
    /// server may send its other messages (RFC 6143, section 7.6) at any time,
    /// also between a request and its update.
    private func skipToFramebufferUpdate() async throws {
        while true {
            let messageType = try await receive(length: 1)[0]
            switch messageType {
            case 0:  // FramebufferUpdate
                return
            case 1:  // SetColorMapEntries: padding (1) + first (2) + count (2), 6 bytes each
                let header = try await receive(length: 5)
                let entries = Int(header[3]) << 8 | Int(header[4])
                if entries > 0 { _ = try await receive(length: entries * 6, limit: Self.maxFramebufferBytes) }
            case 2:  // Bell
                break
            case 3:  // ServerCutText: padding (3) + length (4) + text
                let header = try await receive(length: 7)
                let length = header[3...].reduce(0) { $0 << 8 | Int($1) }
                if length > 0 {
                    _ = try await receive(length: length, limit: Self.maxFramebufferBytes)
                }
            default:
                throw VNCClientError.receiveFailed("Unexpected message type: \(messageType)")
            }
            Logger.debug("Skipped VNC server message", metadata: ["type": "\(messageType)"])
        }
    }

    /// Disconnect from the server
    func disconnect() {
        connection?.cancel()
        connection = nil
        isConnected = false
        Logger.debug("VNC client disconnected")
    }

    // MARK: - Private helpers

    private func send(data: Data) async throws {
        guard let conn = connection else {
            throw VNCClientError.notConnected
        }

        try await Self.once(
            on: conn, timeout: ioTimeout,
            timeoutError: .sendFailed("Timed out after \(ioTimeout) seconds")
        ) { (result: OneShotResult<Void>) in
            conn.send(content: data, completion: .contentProcessed { error in
                if let error = error {
                    result.complete(.failure(VNCClientError.sendFailed("\(error)")))
                } else {
                    result.complete(.success(()))
                }
            })
        }
    }

    /// Exactly `length` bytes. A length the server chose needs a `limit`.
    private func receive(length: Int, limit: Int = maxTextBytes) async throws -> Data {
        guard let conn = connection else {
            throw VNCClientError.notConnected
        }
        guard length <= limit else {
            throw VNCClientError.receiveFailed("A message of \(length) bytes exceeds the limit of \(limit)")
        }
        guard length > 0 else { return Data() }

        return try await Self.once(
            on: conn, timeout: ioTimeout,
            timeoutError: .receiveFailed("Timed out after \(ioTimeout) seconds")
        ) { result in
            conn.receive(minimumIncompleteLength: length, maximumLength: length) { data, _, _, error in
                if let error = error {
                    result.complete(.failure(VNCClientError.receiveFailed("\(error)")))
                } else if let data = data, data.count == length {
                    result.complete(.success(data))
                } else {
                    // The server closed the connection within the message.
                    result.complete(.failure(VNCClientError.receiveFailed("Connection closed")))
                }
            }
        }
    }

    /// A text sent as its length (4 bytes) and its bytes.
    private func receiveText() async throws -> String {
        let lengthData = try await receive(length: 4)
        let length = UInt32(bigEndian: lengthData.withUnsafeBytes { $0.load(as: UInt32.self) })
        let text = try await receive(length: Int(length), limit: Self.maxTextBytes)
        return String(data: text, encoding: .utf8) ?? "Unknown error"
    }

    /// The size of a framebuffer, which must not exceed `maxFramebufferBytes`.
    static func framebufferBytes(width: UInt16, height: UInt16) throws -> Int {
        let bytes = Int(width) * Int(height) * bytesPerPixel
        guard bytes <= maxFramebufferBytes else {
            throw VNCClientError.receiveFailed("The server's screen of \(width)x\(height) is too large")
        }
        return bytes
    }
}

/// The result of one callback-based operation. Only the first completion
/// counts, whichever of the callbacks, a timeout or a cancellation brings it.
final class OneShotResult<Value: Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var continuation: CheckedContinuation<Value, Error>?
    private var result: Result<Value, Error>?

    /// Hands the result to `continuation`, at once when there already is one.
    func attach(_ continuation: CheckedContinuation<Value, Error>) {
        lock.lock()
        let result = self.result
        if result == nil { self.continuation = continuation }
        lock.unlock()
        if let result { continuation.resume(with: result) }
    }

    /// Returns whether this completion was the first.
    @discardableResult
    func complete(_ result: Result<Value, Error>) -> Bool {
        lock.lock()
        guard self.result == nil else {
            lock.unlock()
            return false
        }
        self.result = result
        let waiting = continuation
        continuation = nil
        lock.unlock()
        waiting?.resume(with: result)
        return true
    }
}

/// Errors from VNC client operations
enum VNCClientError: Error, LocalizedError {
    case connectionFailed(String)
    case notConnected
    case securityError(String)
    case authenticationFailed(String)
    case encryptionFailed
    case sendFailed(String)
    case receiveFailed(String)

    var errorDescription: String? {
        switch self {
        case .connectionFailed(let msg):
            return "VNC connection failed: \(msg)"
        case .notConnected:
            return "VNC client not connected"
        case .securityError(let msg):
            return "VNC security error: \(msg)"
        case .authenticationFailed(let msg):
            return "VNC authentication failed: \(msg)"
        case .encryptionFailed:
            return "VNC encryption failed"
        case .sendFailed(let msg):
            return "VNC send failed: \(msg)"
        case .receiveFailed(let msg):
            return "VNC receive failed: \(msg)"
        }
    }
}

// CommonCrypto imports for DES encryption
import CommonCrypto
