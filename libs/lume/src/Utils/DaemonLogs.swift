import Darwin
import Foundation

/// A daemon log open for reading. The daemon's log grows for as long as it
/// runs, so readers take ranges of it and never load the whole file.
final class LogFile {
    enum OpenError: Error, LocalizedError {
        case notRegular(path: String)
        case io(path: String, code: Int32)

        var errorDescription: String? {
            switch self {
            case .notRegular(let path):
                return "\(path) is not a regular file"
            case .io(let path, let code):
                return "\(path): \(String(cString: strerror(code)))"
            }
        }
    }

    static let chunkSize = 64 << 10

    private let path: String
    private let descriptor: Int32
    private let device: dev_t
    private let inode: ino_t

    /// Opens the file at `path`, or returns nil when there is none. The
    /// installer refuses a symlink as a log path, and so does this. Anything
    /// but a regular file is refused too: opening or reading a FIFO would
    /// block the server.
    init?(path: String) throws {
        let descriptor = open(path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        if descriptor < 0 {
            switch errno {
            case ENOENT: return nil
            case ELOOP: throw OpenError.notRegular(path: path)
            default: throw OpenError.io(path: path, code: errno)
            }
        }
        var info = stat()
        guard fstat(descriptor, &info) == 0, info.st_mode & S_IFMT == S_IFREG else {
            close(descriptor)
            throw OpenError.notRegular(path: path)
        }
        self.path = path
        self.descriptor = descriptor
        device = info.st_dev
        inode = info.st_ino
    }

    deinit { close(descriptor) }

    func size() throws -> UInt64 {
        var info = stat()
        guard fstat(descriptor, &info) == 0 else {
            throw OpenError.io(path: path, code: errno)
        }
        return UInt64(max(0, info.st_size))
    }

    /// Whether `path` still names this file.
    var isCurrent: Bool {
        var info = stat()
        return lstat(path, &info) == 0 && info.st_dev == device && info.st_ino == inode
    }

    /// Up to `count` bytes from `offset`; empty at the end of the file.
    func read(at offset: UInt64, count: Int) throws -> Data {
        var data = Data(count: count)
        let received = data.withUnsafeMutableBytes {
            pread(descriptor, $0.baseAddress, count, off_t(offset))
        }
        guard received >= 0 else { throw OpenError.io(path: path, code: errno) }
        return data.prefix(received)
    }

    /// Passes the bytes from `start` to the current end to `sink`, in chunks,
    /// and returns the offset after them. What is appended meanwhile is left.
    func copy(from start: UInt64, to sink: (Data) throws -> Void) throws -> UInt64 {
        let end = try size()
        var offset = start
        while offset < end {
            let data = try read(at: offset, count: Int(min(end - offset, UInt64(Self.chunkSize))))
            if data.isEmpty { break }
            try sink(data)
            offset += UInt64(data.count)
        }
        return offset
    }

    /// Where the last `lines` lines start (every line when nil), going back at
    /// most `maxBytes` from the end. A line `maxBytes` cuts through is left
    /// out, unless it is the only one.
    func start(ofLast lines: Int?, maxBytes: UInt64 = .max) throws -> UInt64 {
        let end = try size()
        if lines.map({ $0 <= 0 }) ?? false { return end }
        let floor = end > maxBytes ? end - maxBytes : 0
        if lines == nil && floor == 0 { return 0 }

        var firstLine: UInt64?
        var found = 0
        var chunkEnd = end
        while chunkEnd > floor {
            let chunkStart = max(floor, chunkEnd - min(chunkEnd, UInt64(Self.chunkSize)))
            let data = try read(at: chunkStart, count: Int(chunkEnd - chunkStart))
            for (index, byte) in data.enumerated().reversed() where byte == UInt8(ascii: "\n") {
                let next = chunkStart + UInt64(index) + 1
                // The newline that ends the file ends its last line.
                if next == end { continue }
                firstLine = next
                found += 1
                if found == lines { return next }
            }
            chunkEnd = chunkStart
        }
        return floor == 0 ? 0 : firstLine ?? floor
    }
}

/// Reads the daemon's log files for `GET /lume/logs`. The paths come from
/// `LumeChannel` (so `lume-local` reads its own, wherever `LUME_LOCAL_LOG_DIR`
/// put them), and are passed in so the reader can be tested against any
/// directory.
enum DaemonLogs {
    /// The most of each file that one response carries: its end.
    static let maxResponseBytes: UInt64 = 1 << 20

    /// `info` and/or `error`, per `type` (`info`, `error`, or `all`, the
    /// default), each the last `lines` lines of its file when given.
    static func response(
        type: String?,
        lines: Int?,
        infoPath: String,
        errorPath: String,
        maxBytes: UInt64 = maxResponseBytes
    ) -> [String: String] {
        let logType = type?.lowercased() ?? "all"
        var response: [String: String] = [:]

        if logType == "info" || logType == "all" {
            response["info"] =
                read(path: infoPath, lines: lines, maxBytes: maxBytes) ?? "Info log file not found"
        }
        if logType == "error" || logType == "all" {
            response["error"] =
                read(path: errorPath, lines: lines, maxBytes: maxBytes) ?? "Error log file not found"
        }
        return response
    }

    private static func read(path: String, lines: Int?, maxBytes: UInt64) -> String? {
        do {
            guard let file = try LogFile(path: path) else { return nil }
            var content = Data()
            _ = try file.copy(from: try file.start(ofLast: lines, maxBytes: maxBytes)) {
                content.append($0)
            }
            return String(decoding: content, as: UTF8.self)
        } catch {
            return "Error reading log file: \(error.localizedDescription)"
        }
    }
}

/// Follows one log file by path, like `tail -F`: through appends, truncation,
/// replacement by a new file, and removal.
struct LogFollower {
    enum Event: Equatable {
        case appended(Data)
        /// The file was truncated or replaced; what follows is from its start.
        case rotated
        case removed
        case appeared
    }

    let path: String
    private var file: LogFile?
    private var position: UInt64 = 0

    /// Starts `lines` lines before the end of the file, when there is one. The
    /// first `poll` delivers those lines.
    init(path: String, initialLines lines: Int) throws {
        self.path = path
        file = try LogFile(path: path)
        if let file { position = try file.start(ofLast: lines) }
    }

    var exists: Bool { file != nil }

    /// Passes everything that happened since the last call to `handle`.
    mutating func poll(_ handle: (Event) throws -> Void) throws {
        let previous = file
        if let previous {
            if try previous.size() < position {
                position = 0
                try handle(.rotated)
            }
            // Checked before the read, so that what was written to this file
            // before it was replaced is still delivered.
            let isCurrent = previous.isCurrent
            position = try previous.copy(from: position) { try handle(.appended($0)) }
            if isCurrent { return }
        }
        file = try LogFile(path: path)
        position = 0
        guard let file else {
            if previous != nil { try handle(.removed) }
            return
        }
        try handle(previous == nil ? .appeared : .rotated)
        position = try file.copy(from: 0) { try handle(.appended($0)) }
    }
}
