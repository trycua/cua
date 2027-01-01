import CoreGraphics
import Darwin
import Foundation
import ImageIO
import Vision

/// A 2D integer point in VNC framebuffer pixel coordinates (top-left origin,
/// `x` increasing right, `y` increasing down).
struct VNCFramebufferPoint: Equatable, Sendable {
    let x: Int
    let y: Int
}

/// Pixel dimensions of a captured VNC framebuffer.
struct VNCFramebufferSize: Equatable, Sendable {
    let width: Int
    let height: Int
}

/// A matched OCR word or phrase and its tight bounding box in normalized
/// top-left coordinates (`[0, 1] x [0, 1]`, `y` increasing downward).
struct RecognizedTextMatch: Equatable, Sendable {
    let text: String
    let line: String
    let normalizedBounds: CGRect
}

/// A resolved OCR match mapped into the VNC framebuffer coordinate space.
struct VNCTextLocation: Equatable, Sendable {
    let text: String
    /// Tight bounding box of the matched text in normalized top-left coordinates.
    let normalizedBounds: CGRect
    /// Center of the matched text in VNC framebuffer pixel coordinates.
    let point: VNCFramebufferPoint
    /// Pixel dimensions of the captured framebuffer the point came from.
    let framebufferSize: VNCFramebufferSize
}

/// Pure geometry and matching helpers that map Vision OCR observations
/// (normalized bottom-left origin) into VNC framebuffer pixel coordinates
/// (top-left origin).
enum VNCOCRGeometry {
    /// Top menu-bar search band in normalized top-left coordinates. Covers both
    /// 1x and 2x macOS menu bars (including compact displays) while excluding
    /// centered Recovery window titles and body text.
    static let menuBarRegion = CGRect(x: 0, y: 0, width: 1, height: 0.08)

    /// Search region for a dropdown menu opened from `menuTitleBounds` (in
    /// normalized top-left coordinates). Starts strictly below the menu title
    /// and spans the horizontal overhang of a macOS menu.
    static func dropdownRegion(below menuTitleBounds: CGRect) -> CGRect {
        let minX = max(0, menuTitleBounds.minX - 0.05)
        let maxX = min(1, menuTitleBounds.maxX + 0.25)
        let minY = min(1, max(0, menuTitleBounds.maxY))
        let maxY = min(1, minY + 0.45)
        return CGRect(x: minX, y: minY, width: max(0, maxX - minX), height: max(0, maxY - minY))
    }

    /// Converts a Vision normalized bounding box (bottom-left origin, `[0, 1]`)
    /// to normalized top-left coordinates (`[0, 1]`, `y` increasing downward).
    static func normalizedTopLeftRect(fromVisionRect rect: CGRect) -> CGRect {
        let minX = min(max(rect.minX, 0), 1)
        let maxX = min(max(rect.maxX, 0), 1)
        let bottomY = min(max(rect.minY, 0), 1)
        let topY = min(max(rect.maxY, 0), 1)
        return CGRect(
            x: minX,
            y: 1 - topY,
            width: max(0, maxX - minX),
            height: max(0, topY - bottomY)
        )
    }

    /// Maps the center of a normalized top-left rectangle into clamped VNC
    /// framebuffer pixel coordinates (top-left origin).
    static func centerPoint(
        in normalizedTopLeftRect: CGRect,
        framebufferSize: VNCFramebufferSize
    ) -> VNCFramebufferPoint? {
        guard framebufferSize.width > 0, framebufferSize.height > 0 else { return nil }
        let rawX = Int((normalizedTopLeftRect.midX * Double(framebufferSize.width)).rounded())
        let rawY = Int((normalizedTopLeftRect.midY * Double(framebufferSize.height)).rounded())
        return VNCFramebufferPoint(
            x: min(max(rawX, 0), framebufferSize.width - 1),
            y: min(max(rawY, 0), framebufferSize.height - 1)
        )
    }

