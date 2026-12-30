import ArgumentParser
import Foundation

struct Logs: ParsableCommand {
    static let configuration = CommandConfiguration(
        abstract: "View lume serve logs",
        subcommands: [Info.self, Error.self, All.self],
        defaultSubcommand: All.self
    )

    /// One of the daemon's log files, as the output names it.
    struct Source {
        let name: String
        let path: String

        static var info: Source {
            Source(name: "Info", path: LumeChannel.current.lumeDaemonLogPath())
        }
        static var error: Source {
            Source(name: "Error", path: LumeChannel.current.lumeDaemonErrorLogPath())
        }
    }

    /// Bytes go out as they are in the file, so a character split between two
    /// reads arrives whole.
    typealias Output = (Data) throws -> Void

    private static func standardOutput(_ data: Data) throws {
        try FileHandle.standardOutput.write(contentsOf: data)
    }

    private static func line(_ text: String) -> Data { Data((text + "\n").utf8) }

    static func validate(lines: Int?) throws {
        if let lines, lines < 0 {
            throw ValidationError("--lines must not be negative")
        }
    }

    static func show(_ sources: [Source], lines: Int?, follow: Bool) throws {
        if follow {
            try Self.follow(sources, lines: lines ?? 10)
        } else {
            try write(sources, lines: lines, to: standardOutput)
        }
    }

    /// Writes the last `lines` lines of each source, or all of them.
    static func write(_ sources: [Source], lines: Int?, to output: Output) throws {
        for (index, source) in sources.enumerated() {
            try output(line("\(index > 0 ? "\n" : "")=== \(source.name) Logs ==="))
            let file: LogFile?
            do {
                file = try LogFile(path: source.path)
            } catch {
                try output(line("Error reading log file: \(error.localizedDescription)"))
                continue
            }
            guard let file else {
                try output(line("Log file not found at \(source.path)"))
                continue
            }
            var last: UInt8?
            _ = try file.copy(from: try file.start(ofLast: lines)) {
                last = $0.last
                try output($0)
            }
            if last != UInt8(ascii: "\n") { try output(line("")) }
        }
    }

    private static func follow(_ sources: [Source], lines: Int) throws {
        var followers = try sources.map {
            (source: $0, log: try LogFollower(path: $0.path, initialLines: lines))
        }
        guard followers.contains(where: { $0.log.exists }) else {
            for source in sources {
                try standardOutput(line("Log file not found at \(source.path)"))
            }
            return
        }
        for index in followers.indices {
            let name = followers[index].source.name
            try standardOutput(line("\(index > 0 ? "\n" : "")=== \(name) Logs ==="))
            if followers[index].log.exists {
                try followers[index].log.poll { event in
                    if case .appended(let data) = event { try standardOutput(data) }
                }
            } else {
                try standardOutput(line("Log file not found at \(followers[index].source.path)"))
            }
        }
        try standardOutput(
            line("\nTailing \(sources.count > 1 ? "both log files" : "log file")... Press Ctrl+C to stop"))

        while true {
            Thread.sleep(forTimeInterval: 0.5)
            for index in followers.indices {
                let name = followers[index].source.name
                var isTitled = sources.count == 1
                try followers[index].log.poll { event in
                    switch event {
                    case .appended(let data):
                        if !isTitled {
                            try standardOutput(line("\n--- New \(name) Log Content ---"))
                            isTitled = true
                        }
                        try standardOutput(data)
                    case .rotated:
                        try standardOutput(line("\n[\(name) log was rotated]"))
                    case .removed:
                        try standardOutput(line("\n[\(name) log file was removed]"))
                    case .appeared:
                        try standardOutput(line("\n[\(name) log file appeared]"))
                    }
                }
            }
        }
    }

    // MARK: - Info Logs Subcommand

    struct Info: ParsableCommand {
        static let configuration = CommandConfiguration(
            commandName: "info",
            abstract: "View info logs from the daemon"
        )

        @Option(name: .shortAndLong, help: "Number of lines to display from the end of the file")
        var lines: Int?

        @Flag(name: .shortAndLong, help: "Follow log file continuously (like tail -f)")
        var follow: Bool = false

        func validate() throws { try Logs.validate(lines: lines) }

        func run() throws { try Logs.show([.info], lines: lines, follow: follow) }
    }

    // MARK: - Error Logs Subcommand

    struct Error: ParsableCommand {
        static let configuration = CommandConfiguration(
            commandName: "error",
            abstract: "View error logs from the daemon"
        )

        @Option(name: .shortAndLong, help: "Number of lines to display from the end of the file")
        var lines: Int?

        @Flag(name: .shortAndLong, help: "Follow log file continuously (like tail -f)")
        var follow: Bool = false

        func validate() throws { try Logs.validate(lines: lines) }

        func run() throws { try Logs.show([.error], lines: lines, follow: follow) }
    }

    // MARK: - All Logs Subcommand

    struct All: ParsableCommand {
        static let configuration = CommandConfiguration(
            commandName: "all",
            abstract: "View both info and error logs from the daemon"
        )

        @Option(name: .shortAndLong, help: "Number of lines to display from the end of each file")
        var lines: Int?

        @Flag(name: .shortAndLong, help: "Follow log files continuously (like tail -f)")
        var follow: Bool = false

        func validate() throws { try Logs.validate(lines: lines) }

        func run() throws { try Logs.show([.info, .error], lines: lines, follow: follow) }
    }
}
