import Foundation
@testable import lume

/// Thread-safe Console sink for capturing `Logger` output scoped via `Logger.$console`.
final class LogCapture: @unchecked Sendable {
    private let lock = NSLock()
    private var entries: [(Console.Stream, String)] = []

    var console: Console {
        Console(
            stdoutIsTerminal: false,
            stderrIsTerminal: false,
            color: false,
            minLevel: { .info },
            write: { [weak self] stream, text in
                self?.record(stream, text)
            }
        )
    }

    private func record(_ stream: Console.Stream, _ text: String) {
        lock.withLock {
            entries.append((stream, text))
        }
    }

    var stdout: String {
        lock.withLock {
            entries.filter { $0.0 == .out }.map(\.1).joined()
        }
    }

    var stderr: String {
        lock.withLock {
            entries.filter { $0.0 == .err }.map(\.1).joined()
        }
    }

    @MainActor
    func capture<T>(_ operation: @MainActor () async throws -> T) async rethrows -> T {
        try await Logger.$levelOverride.withValue(.info) {
            try await Logger.$console.withValue(console) {
                try await operation()
            }
        }
    }
}