    /// Returns all case-insensitive whole-word ranges of `target` in `line`.
    /// Adjacent letters or digits prevent partial-word hits (for example
    /// `"Utilities"` inside `"DiskUtilities"` or `"Terminal"` inside
    /// `"Terminals"`), while allowing menu lines like
    /// `"Recovery File Edit Utilities Window"` and `"Terminal ⇧⌘T"`.
    static func wordRanges(of target: String, in line: String) -> [Range<String.Index>] {
        let needle = target.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !needle.isEmpty else { return [] }
        var ranges: [Range<String.Index>] = []
        var searchStart = line.startIndex
        while searchStart < line.endIndex,
            let range = line.range(of: needle, options: .caseInsensitive, range: searchStart..<line.endIndex)
        {
            let beforeOK: Bool
            if range.lowerBound == line.startIndex {
                beforeOK = true
            } else {
                let previous = line[line.index(before: range.lowerBound)]
                beforeOK = !previous.isLetter && !previous.isNumber
            }
            let afterOK: Bool
            if range.upperBound == line.endIndex {
                afterOK = true
            } else {
                let next = line[range.upperBound]
                afterOK = !next.isLetter && !next.isNumber
            }
            if beforeOK && afterOK { ranges.append(range) }
            searchStart = range.upperBound
        }
        return ranges
    }

    /// Picks the best `RecognizedTextMatch` whose center lies inside
    /// `normalizedTopLeftRegion` (when provided) and resolves its pixel click
    /// point. Prefers an exact trimmed-line match, then shorter containing
    /// lines, then topmost, then leftmost.
    static func selectBestMatch(
        from matches: [RecognizedTextMatch],
        in normalizedTopLeftRegion: CGRect?,
        framebufferSize: VNCFramebufferSize
    ) -> VNCTextLocation? {
        guard framebufferSize.width > 0, framebufferSize.height > 0 else { return nil }
        let candidates = matches.filter { match in
            guard let region = normalizedTopLeftRegion else { return true }
            return rectContainsIncludingEdges(
                region, point: CGPoint(x: match.normalizedBounds.midX, y: match.normalizedBounds.midY))
        }
        guard let best = candidates.min(by: { lhs, rhs in
            let lhsExact =
                lhs.line.trimmingCharacters(in: .whitespacesAndNewlines).caseInsensitiveCompare(lhs.text)
                == .orderedSame
            let rhsExact =
                rhs.line.trimmingCharacters(in: .whitespacesAndNewlines).caseInsensitiveCompare(rhs.text)
                == .orderedSame
            if lhsExact != rhsExact { return lhsExact }
            if lhs.line.count != rhs.line.count { return lhs.line.count < rhs.line.count }
            if lhs.normalizedBounds.midY != rhs.normalizedBounds.midY {
                return lhs.normalizedBounds.midY < rhs.normalizedBounds.midY
            }
            return lhs.normalizedBounds.midX < rhs.normalizedBounds.midX
        }) else {
            return nil
        }
        guard let point = centerPoint(in: best.normalizedBounds, framebufferSize: framebufferSize) else {
            return nil
        }
        return VNCTextLocation(
            text: best.text,
            normalizedBounds: best.normalizedBounds,
            point: point,
            framebufferSize: framebufferSize
        )
    }

    private static func rectContainsIncludingEdges(_ rect: CGRect, point: CGPoint) -> Bool {
        point.x >= rect.minX && point.x <= rect.maxX && point.y >= rect.minY && point.y <= rect.maxY
    }
}

@MainActor protocol RecoveryVNCDriving {
    func waitForListening(deadlineSeconds: Double, heartbeat: () throws -> Void) async throws
    func waitForFramebuffer(minSize: Int, deadlineSeconds: Double, label: String, heartbeat: () throws -> Void)
        async throws
    func waitForText(
        containing expectedPhrases: [String], rejecting failurePhrases: [String], deadlineSeconds: Double,
        label: String, heartbeat: () throws -> Void
    ) async throws -> String
    func locateText(matching target: String, in normalizedTopLeftRegion: CGRect?) throws -> VNCTextLocation?
    func waitForTextLocation(
        matching target: String, in normalizedTopLeftRegion: CGRect?, deadlineSeconds: Double,
        label: String, heartbeat: () throws -> Void
    ) async throws -> VNCTextLocation
    func type(_ text: String) throws
    func typeSensitive(_ text: String) throws
    func key(_ name: String) throws
    func click(x: Int, y: Int) throws
    func snapshot(_ tag: String) throws
}

/// Thin wrapper around the `vncdotool` CLI (`pip3 install vncdotool`).
///
/// Used only by `lume sip` to drive the recoveryOS UI. The tool is invoked
/// per action via `Process`, and all args go through argv (never a shell).
///
/// Known limitations of vncdotool against macOS VNC servers:
///   - `type` doesn't shift correctly: uppercase, `_`, `&`, etc. get
///     corrupted. Only send unshifted characters through `type`.
///   - Cmd-key chords (⇧⌘T etc.) do NOT reliably route through VZ's VNC
///     server. Use OCR-located menu-bar clicks instead.
///
/// A future commit can swap this for a native Swift RFB client without
/// changing call sites. The in-tree `VNCClient` actor is a candidate, but
/// has an outstanding NWConnection stall when invoked from certain
/// `@MainActor` call chains that needs investigation before use here.
@MainActor struct VNCDriver: RecoveryVNCDriving {
    let vncdo: String
    let host: String
    let port: Int
    let password: String
    let screenshotDir: String?

