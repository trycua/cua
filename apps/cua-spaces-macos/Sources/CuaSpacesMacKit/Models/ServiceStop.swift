// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import Darwin
import Synchronization

/// Passes a login item's stop signal on to the child it runs. A signal can
/// land at any point, also after the handlers are in place and before the
/// child is known: `adopt` then delivers it, so a stop is never lost and the
/// child never outlives it.
public enum ServiceStop {
    // Sequentially consistent, both sides: the handler stores the signal and
    // then reads the child; `adopt` stores the child and then reads the signal.
    private static let child = Atomic<Int32>(0)
    private static let received = Atomic<Int32>(0)

    /// Handles `signals` from here on.
    public static func install(_ signals: [Int32] = [SIGTERM, SIGINT, SIGHUP]) {
        // Before any handler can run (no lazy initialiser inside one).
        _ = child.load(ordering: .sequentiallyConsistent)
        _ = received.load(ordering: .sequentiallyConsistent)
        for s in signals { signal(s) { ServiceStop.deliver($0) } }
    }

    /// Asked to stop.
    public static var requested: Bool { received.load(ordering: .sequentiallyConsistent) != 0 }

    /// The child that gets the signals, the one that already came included.
    public static func adopt(_ pid: pid_t) {
        child.store(pid, ordering: .sequentiallyConsistent)
        let s = received.load(ordering: .sequentiallyConsistent)
        if s != 0, pid > 1 { kill(pid, s) }
    }

    /// The handler (async-signal-safe: two atomics and `kill`).
    static func deliver(_ s: Int32) {
        received.store(s, ordering: .sequentiallyConsistent)
        let pid = child.load(ordering: .sequentiallyConsistent)
        if pid > 1 { kill(pid, s) }
    }

    /// Tests only: as a process that just started.
    static func reset() {
        child.store(0, ordering: .sequentiallyConsistent)
        received.store(0, ordering: .sequentiallyConsistent)
    }
}
