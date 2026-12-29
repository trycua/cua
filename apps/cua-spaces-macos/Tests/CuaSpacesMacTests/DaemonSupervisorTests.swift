// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

@testable import CuaSpacesMacKit
import Foundation
import Testing

/// This app's daemon lifecycle: `cua daemon start` bounded and its outcome
/// read, and the restart backoff. A stand-in `cua` script; no daemon runs.
@Suite struct DaemonSupervisorTests {
    /// A throwaway executable `cua` running `body`.
    func fakeCua(_ body: String) throws -> String {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("cua-supervisor-\(UUID().uuidString)/Cua Spaces.app/Contents/MacOS")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let path = dir.appendingPathComponent("cua").path
        try "#!/bin/sh\n\(body)\n".write(toFile: path, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: path)
        return path
    }

    @Test func aBundleWithoutCuaHasNoSupervisor() {
        #expect(DaemonSupervisor(bundledCua: "/nonexistent/Cua Spaces.app/Contents/MacOS/cua") == nil)
    }

    @Test func startRunsDaemonStartAndReadsItsOutcome() throws {
        let ok = try #require(DaemonSupervisor(bundledCua: try fakeCua(
            #"[ "$1 $2" = "daemon start" ] && [ "$CUA_DAEMON_STARTED_BY" = app ] && echo "cua daemon started (pid 1)""#)))
        #expect(ok.start() == nil)
        let failing = try #require(DaemonSupervisor(bundledCua: try fakeCua("echo 'the daemon did not start within 10 s' >&2; exit 1")))
        #expect(failing.start() == "the daemon did not start within 10 s")
        let hung = try #require(DaemonSupervisor(bundledCua: try fakeCua("exec sleep 30")))
        #expect(hung.start(timeout: 1) == "`cua daemon start` did not finish in 1 s")
    }

    @Test func onlyAProcessRunningFromThisBundleIsItsOwnDaemon() throws {
        let supervisor = try #require(DaemonSupervisor(bundledCua: try fakeCua("exit 0")))
        #expect(supervisor.bundle.hasSuffix("/Cua Spaces.app"))
        // This test process runs from its own bundle, not the fake app's.
        #expect(!supervisor.isOwn(pid: UInt32(getpid())))
        #expect(!supervisor.isOwn(pid: 0))
    }