    private var target: String { "\(host)::\(port)" }

    /// Find `vncdo` (or `vncdotool`) on PATH. Also checks the pip3
    /// user-scripts directory (`~/Library/Python/<ver>/bin`) since
    /// `pip3 install --user vncdotool` puts it there and that's often not
    /// on PATH by default.
    static func locateVncdo() -> String? {
        for name in ["vncdo", "vncdotool"] { if let hit = whichPath(name) { return hit } }
        let home = NSHomeDirectory()
        let pythonBase = "\(home)/Library/Python"
        if let dirs = try? FileManager.default.contentsOfDirectory(atPath: pythonBase) {
            for dir in dirs {
                for name in ["vncdo", "vncdotool"] {
                    let candidate = "\(pythonBase)/\(dir)/bin/\(name)"
                    if FileManager.default.isExecutableFile(atPath: candidate) { return candidate }
                }
            }
        }
        return nil
    }

    /// vncdotool reads the password from here since 2.0. Older versions take it
    /// only in their arguments, which every local user can read.
    static let passwordEnvironmentVariable = "VNCDOTOOL_PASSWORD"

    static func requirePasswordEnvironment(vncdo: String) throws {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: vncdo)
        process.arguments = ["--version"]
        let output = Pipe()
        process.standardOutput = output
        process.standardError = FileHandle.nullDevice
        process.standardInput = FileHandle.nullDevice
        try process.run()
        let data = try output.fileHandleForReading.readToEnd() ?? Data()
        process.waitUntilExit()
        let version = String(decoding: data, as: UTF8.self)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        // "vncdo 2.0.0"; the program name can differ.
        let major = version.split(separator: " ").last?.split(separator: ".").first.flatMap { Int($0) }
        guard process.terminationStatus == 0, let major, major >= 2 else {
            throw VNCDriverError.unsupportedVersion(path: vncdo, version: version)
        }
    }

    private static func whichPath(_ name: String) -> String? {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/which")
        p.arguments = [name]
        let out = Pipe()
        p.standardOutput = out
        p.standardError = Pipe()
        try? p.run()
        p.waitUntilExit()
        guard p.terminationStatus == 0, let data = try? out.fileHandleForReading.readToEnd(),
            let str = String(data: data, encoding: .utf8)
        else { return nil }
        let trimmed = str.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    // MARK: - Public API

    /// Wait until the VNC server is accepting TCP connections.
    func waitForListening(deadlineSeconds: Double, heartbeat: () throws -> Void = {}) async throws {
        let deadline = Date().addingTimeInterval(deadlineSeconds)
        while Date() < deadline {
            try heartbeat()
            if canConnect() { return }
            try await sleep(seconds: 1)
        }
        throw VNCDriverError.timeout("VNC server never became reachable on \(target)")
    }

    /// Poll `capture` until the returned PNG exceeds `minSize` bytes — a
    /// heuristic that reliably distinguishes "framebuffer still black / boot
    /// splash" from "actual UI rendered."
    func waitForFramebuffer(minSize: Int, deadlineSeconds: Double, label: String, heartbeat: () throws -> Void = {})
        async throws
    {
        let deadline = Date().addingTimeInterval(deadlineSeconds)
        let tempPath = "/tmp/lume-sip-fb-\(UUID().uuidString.prefix(8)).png"
        defer { try? FileManager.default.removeItem(atPath: tempPath) }
        var lastSize = 0
        var lastError: Error?
        while Date() < deadline {
            try heartbeat()
            do {
                try run(["capture", tempPath])
                lastError = nil
            } catch { lastError = error }
            let attrs = try? FileManager.default.attributesOfItem(atPath: tempPath)
            let size = (attrs?[.size] as? NSNumber)?.intValue ?? 0
            lastSize = size
            if size >= minSize {
                Logger.info("Framebuffer ready", metadata: ["label": label, "png_bytes": "\(size)"])
                return
            }
            try await sleep(seconds: 4)
        }
        let errorSuffix = lastError.map { "; last capture error: \($0)" } ?? ""
        throw VNCDriverError.timeout(
            "Framebuffer for '\(label)' never reached \(minSize) bytes " + "(last: \(lastSize))\(errorSuffix)")
    }

    /// Poll screenshots until OCR finds an expected terminal result. Failure
    /// phrases abort immediately so a bad password is reported before the
    /// workflow accidentally types the shutdown command into another prompt.
    func waitForText(
        containing expectedPhrases: [String], rejecting failurePhrases: [String], deadlineSeconds: Double,
        label: String, heartbeat: () throws -> Void = {}
    ) async throws -> String {
        let deadline = Date().addingTimeInterval(deadlineSeconds)
        let tempPath = "/tmp/lume-sip-ocr-\(UUID().uuidString.prefix(8)).png"
        defer { try? FileManager.default.removeItem(atPath: tempPath) }
        let expected = expectedPhrases.map(Self.normalizeText)
        let failures = failurePhrases.map(Self.normalizeText)
        var lastText = ""
        var lastError: Error?

        while Date() < deadline {
            try heartbeat()
            do {
                try run(["capture", tempPath])
                lastText = try Self.recognizeText(at: tempPath)
                lastError = nil
                let normalized = Self.normalizeText(lastText)

                if let phrase = failures.first(where: normalized.contains) {
                    throw VNCDriverError.unexpectedText("Framebuffer for '\(label)' contained failure text '\(phrase)'")
                }
                if expected.contains(where: normalized.contains) { return lastText }
            } catch let error as VNCDriverError {
                if case .unexpectedText = error { throw error }
                lastError = error
            } catch { lastError = error }
            try await sleep(seconds: 2)
        }

        let recognized = Self.normalizeText(lastText)
        let textSuffix = recognized.isEmpty ? "" : "; last OCR text: \(recognized)"
        let errorSuffix = lastError.map { "; last OCR error: \($0)" } ?? ""
        throw VNCDriverError.timeout(
            "Framebuffer for '\(label)' did not contain expected text" + "\(textSuffix)\(errorSuffix)")
    }

    /// Capture a single framebuffer and locate `target` via Vision OCR inside
    /// the optional normalized top-left region (`[0, 1] x [0, 1]`).
    func locateText(matching target: String, in normalizedTopLeftRegion: CGRect? = nil) throws -> VNCTextLocation? {
        let tempURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-sip-ocr-\(UUID().uuidString).png")
        defer { try? FileManager.default.removeItem(at: tempURL) }
        try run(["capture", tempURL.path])
        return try Self.recognizeTextLocation(
            matching: target, in: normalizedTopLeftRegion, at: tempURL.path
        ).location
    }

    /// Poll screenshots until Vision OCR locates `target` inside the optional
    /// normalized top-left region and return its mapped VNC framebuffer point.
    /// The full frame is recognized so timeout errors still report the visible
    /// screen text (for example when Recovery opens in a different language).
    func waitForTextLocation(
        matching target: String, in normalizedTopLeftRegion: CGRect? = nil, deadlineSeconds: Double,
        label: String, heartbeat: () throws -> Void = {}
    ) async throws -> VNCTextLocation {
        let deadline = Date().addingTimeInterval(deadlineSeconds)
        let tempURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-sip-ocr-\(UUID().uuidString).png")
        defer { try? FileManager.default.removeItem(at: tempURL) }
        var lastText = ""
        var lastError: Error?

        while Date() < deadline {
            try heartbeat()
            do {
                try run(["capture", tempURL.path])
                let result = try Self.recognizeTextLocation(
                    matching: target, in: normalizedTopLeftRegion, at: tempURL.path)
                lastText = result.fullText
                lastError = nil
                if let location = result.location { return location }
            } catch { lastError = error }
            let remaining = deadline.timeIntervalSinceNow
            if remaining <= 0 { break }
            try await sleep(seconds: min(2, remaining))
        }

        let recognized = Self.normalizeText(lastText)
        let textSuffix = recognized.isEmpty ? "" : "; last OCR text: \(recognized)"
        let errorSuffix = lastError.map { "; last OCR error: \($0)" } ?? ""
        throw VNCDriverError.timeout(
            "Framebuffer for '\(label)' did not contain '\(target)'\(textSuffix)\(errorSuffix)")
    }

    /// Type a plain string. Unshifted characters only — see the type doc.
    func type(_ text: String) throws { try run(["type", text]) }

    /// Type a secret without putting it in the vncdotool process arguments.
    /// `typefile -` reads the value from the child process's standard input.
    func typeSensitive(_ text: String) throws {
        guard let data = text.data(using: .utf8) else { throw VNCDriverError.invalidSensitiveText }
        try run(["typefile", "-"], standardInput: data)
    }

    /// Send a single named key (e.g. `enter`, `right`, `y`).
    func key(_ name: String) throws { try run(["key", name]) }

    /// Send a keyboard chord. `modifiers` come from vncdotool's named-key
    /// vocabulary (`shift`, `ctrl`, `alt`, `super`/`cmd`).
    /// NOTE: VZ's VNC server does not reliably route Cmd chords; prefer
    /// menu-bar clicks + arrow navigation for menu shortcuts.
    func chord(modifiers: [String], key: String) throws {
        let chord = (modifiers + [key]).joined(separator: "-")
        try run(["key", chord])
    }

    /// Move the pointer to (x, y) and left-click.
    func click(x: Int, y: Int) throws { try run(["move", "\(x)", "\(y)", "click", "1"]) }

    /// Snapshot the current framebuffer to the screenshot dir if configured.
    /// Silent no-op when the dir isn't set.
    func snapshot(_ tag: String) throws {
        guard let dir = screenshotDir else { return }
        try FileManager.default.createDirectory(atPath: dir, withIntermediateDirectories: true)
        let path = "\(dir)/\(tag).png"
        try run(["capture", path])
    }

    // MARK: - Internals

    private func canConnect() -> Bool {
        let host = CFHostCreateWithName(nil, self.host as CFString).takeRetainedValue()
        var readStream: Unmanaged<CFReadStream>?
        var writeStream: Unmanaged<CFWriteStream>?
        CFStreamCreatePairWithSocketToCFHost(nil, host, Int32(port), &readStream, &writeStream)
        defer {
            readStream?.release()
            writeStream?.release()
        }
        guard let r = readStream?.takeUnretainedValue() else { return false }
        let ok = CFReadStreamOpen(r)
        if ok { CFReadStreamClose(r) }
        return ok
    }

    private func run(_ args: [String], standardInput: Data? = nil) throws {
        let outputURL = FileManager.default.temporaryDirectory.appendingPathComponent(
            "lume-vncdo-\(UUID().uuidString).log"
        )
        guard FileManager.default.createFile(
            atPath: outputURL.path,
            contents: nil,
            attributes: [.posixPermissions: 0o600]
        ) else {
            throw VNCDriverError.outputCaptureFailed
        }
        let outputHandle: FileHandle
        do {
            outputHandle = try FileHandle(forWritingTo: outputURL)
        } catch {
            try? FileManager.default.removeItem(at: outputURL)
            throw VNCDriverError.outputCaptureFailed
        }
        defer {
            try? outputHandle.close()
            try? FileManager.default.removeItem(at: outputURL)
        }

        let p = Process()
        p.executableURL = URL(fileURLWithPath: vncdo)
        p.arguments = ["-s", target, "-t", "30"] + args
        p.environment = ProcessInfo.processInfo.environment.merging(
            [Self.passwordEnvironmentVariable: password]) { $1 }
        p.standardOutput = outputHandle
        p.standardError = outputHandle
        let input = standardInput.map { _ in Pipe() }
        p.standardInput = input
        try p.run()
        if let standardInput, let input {
            input.fileHandleForWriting.write(standardInput)
            try? input.fileHandleForWriting.close()
        }

        let deadline = Date().addingTimeInterval(35)
        while p.isRunning && Date() < deadline {
            Thread.sleep(forTimeInterval: 0.05)
        }
        if p.isRunning {
            p.terminate()
            Thread.sleep(forTimeInterval: 0.2)
            if p.isRunning {
                Darwin.kill(p.processIdentifier, SIGKILL)
            }
            p.waitUntilExit()
            throw VNCDriverError.timeout("vncdotool command exceeded 35 seconds")
        }

        try? outputHandle.synchronize()
        let outputData = (try? Data(contentsOf: outputURL)) ?? Data()
        let outputText =
            String(data: outputData, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if p.terminationStatus != 0 { throw VNCDriverError.commandFailed(args, p.terminationStatus, outputText) }
    }

    static func recognizeTextLocation(
        matching target: String, in normalizedTopLeftRegion: CGRect?, at path: String
    ) throws -> (location: VNCTextLocation?, fullText: String) {
        let image = try loadCGImage(at: path)
        let result = try recognizeTextMatches(matching: target, in: image)
        let location = VNCOCRGeometry.selectBestMatch(
            from: result.matches, in: normalizedTopLeftRegion, framebufferSize: result.size)
        return (location, result.fullText)
    }

    static func recognizeTextMatches(matching target: String, in image: CGImage) throws
        -> (matches: [RecognizedTextMatch], fullText: String, size: VNCFramebufferSize)
    {
        let request = makeTextRecognitionRequest()
        let handler = VNImageRequestHandler(cgImage: image, orientation: .up, options: [:])
        try handler.perform([request])

        let observations = request.results ?? []
        var lines: [String] = []
        var matches: [RecognizedTextMatch] = []
        let needle = target.trimmingCharacters(in: .whitespacesAndNewlines)

        for observation in observations {
            guard let candidate = observation.topCandidates(1).first else { continue }
            let line = candidate.string
            lines.append(line)
            guard !needle.isEmpty else { continue }

            let trimmedLine = line.trimmingCharacters(in: .whitespacesAndNewlines)
            for range in VNCOCRGeometry.wordRanges(of: needle, in: line) {
                let matchedText = String(line[range])
                // Vision often merges a whole menu bar (for example
                // "Recovery File Edit Utilities Window") into one observation,
                // so query the tight sub-range box rather than clicking the
                // center of the entire line.
                let visionRect: CGRect?
                if let box = try? candidate.boundingBox(for: range) {
                    visionRect = box.boundingBox
                } else if matchedText.caseInsensitiveCompare(trimmedLine) == .orderedSame {
                    visionRect = observation.boundingBox
                } else {
                    visionRect = nil
                }
                guard let visionRect else { continue }
                let normalized = VNCOCRGeometry.normalizedTopLeftRect(fromVisionRect: visionRect)
                matches.append(RecognizedTextMatch(text: matchedText, line: line, normalizedBounds: normalized))
            }
        }

        let size = VNCFramebufferSize(width: image.width, height: image.height)
        return (matches, lines.joined(separator: "\n"), size)
    }

    private static func loadCGImage(at path: String) throws -> CGImage {
        let url = URL(fileURLWithPath: path) as CFURL
        guard let source = CGImageSourceCreateWithURL(url, nil),
            let image = CGImageSourceCreateImageAtIndex(source, 0, nil)
        else {
            throw VNCDriverError.unreadableFramebuffer(path)
        }
        return image
    }

    private static func makeTextRecognitionRequest() -> VNRecognizeTextRequest {
        let request = VNRecognizeTextRequest()
        request.recognitionLevel = .accurate
        request.usesLanguageCorrection = false
        request.recognitionLanguages = ["en-US"]
        return request
    }

    private static func recognizeText(at path: String) throws -> String {
        let request = makeTextRecognitionRequest()
        let handler = VNImageRequestHandler(url: URL(fileURLWithPath: path))
        try handler.perform([request])
        return (request.results ?? []).compactMap { $0.topCandidates(1).first?.string }.joined(separator: "\n")
    }

    private static func normalizeText(_ text: String) -> String {
        text.lowercased().split(whereSeparator: { $0.isWhitespace }).joined(separator: " ")
    }

    private func sleep(seconds: Double) async throws {
        try await Task.sleep(nanoseconds: UInt64(seconds * 1_000_000_000))
    }
}

enum VNCDriverError: Error, CustomStringConvertible {
    case timeout(String)
    case commandFailed([String], Int32, String)
    case unexpectedText(String)
    case invalidSensitiveText
    case outputCaptureFailed
    case unreadableFramebuffer(String)
    case unsupportedVersion(path: String, version: String)

    var description: String {
        switch self {
        case .timeout(let msg): return "VNC driver timeout: \(msg)"
        case .commandFailed(let args, let code, let output):
            let suffix = output.isEmpty ? "" : ": \(output)"
            return "vncdotool \(args.joined(separator: " ")) exited with \(code)\(suffix)"
        case .unexpectedText(let msg): return "VNC terminal check failed: \(msg)"
        case .invalidSensitiveText: return "The sensitive VNC input could not be encoded as UTF-8"
        case .outputCaptureFailed: return "Could not create a private vncdotool output log"
        case .unreadableFramebuffer(let path):
            return "Could not decode captured VNC framebuffer image at '\(path)'"
        case .unsupportedVersion(let path, let version):
            let found = version.isEmpty ? "an unknown version" : "'\(version)'"
            return "'\(path)' is \(found), which takes the VNC password only as a process argument that other "
                + "users can read. Install version 2 or newer: pip3 install 'vncdotool>=2' (needs Python 3.11 or newer)"
        }
    }
}