    /// Another app's daemon of the same or a newer version, which this
    /// connection uses, stopped answering and `cua daemon start` kept it:
    /// no "started again" reconnect every interval, a failure that backs off.
    @Test func aStartThatKeepsTheOtherAppsDaemonInUseDoesNotReconnect() async throws {
        let supervisor = try #require(DaemonSupervisor(bundledCua: try fakeCua("exit 0")))
        let home = FileManager.default.temporaryDirectory.appendingPathComponent("cua-home-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: home) }
        // This test process: alive, and not the fake app's own daemon.
        try Data(#"{"pid":\#(getpid())}"#.utf8).write(to: home.appendingPathComponent("daemon.json"))
        supervisor.homeOverride = home
        let counts = Counts()
        let task = supervisor.supervise(
            interval: .milliseconds(10),
            isUp: { false },
            report: { _ in },
            restarted: { counts.add(reconnect: true) },
            start: { counts.add(reconnect: false); return nil },
            daemonPid: { nil },
            accepted: { UInt32(getpid()) })
        try await Task.sleep(for: .milliseconds(300))
        task.cancel()
        // One start after 10 ms, the next only after the 2 s backoff.
        #expect(counts.value == (starts: 1, reconnects: 0))

        // A different daemon than the one in use (this app's is gone and the
        // other app's runs): the start keeps it and the app connects to it.
        let again = Counts()
        let task2 = supervisor.supervise(
            interval: .milliseconds(10),
            isUp: { again.value.reconnects > 0 },
            report: { _ in },
            restarted: { again.add(reconnect: true) },
            start: { again.add(reconnect: false); return nil },
            daemonPid: { nil },
            accepted: { 1 })
        // The reconnect runs on the main actor, which other suites share.
        for _ in 0..<500 where again.value.reconnects == 0 { try await Task.sleep(for: .milliseconds(10)) }
        try await Task.sleep(for: .milliseconds(100))
        task2.cancel()
        #expect(again.value == (starts: 1, reconnects: 1))
    }

    /// A stand-in `cua daemon start` with cua-daemon's rule: it replaces
    /// (kills) the running daemon unless `CUA_DAEMON_KEEP` names it.
    func ruleCua(home: URL, log: String) throws -> String {
        try fakeCua(#"""
            echo "keep=$CUA_DAEMON_KEEP" >> '\#(log)'
            f='\#(home.appendingPathComponent("daemon.json").path)'
            pid=$(sed -n 's/.*"pid":\([0-9]*\).*/\1/p' "$f" 2>/dev/null)
            [ -n "$pid" ] || exit 0
            case ":$CUA_DAEMON_KEEP:" in *:/bin/sleep:*) echo "using it" ;; *) kill $pid; rm -f "$f"; echo "replacing" ;; esac
            """#)
    }

    /// Another app's daemon: `/bin/sleep`, named in `home`'s `daemon.json`.
    func otherDaemon(home: URL) throws -> Process {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/bin/sleep")
        p.arguments = ["30"]
        try p.run()
        try Data(#"{"pid":\#(p.processIdentifier)}"#.utf8).write(to: home.appendingPathComponent("daemon.json"))
        return p
    }

    /// An older app restarts its own daemon whenever it is replaced: it is
    /// replaced once, then kept when it comes back (`CUA_DAEMON_KEEP`), and
    /// the app says so; nothing is remembered in the normal cases.
    @Test func anotherAppsDaemonIsReplacedOnceThenKept() throws {
        let home = FileManager.default.temporaryDirectory.appendingPathComponent("cua-home-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: home) }
        let log = home.appendingPathComponent("cua.log").path
        let supervisor = try #require(DaemonSupervisor(bundledCua: try ruleCua(home: home, log: log)))
        supervisor.homeOverride = home
        let published = Published()
        supervisor.publishKeep = { published.set($0) }

        // Nothing runs: nothing remembered.
        #expect(supervisor.start() == nil)
        #expect(published.value == nil)

        // Replaced once.
        let first = try otherDaemon(home: home)
        #expect(supervisor.start() == nil)
        first.waitUntilExit()
        #expect(published.value == "/bin/sleep")
        // Its app starts it again: kept, every time after.
        let back = try otherDaemon(home: home)
        defer { back.terminate() }
        #expect(supervisor.start() == nil)
        #expect(supervisor.start() == nil)
        #expect(back.isRunning)
        let lines = try String(contentsOfFile: log, encoding: .utf8).split(separator: "\n").map(String.init)
        #expect(lines == ["keep=", "keep=", "keep=/bin/sleep", "keep=/bin/sleep"])
        // And the app says so.
        #expect(supervisor.yieldsTo(pid: UInt32(back.processIdentifier)) == "/bin/sleep")
        #expect(supervisor.yieldsTo(pid: UInt32(getpid())) == nil)
        let notice = DaemonSupervisor.yieldNotice(executable: "/Applications/Cua Spaces.app/Contents/MacOS/cua", version: "0.4.0")
        #expect(notice.hasPrefix("Another Cua Spaces app (/Applications/Cua Spaces.app, cua 0.4.0) is running and keeps starting its own background service"))
        #expect(notice.contains("Quit the other app, then reopen Cua Spaces"))
    }

    final class Published: @unchecked Sendable {
        private let lock = NSLock()
        private var list: String?
        func set(_ v: String) { lock.withLock { list = v } }
        var value: String? { lock.withLock { list } }
    }

    final class Counts: @unchecked Sendable {
        private let lock = NSLock()
        private var starts = 0
        private var reconnects = 0
        func add(reconnect: Bool) {
            lock.lock()
            if reconnect { reconnects += 1 } else { starts += 1 }
            lock.unlock()
        }
        var value: (starts: Int, reconnects: Int) {
            lock.lock()
            defer { lock.unlock() }
            return (starts, reconnects)
        }
    }

    /// Copies `/bin/sleep` and ad-hoc re-signs it so macOS executes the copy
    /// from its temporary bundle path (keeping `proc_pidpath` inside the fake
    /// bundle) instead of rejecting the copied platform binary's signature.
    func copySleepBinary(to path: String) throws {
        try FileManager.default.copyItem(atPath: "/bin/sleep", toPath: path)
        let sign = Process()
        sign.executableURL = URL(fileURLWithPath: "/usr/bin/codesign")
        sign.arguments = ["-f", "-s", "-", path]
        sign.standardOutput = FileHandle.nullDevice
        sign.standardError = FileHandle.nullDevice
        try sign.run()
        sign.waitUntilExit()
        #expect(sign.terminationStatus == 0)
    }

    /// A fake app bundle (symlinks resolved, as a process's executable
    /// path is) whose `cua` keeps one daemon in `home`: `daemon start`
    /// starts its `cuad` (a copy of `/bin/sleep`) unless one runs, `daemon
    /// stop` kills it.
    func lifecycleBundle(home: URL) throws -> (cua: String, daemon: String) {
        // `realpath`, not `resolvingSymlinksInPath` (which drops `/private`).
        let tmp = try #require(realpath(FileManager.default.temporaryDirectory.path, nil))
        defer { free(tmp) }
        let macos = URL(fileURLWithPath: String(cString: tmp))
            .appendingPathComponent("cua-supervisor-\(UUID().uuidString)/Cua Spaces.app/Contents/MacOS")
        try FileManager.default.createDirectory(at: macos, withIntermediateDirectories: true)
        let daemon = macos.appendingPathComponent("cuad").path
        try copySleepBinary(to: daemon)
        let file = home.appendingPathComponent("daemon.json").path
        let cua = macos.appendingPathComponent("cua").path
        try #"""
            #!/bin/sh
            f='\#(file)'
            pid=$(sed -n 's/.*"pid":\([0-9]*\).*/\1/p' "$f" 2>/dev/null)
            case "$1 $2" in
            "daemon stop") [ -n "$pid" ] && kill $pid; rm -f "$f" ;;
            "daemon start")
              if [ -n "$pid" ] && kill -0 $pid 2>/dev/null; then echo "cua daemon already running (pid $pid)"; exit 0; fi
              '\#(daemon)' 30 >/dev/null 2>&1 &
              echo "{\"pid\":$!}" > "$f"
              echo "cua daemon started (pid $!)" ;;
            esac
            """#.write(toFile: cua, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: cua)
        return (cua, daemon)
    }

    /// After an update relaunched the app, or a quit and reopen, this app's
    /// daemon from the earlier launch still runs, and macOS decides Local
    /// Network for it in the name of that launch, which is gone (blocked
    /// whatever System Settings says): it is started again, so this launch
    /// is responsible for it. This launch's own daemon is kept.
    @Test func aDaemonFromAnEarlierLaunchIsStartedAgain() throws {
        let home = FileManager.default.temporaryDirectory.appendingPathComponent("cua-home-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: home) }
        let bundle = try lifecycleBundle(home: home)
        let supervisor = try #require(DaemonSupervisor(bundledCua: bundle.cua))
        supervisor.homeOverride = home

        // The app before the update (or before the quit) started it.
        let old = Process()
        old.executableURL = URL(fileURLWithPath: bundle.daemon)
        old.arguments = ["30"]
        try old.run()
        defer { if old.isRunning { old.terminate() } }
        try Data(#"{"pid":\#(old.processIdentifier)}"#.utf8).write(to: home.appendingPathComponent("daemon.json"))
        #expect(supervisor.isOwn(pid: UInt32(old.processIdentifier)))
        // macOS holds the gone launch (99999) responsible for it, this
        // launch (4242) for this app and what it starts.
        let oldPid = old.processIdentifier
        supervisor.responsiblePid = { $0 == oldPid ? 99_999 : 4242 }
        #expect(supervisor.orphaned()?.pid == oldPid)

        #expect(supervisor.start() == nil)
        old.waitUntilExit()
        let now = try #require(DaemonSupervisor.runningPid(cuaHome: home))
        defer { kill(now, SIGTERM) }
        #expect(now != oldPid)
        #expect(kill(now, 0) == 0)
        #expect(supervisor.orphaned() == nil)

        // This launch's daemon: kept, not started again.
        #expect(supervisor.start() == nil)
        #expect(DaemonSupervisor.runningPid(cuaHome: home) == now)
        #expect(kill(now, 0) == 0)

        // The launch that started it exited: macOS names the daemon itself.
        supervisor.responsiblePid = { $0 == now ? now : 4242 }
        #expect(supervisor.orphaned()?.pid == now)

        // Another live process of this app answers for it (its service
        // helper): kept.
        let helper = Process()
        helper.executableURL = URL(fileURLWithPath: bundle.daemon)
        helper.arguments = ["30"]
        try helper.run()
        defer { helper.terminate() }
        let helperPid = helper.processIdentifier
        supervisor.responsiblePid = { $0 == now ? helperPid : 4242 }
        #expect(supervisor.orphaned() == nil)

        // Unknown responsibility: kept (never a restart on a guess).
        supervisor.responsiblePid = { _ in nil }
        #expect(supervisor.orphaned() == nil)
    }

    /// The live lookup: a process this one starts inherits who macOS holds
    /// responsible for this one (as the daemon the app starts does).
    @Test func aChildHasItsParentsResponsibleProcess() throws {
        let child = Process()
        child.executableURL = URL(fileURLWithPath: "/bin/sleep")
        child.arguments = ["5"]
        try child.run()
        defer { child.terminate() }
        let mine = try #require(DaemonSupervisor.liveResponsiblePid(getpid()))
        #expect(DaemonSupervisor.liveResponsiblePid(child.processIdentifier) == mine)
    }

    @Test func restartsBackOffToAMinute() {
        #expect(DaemonSupervisor.backoff(1) == .seconds(2))
        #expect(DaemonSupervisor.backoff(2) == .seconds(4))
        #expect(DaemonSupervisor.backoff(5) == .seconds(32))
        #expect(DaemonSupervisor.backoff(6) == .seconds(60))
        #expect(DaemonSupervisor.backoff(40) == .seconds(60))
    }

    /// Concurrent callers (for example the supervision loop and a stale-list
    /// reconnect) share one in-flight `cua daemon start` instead of launching
    /// overlapping children.
    @Test func concurrentStartsCoalesceIntoOneProcess() throws {
        let home = FileManager.default.temporaryDirectory.appendingPathComponent("cua-home-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: home) }
        let log = home.appendingPathComponent("starts.log").path
        let cua = try fakeCua(#"""
            echo "run $$" >> '\#(log)'
            sleep 0.4
            echo "cua daemon started (pid 123)"
            """#)
        let supervisor = try #require(DaemonSupervisor(bundledCua: cua))
        supervisor.homeOverride = home

        let group = DispatchGroup()
        let outLock = NSLock()
        var results: [String?] = []
        for _ in 0..<3 {
            group.enter()
            DispatchQueue.global().async {
                let r = supervisor.start(timeout: 10)
                outLock.withLock { results.append(r) }
                group.leave()
            }
        }
        #expect(group.wait(timeout: .now() + 15) == .success)
        #expect(results == [nil, nil, nil])
        let lines = try String(contentsOfFile: log, encoding: .utf8).split(separator: "\n")
        #expect(lines.count == 1, "expected 1 launch, got \(lines.count)")
    }

    /// While the watched daemon process is still alive (merely slow or
    /// `SIGSTOP`ped), `supervise` must not launch `cua daemon start`; once it
    /// actually exits, `supervise` restarts it promptly.
    @Test func superviseDoesNotStartWhileDaemonIsAliveAndStalled() async throws {
        let supervisor = try #require(DaemonSupervisor(bundledCua: "/bin/sh"))
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/bin/sleep")
        proc.arguments = ["60"]
        try proc.run()
        let pid = proc.processIdentifier
        defer {
            _ = kill(pid, SIGCONT)
            if proc.isRunning { proc.terminate() }
        }
        final class State: @unchecked Sendable {
            let lock = NSLock()
            var up = false
            var probes = 0
            var starts = 0
            var watched: Int32?
        }
        let state = State()
        let task = supervisor.supervise(
            interval: .milliseconds(20),
            isUp: {
                state.lock.withLock {
                    state.probes += 1
                    return state.up
                }
            },
            report: { _ in },
            start: {
                state.lock.withLock { state.starts += 1 }
                return nil
            },
            daemonPid: { proc.isRunning ? pid : nil },
            watching: { p in state.lock.withLock { state.watched = p } })
        defer { task.cancel() }

        for _ in 0..<200 where state.lock.withLock({ state.watched }) != pid {
            try await Task.sleep(for: .milliseconds(10))
        }
        // Freeze the daemon and wait through the first failed probe.
        #expect(kill(pid, SIGSTOP) == 0)
        for _ in 0..<200 where state.lock.withLock({ state.probes }) == 0 {
            try await Task.sleep(for: .milliseconds(10))
        }
        try await Task.sleep(for: .milliseconds(150))
        #expect(state.lock.withLock { state.starts } == 0, "must not launch while daemon is alive")

        // Resume and kill it: exit wakes supervision and triggers one start.
        _ = kill(pid, SIGCONT)
        proc.terminate()
        proc.waitUntilExit()
        for _ in 0..<500 where state.lock.withLock({ state.starts }) == 0 {
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(state.lock.withLock { state.starts } >= 1)
    }

    @Test func stopAndTimedOutRunEscalateToSigkill() throws {
        let home = FileManager.default.temporaryDirectory.appendingPathComponent("cua-home-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: home) }
        let pidFile = home.appendingPathComponent("launcher.pid").path
        let cua = try fakeCua(#"""
            trap '' TERM
            echo "$$" > '\#(pidFile)'
            while :; do sleep 1; done
            """#)
        let supervisor = try #require(DaemonSupervisor(bundledCua: cua))
        supervisor.homeOverride = home
        let err = supervisor.start(timeout: 1.5)
        #expect(err == "`cua daemon start` did not finish in 1 s")
        let pidText = try String(contentsOfFile: pidFile, encoding: .utf8).trimmingCharacters(in: .whitespacesAndNewlines)
        let pid = try #require(Int32(pidText))
        #expect(!DaemonSupervisor.isAlive(pid), "timed-out launcher ignoring SIGTERM must be killed")
    }

    /// Even if `cua daemon stop` deletes `daemon.json` while this bundle's
    /// daemon is still alive (or stalled), `restart()` still kills the old pid
    /// it snapshotted before starting a new daemon.
    @Test func restartKillsOwnDaemonEvenIfDaemonJsonIsRemovedBeforeExit() throws {
        let home = FileManager.default.temporaryDirectory.appendingPathComponent("cua-home-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: home) }
        let tmp = try #require(realpath(FileManager.default.temporaryDirectory.path, nil))
        defer { free(tmp) }
        let macos = URL(fileURLWithPath: String(cString: tmp))
            .appendingPathComponent("cua-supervisor-\(UUID().uuidString)/Cua Spaces.app/Contents/MacOS")
        try FileManager.default.createDirectory(at: macos, withIntermediateDirectories: true)
        let daemon = macos.appendingPathComponent("cuad").path
        try copySleepBinary(to: daemon)
        let file = home.appendingPathComponent("daemon.json").path
        let cua = macos.appendingPathComponent("cua").path
        try #"""
            #!/bin/sh
            f='\#(file)'
            case "$1 $2" in
            "daemon stop") rm -f "$f"; exit 0 ;;
            "daemon start")
              '\#(daemon)' 30 >/dev/null 2>&1 &
              echo "{\"pid\":$!}" > "$f"
              echo "cua daemon started (pid $!)" ;;
            esac
            """#.write(toFile: cua, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: cua)
        let supervisor = try #require(DaemonSupervisor(bundledCua: cua))
        supervisor.homeOverride = home

        let old = Process()
        old.executableURL = URL(fileURLWithPath: daemon)
        old.arguments = ["30"]
        try old.run()
        defer { if old.isRunning { old.terminate() } }
        let oldPid = old.processIdentifier
        try Data(#"{"pid":\#(oldPid)}"#.utf8).write(to: URL(fileURLWithPath: file))
        #expect(supervisor.hasLiveOwnDaemon())

        #expect(supervisor.restart(timeout: 15) == nil)
        #expect(!DaemonSupervisor.isAlive(oldPid), "old own daemon must be stopped")
        old.waitUntilExit()
        let now = try #require(DaemonSupervisor.runningPid(cuaHome: home))
        defer { _ = DaemonSupervisor.stop(pid: now, verify: { supervisor.isOwn(pid: UInt32($0)) }) }
        #expect(now != oldPid)
        #expect(DaemonSupervisor.isAlive(now))
    }

    @Test func stopRefusesInvalidPidsAndFailedPredicate() throws {
        var predicateCalls = 0
        for bad: Int32 in [-1, 0, 1, getpid()] {
            #expect(!DaemonSupervisor.stop(pid: bad, grace: 0.1) { _ in
                predicateCalls += 1
                return true
            })
        }
        #expect(predicateCalls == 0, "predicate must not run for invalid/self pids")

        // Failed predicate before SIGTERM leaves the process untouched.
        let sleeper = Process()
        sleeper.executableURL = URL(fileURLWithPath: "/bin/sleep")
        sleeper.arguments = ["30"]
        try sleeper.run()
        defer { if sleeper.isRunning { sleeper.terminate(); sleeper.waitUntilExit() } }
        let sleepPid = sleeper.processIdentifier
        #expect(!DaemonSupervisor.stop(pid: sleepPid, grace: 0.2) { _ in false })
        #expect(DaemonSupervisor.isAlive(sleepPid))

        // Predicate passing before SIGTERM but failing before SIGKILL aborts
        // escalation so a recycled/changed process is never SIGKILLed.
        let stubborn = Process()
        stubborn.executableURL = URL(fileURLWithPath: "/bin/sh")
        stubborn.arguments = ["-c", "trap '' TERM; while :; do sleep 1; done"]
        try stubborn.run()
        let stubbornPid = stubborn.processIdentifier
        defer {
            _ = DaemonSupervisor.stop(pid: stubbornPid, grace: 1) { _ in true }
            stubborn.waitUntilExit()
        }
        Thread.sleep(forTimeInterval: 0.15)
        var calls = 0
        let stopped = DaemonSupervisor.stop(pid: stubbornPid, grace: 0.25) { _ in
            calls += 1
            return calls == 1
        }
        #expect(!stopped)
        #expect(calls == 2, "must re-check predicate before both SIGTERM and SIGKILL")
        #expect(DaemonSupervisor.isAlive(stubbornPid))
    }

    @Test func jsonPidParsingRejectsOverflowBoolFloatAndInit() throws {
        let home = FileManager.default.temporaryDirectory.appendingPathComponent("cua-json-pid-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: home) }
        let disc = home.appendingPathComponent("daemon.json")

        for bad in [
            #"{"pid":0}"#,
            #"{"pid":1}"#,
            #"{"pid":-5}"#,
            #"{"pid":2147483648}"#,
            #"{"pid":4294967297}"#,
            #"{"pid":9223372036854775808}"#,
            #"{"pid":18446744073709551618}"#,
            #"{"pid":true}"#,
            #"{"pid":false}"#,
            #"{"pid":42.5}"#,
            #"{"pid":42.0}"#,
            #"{"pid":"42"}"#,
        ] {
            try Data(bad.utf8).write(to: disc)
            #expect(DaemonSupervisor.runningPid(cuaHome: home) == nil, "should reject \(bad)")
            #expect(DaemonSupervisor.daemonPids(cuaHome: home).isEmpty, "should reject \(bad)")
        }

        try Data(#"{"pid":2}"#.utf8).write(to: disc)
        #expect(DaemonSupervisor.runningPid(cuaHome: home) == 2)
        try Data(#"{"pid":2147483647}"#.utf8).write(to: disc)
        #expect(DaemonSupervisor.runningPid(cuaHome: home) == Int32.max)
        #expect(DaemonSupervisor.daemonPids(cuaHome: home) == [Int32.max])

        try "1\n".write(to: home.appendingPathComponent("daemon.starting"), atomically: true, encoding: .utf8)
        #expect(DaemonSupervisor.daemonPids(cuaHome: home) == [Int32.max])
        try "1\n".write(to: home.appendingPathComponent("daemon.lock"), atomically: true, encoding: .utf8)
        #expect(DaemonSupervisor.lockedPid(cuaHome: home) == nil)
        try "4242\n".write(to: home.appendingPathComponent("daemon.lock"), atomically: true, encoding: .utf8)
        #expect(DaemonSupervisor.lockedPid(cuaHome: home) == 4242)
    }

    @Test func superviseAdoptsLiveOwnDaemonOnFailuresInsteadOfRestarting() async throws {
        let home = FileManager.default.temporaryDirectory.appendingPathComponent("cua-adopt-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: home) }
        let bundle = try lifecycleBundle(home: home)
        let supervisor = try #require(DaemonSupervisor(bundledCua: bundle.cua))
        supervisor.homeOverride = home
        let mine = getpid()
        supervisor.responsiblePid = { _ in mine }

        let daemon = Process()
        daemon.executableURL = URL(fileURLWithPath: bundle.daemon)
        daemon.arguments = ["60"]
        try daemon.run()
        let daemonPid = daemon.processIdentifier
        defer {
            if daemon.isRunning { daemon.terminate() }
            daemon.waitUntilExit()
        }
        #expect(supervisor.isOwn(pid: UInt32(daemonPid)))

        final class State: @unchecked Sendable {
            let lock = NSLock()
            var exposePid = false
            var up = false
            var starts = 0
            var reconnects = 0
            var watched: [Int32] = []
        }
        let state = State()
        let task = supervisor.supervise(
            interval: .milliseconds(20),
            isUp: { state.lock.withLock { state.up } },
            report: { _ in },
            restarted: {
                state.lock.withLock {
                    state.reconnects += 1
                    state.up = true
                }
            },
            start: {
                // First failure leaves `failures = 1` and `watchedPid = nil`,
                // while this app's own daemon is now live and recorded.
                let first = state.lock.withLock { () -> Bool in
                    state.starts += 1
                    state.exposePid = true
                    return state.starts == 1
                }
                if first {
                    try? Data(#"{"pid":\#(daemonPid)}"#.utf8)
                        .write(to: home.appendingPathComponent("daemon.json"))
                    return "still starting"
                }
                return nil
            },
            watching: { pid in state.lock.withLock { state.watched.append(pid) } })
        defer { task.cancel() }

        // Wait for the backoff(1) = 2 s tick to adopt and watch `daemonPid`.
        for _ in 0..<600 where state.lock.withLock({ !state.watched.contains(daemonPid) }) {
            try await Task.sleep(for: .milliseconds(10))
        }
        for _ in 0..<200 where state.lock.withLock({ state.reconnects == 0 }) {
            try await Task.sleep(for: .milliseconds(10))
        }
        let snap = state.lock.withLock { (state.starts, state.reconnects, state.watched) }
        #expect(snap.0 == 1, "must adopt live own daemon instead of calling start again (got \(snap.0))")
        #expect(snap.1 >= 1, "must reconnect when adopting live own daemon")
        #expect(snap.2.contains(daemonPid))
    }
}
