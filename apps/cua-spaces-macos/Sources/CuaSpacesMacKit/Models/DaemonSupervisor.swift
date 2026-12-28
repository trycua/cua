// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import CuaSpacesFFI
import Darwin
import Foundation

/// This app's own `cua daemon`: the bundled `cua`'s build. The Keyvault, the
/// persistent-agent supervisor, Cua Volume and host Spaces live only in the
/// daemon, so the app starts it at launch, has it replace a daemon of
/// another build (another app's older one, or its own from before an
/// update; another app's of the same or a newer version is used), and
/// starts it again when it dies. `cua daemon start` does the work: it
/// starts a daemon that survives the app (as the Tauri app's does), replaces
/// a stranger, and does nothing when this build's already runs.
///
/// Another app's daemon is replaced at most once per session: an older app
/// (an installed release) starts its own again, and replacing it each time
/// would only take turns with it. Its executable then goes in
/// `CUA_DAEMON_KEEP`, so `cua daemon start` and the SDK keep and use that
/// daemon when it comes back, and the app says so (`yieldNotice`).
public final class DaemonSupervisor: @unchecked Sendable {
    /// `CUA_DAEMON_KEEP` (cua-daemon's `identity::KEEP_ENV`): other apps'
    /// daemon executables this app replaced once.
    public static let keepEnv = "CUA_DAEMON_KEEP"

    /// Shared result for concurrent `start()` callers (single-flight so the app
    /// never launches overlapping `cua daemon start` processes).
    private final class StartAttempt {
        var done = false
        var result: String?
    }

    /// An in-flight child `cua` process together with identity fields captured
    /// at spawn so a concurrent cancel never signals a recycled PID.
    private struct ActiveProcess {
        let process: Process
        let pid: Int32
        let startTime: (UInt64, UInt64)?
        let mustBeOwn: Bool
    }

    /// Serializes `start`, `restart`, and `stopForQuit` and coalesces
    /// overlapping `start` calls into one `cua daemon start` child.
    private let opCondition = NSCondition()
    private var currentStart: StartAttempt?
    private var startCancelled = false
    private var exclusiveActive = false
    private var activeProcess: ActiveProcess?

    private func isStartCancelled() -> Bool {
        opCondition.lock()
        let cancelled = startCancelled
        opCondition.unlock()
        return cancelled
    }

    private func isActiveChild(_ active: ActiveProcess, pid: Int32) -> Bool {
        guard active.process.isRunning, active.process.processIdentifier == pid,
              let info = Self.bsdInfo(pid),
              info.pbi_status != UInt32(SZOMB),
              info.pbi_ppid == UInt32(getpid()) else { return false }
        if let startTime = active.startTime,
           (info.pbi_start_tvsec, info.pbi_start_tvusec) != startTime {
            return false
        }
        if active.mustBeOwn && !isOwn(pid: UInt32(pid)) {
            return false
        }
        return true
    }

    @discardableResult
    private func stopActive(_ active: ActiveProcess, grace: TimeInterval) -> Bool {
        guard active.process.isRunning else { return true }
        return Self.stop(pid: active.pid, grace: grace) { pid in
            self.isActiveChild(active, pid: pid)
        }
    }

    /// Runs `body` exclusively against `start`, `restart`, and `stopForQuit`.
    /// When `cancelInFlightStart` is true, any in-flight `cua daemon start`
    /// child is terminated so Quit or an explicit restart is not blocked.
    private func withExclusive<T>(cancelInFlightStart: Bool, _ body: () -> T) -> T {
        opCondition.lock()
        while exclusiveActive {
            opCondition.wait()
        }
        exclusiveActive = true
        if cancelInFlightStart && currentStart != nil {
            startCancelled = true
        }
        var stoppedProcess: Process?
        while currentStart != nil {
            if cancelInFlightStart, let active = activeProcess,
               active.process.isRunning, active.pid > 1,
               active.process !== stoppedProcess {
                stoppedProcess = active.process
                opCondition.unlock()
                _ = stopActive(active, grace: 2)
                opCondition.lock()
            } else {
                opCondition.wait()
            }
        }
        startCancelled = false
        opCondition.unlock()
        defer {
            opCondition.lock()
            exclusiveActive = false
            opCondition.broadcast()
            opCondition.unlock()
        }
        return body()
    }

    /// Set while the app quits for good (`BackgroundService`): the daemon is
    /// stopped and must not be started again by the supervision loop.
    private let stopLock = NSLock()
    private var stopping = false
    var isStopping: Bool { stopLock.withLock { stopping } }
    func stopSupervising() { stopLock.withLock { stopping = true } }
    func resumeSupervising() { stopLock.withLock { stopping = false } }

    /// Stops this app's daemon for Quit: cancels any in-flight `cua daemon
    /// start`, runs `cua daemon stop` (bounded), then kills what of this
    /// bundle's is still alive (confirming exit). `nil` when none runs
    /// afterwards, else why not.
    public func stopForQuit(runner: CommandRunning = ProcessRunner()) -> String? {
        stopSupervising()
        return withExclusive(cancelInFlightStart: true) {
            let before = ownLivePids()
            let r = runner.run(cua, ["daemon", "stop"], timeout: 12)
            let all = before.union(ownLivePids())
            var remaining: [Int32] = []
            for pid in all.sorted() where Self.isAlive(pid) && isOwn(pid: UInt32(pid)) {
                if !Self.stop(pid: pid, verify: { self.isOwn(pid: UInt32($0)) })
                    && Self.isAlive(pid) && isOwn(pid: UInt32(pid)) {
                    remaining.append(pid)
                }
            }
            if r.timedOut { return "`cua daemon stop` did not finish" }
            if !remaining.isEmpty {
                return "this app's cua daemon (pid \(remaining.map(String.init).joined(separator: ", "))) did not exit"
            }
            return nil
        }
    }

    /// The bundled `cua`.
    public let cua: String
    private let lock = NSLock()
    /// Other apps' daemon executables (symlinks resolved) this app
    /// replaced, once each.
    private var replaced: [String] = []
    /// Sets the keep list where `cua daemon start` and the SDK read it
    /// (this process's environment; tests replace it).
    var publishKeep: (String) -> Void = { setenv(DaemonSupervisor.keepEnv, $0, 1) }
    /// This app's bundle (`<App>.app`, holding `Contents/MacOS/cua`).
    public let bundle: String

    /// `nil` when the bundle has no executable `cua` (a bare build).
    public init?(bundledCua: String) {
        guard FileManager.default.isExecutableFile(atPath: bundledCua) else { return nil }
        cua = bundledCua
        // <App>.app/Contents/MacOS/cua -> <App>.app
        bundle = URL(fileURLWithPath: bundledCua).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent().path
    }

    /// Whether the daemon `pid` is this app's own: its executable is in
    /// this bundle (the core's rule, `appAboutRestartDaemon`, which the
    /// refresh after an update used too). Which build it runs is the
    /// daemon identity's business: `cua daemon start` replaces one from
    /// before an update.
    public func isOwn(pid: UInt32) -> Bool {
        appAboutRestartDaemon(check: AppDaemonCheck(
            daemonExe: UpdateRefresh.executablePath(Int32(bitPattern: pid)), bundle: bundle))
    }

    /// Runs `cua daemon start`, bounded by `timeout`: `nil` when this app's
    /// daemon runs afterwards, else why not. Replacing a daemon of another
    /// build waits up to 30 s for it to stop (one with Spaces running takes
    /// that long), then up to 10 s for this build's to start.
    ///
    /// Another app's daemon it replaced is remembered, so that daemon is kept
    /// when its app starts it again (`CUA_DAEMON_KEEP`).
    ///
    /// This app's daemon that an earlier launch of this app started (before
    /// a quit and reopen, or before an update relaunched it) is started
    /// again (`orphaned`): macOS decides Local Network for it in the name of
    /// that launch, which is gone, so every connect to this Mac's macOS VMs
    /// fails with "No route to host" whatever System Settings says.
    public func start(timeout: TimeInterval = 60) -> String? {
        if isStopping { return "Cua Spaces is quitting" }
        opCondition.lock()
        while exclusiveActive {
            opCondition.wait()
        }
        if isStopping {
            opCondition.unlock()
            return "Cua Spaces is quitting"
        }
        if let inflight = currentStart {
            while !inflight.done {
                opCondition.wait()
            }
            let result = inflight.result
            opCondition.unlock()
            return result
        }
        let attempt = StartAttempt()
        startCancelled = false
        currentStart = attempt
        opCondition.unlock()

        let result = startUnlocked(timeout: timeout)

        opCondition.lock()
        attempt.result = result
        attempt.done = true
        if currentStart === attempt {
            currentStart = nil
            startCancelled = false
        }
        opCondition.broadcast()
        opCondition.unlock()
        return result
    }

    private func startUnlocked(timeout: TimeInterval) -> String? {
        if isStopping || isStartCancelled() {
            return isStopping ? "Cua Spaces is quitting" : "cancelled"
        }
        let error = startOnce(timeout: timeout)
        if isStopping || isStartCancelled() {
            return isStopping ? "Cua Spaces is quitting" : "cancelled"
        }
        guard error == nil, let orphan = orphaned() else { return error }
        NSLog("Cua Spaces: the cua daemon (pid %d) belongs to an earlier launch of this app (macOS holds pid %d responsible); starting it again",
              orphan.pid, orphan.responsible)
        guard stopOwn() else {
            return "the previous cua daemon (pid \(orphan.pid)) did not exit; not starting another"
        }
        if isStopping || isStartCancelled() {
            return isStopping ? "Cua Spaces is quitting" : "cancelled"
        }
        return startOnce(timeout: timeout)
    }

    /// Whether this app's own daemon for this launch (not an orphaned daemon
    /// from an earlier launch) is currently alive (possibly slow or starting).
    public func hasLiveOwnDaemon() -> Bool {
        !ownLivePids().isEmpty && orphaned() == nil
    }

    private func ownLivePids() -> Set<Int32> {
        var candidates = Set(Self.daemonPids(cuaHome: cuaHome))
        if let locked = Self.lockedPid(cuaHome: cuaHome) { candidates.insert(locked) }
        return Set(candidates.filter { Self.isAlive($0) && isOwn(pid: UInt32($0)) })
    }

    /// The process macOS holds responsible for `pid` (TCC and Local
    /// Network decide in its name), when it can tell; tests replace it.
    var responsiblePid: (Int32) -> Int32? = { DaemonSupervisor.liveResponsiblePid($0) }

    /// `responsibility_get_pid_responsible_for_pid` (libsystem, what TCC
    /// and nehelper use; the daemon reads its own the same way,
    /// `cua_vmm::local_network`).
    static func liveResponsiblePid(_ pid: Int32) -> Int32? {
        typealias Fn = @convention(c) (pid_t) -> pid_t
        guard let handle = dlopen(nil, RTLD_NOW),
              let sym = dlsym(handle, "responsibility_get_pid_responsible_for_pid") else { return nil }
        let r = unsafeBitCast(sym, to: Fn.self)(pid)
        return r > 0 ? r : nil
    }

    /// This app's running daemon when macOS holds responsible for it a
    /// process that is gone or is not this app's: one an earlier launch of
    /// this app started (once that launch exits, macOS names the daemon
    /// itself), or one started from a terminal. `nil` when it is this
    /// launch's, or another live process of this app answers for it (its
    /// service helper, whose `cua-spacesd` may start it), or it is another
    /// app's, or either answer is unknown.
    func orphaned() -> (pid: Int32, responsible: Int32)? {
        guard let pid = Self.runningPid(cuaHome: cuaHome), Self.isAlive(pid), isOwn(pid: UInt32(pid)),
              let mine = responsiblePid(getpid()), let theirs = responsiblePid(pid), theirs != mine,
              theirs == pid || !isOwn(pid: UInt32(theirs)) else { return nil }
        return (pid, theirs)
    }

    /// Stops this app's daemon: snapshots own live pids first (so removing
    /// `daemon.json` mid-shutdown cannot hide a lingering process), asks `cua
    /// daemon stop` (bounded), then signals any remaining own-bundle process
    /// and confirms exit. Returns whether every own-bundle daemon exited.
    @discardableResult
    private func stopOwn() -> Bool {
        let before = ownLivePids()
        _ = run(["daemon", "stop"], timeout: 15)
        let all = before.union(ownLivePids())
        var allGone = true
        for pid in all.sorted() where Self.isAlive(pid) && isOwn(pid: UInt32(pid)) {
            if !Self.stop(pid: pid, verify: { self.isOwn(pid: UInt32($0)) })
                && Self.isAlive(pid) && isOwn(pid: UInt32(pid)) {
                allGone = false
            }
        }
        return allGone
    }

    private func startOnce(timeout: TimeInterval) -> String? {
        let before = stranger()
        let error = run(["daemon", "start"], timeout: timeout)
        // Replaced: another daemon is named now, or that one is gone.
        if error == nil, let before,
           Self.runningPid(cuaHome: cuaHome) != before.pid || !Self.isAlive(before.pid) {
            let list: String? = lock.withLock {
                guard !replaced.contains(before.executable) else { return nil }
                replaced.append(before.executable)
                return replaced.joined(separator: ":")
            }
            if let list {
                publishKeep(list)
                NSLog("Cua Spaces: replaced another app's cua daemon (%@); if it comes back, it is kept", before.executable)
            }
        }
        return error
    }

    /// The running daemon (`daemon.json`) when it is another app's: its pid
    /// and executable (symlinks resolved).
    func stranger() -> (pid: Int32, executable: String)? {
        guard let pid = Self.runningPid(cuaHome: cuaHome), Self.isAlive(pid),
              let exe = executablePath(pid), !isOwn(pid: UInt32(pid)) else { return nil }
        return (pid, Self.resolved(exe))
    }

    /// The executable of the daemon `pid` when it is another app's that this
    /// app replaced once and now yields to.
    public func yieldsTo(pid: UInt32) -> String? {
        guard let exe = executablePath(Int32(bitPattern: pid)) else { return nil }
        let real = Self.resolved(exe)
        return lock.withLock { replaced.contains(real) } ? exe : nil
    }

    /// A process's executable (tests replace it).
    var executablePath: (Int32) -> String? = { UpdateRefresh.executablePath($0) }

    static func resolved(_ path: String) -> String {
        URL(fileURLWithPath: path).resolvingSymlinksInPath().path
    }

    /// What the app says while it uses another app's daemon it yields to
    /// (that app keeps starting its own): which app, and how to get this
    /// app's daemon.
    public static func yieldNotice(executable: String, version: String?) -> String {
        let app = executable.range(of: ".app/Contents/").map { String(executable[..<$0.lowerBound]) + ".app" } ?? executable
        let which = version.map { "\(app), cua \($0)" } ?? app
        return "Another Cua Spaces app (\(which)) is running and keeps starting its own background service, so this app uses that one. "
            + "Quit the other app, then reopen Cua Spaces to use all of this one's features."
    }

    /// Restarts this app's daemon (Try again after it did not start): asks
    /// it to stop (bounded), kills this bundle's daemon that is still
    /// starting or no longer answers (one stuck on a keychain read, say),
    /// then starts it. `nil` when it runs afterwards, else why not.
    public func restart(timeout: TimeInterval = 30) -> String? {
        if isStopping { return "Cua Spaces is quitting" }
        return withExclusive(cancelInFlightStart: true) {
            if isStopping { return "Cua Spaces is quitting" }
            guard stopOwn() else {
                return "this app's existing cua daemon did not exit; not starting another"
            }
            return startUnlocked(timeout: timeout)
        }
    }

    /// Replaces the cua home (tests).
    var homeOverride: URL?

    /// The cua home the daemon uses (`CUA_HOME`, else `~/.cua`).
    var cuaHome: URL {
        if let homeOverride { return homeOverride }
        let env = ProcessInfo.processInfo.environment
        if let home = env["CUA_HOME"], !home.isEmpty { return URL(fileURLWithPath: home, isDirectory: true) }
        return URL(fileURLWithPath: env["HOME"] ?? NSHomeDirectory(), isDirectory: true)
            .appendingPathComponent(".cua", isDirectory: true)
    }

    /// Parses a JSON `"pid"` strictly as an integer in `2...Int32.max`
    /// (rejecting booleans, floats, `<= 1`, and values that would truncate).
    static func parseJsonPid(_ value: Any?) -> Int32? {
        guard let number = value as? NSNumber else { return nil }
        if CFGetTypeID(number) == CFBooleanGetTypeID() { return nil }
        if CFNumberIsFloatType(number) { return nil }
        let raw = number.int64Value
        guard raw >= 2 && raw <= Int64(Int32.max) else { return nil }
        guard number.uint64Value == UInt64(raw) else { return nil }
        return Int32(raw)
    }

    /// The running daemon's pid (`daemon.json`), when its file names one.
    static func runningPid(cuaHome: URL) -> Int32? {
        guard let data = try? Data(contentsOf: cuaHome.appendingPathComponent("daemon.json")),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return nil }
        return parseJsonPid(obj["pid"])
    }

    /// The daemon still starting (`daemon.starting`) and the one running
    /// (`daemon.json`), as their files name them.
    static func daemonPids(cuaHome: URL) -> [Int32] {
        var out: [Int32] = []
        if let text = try? String(contentsOf: cuaHome.appendingPathComponent("daemon.starting"), encoding: .utf8),
           let pid = Int32(text.trimmingCharacters(in: .whitespacesAndNewlines)), pid > 1 {
            out.append(pid)
        }
        if let pid = runningPid(cuaHome: cuaHome) {
            out.append(pid)
        }
        return Array(Set(out)).sorted()
    }

    /// The pid written in `daemon.lock`, when readable.
    static func lockedPid(cuaHome: URL) -> Int32? {
        guard let text = try? String(contentsOf: cuaHome.appendingPathComponent("daemon.lock"), encoding: .utf8),
              let pid = Int32(text.trimmingCharacters(in: .whitespacesAndNewlines)), pid > 1 else { return nil }
        return pid
    }

    static func bsdInfo(_ pid: Int32) -> proc_bsdinfo? {
        guard pid > 0 else { return nil }
        var info = proc_bsdinfo()
        let size = Int32(MemoryLayout<proc_bsdinfo>.size)
        guard proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, size) == size else { return nil }
        return info
    }

    static func processStartTime(_ pid: Int32) -> (UInt64, UInt64)? {
        guard let info = bsdInfo(pid) else { return nil }
        return (info.pbi_start_tvsec, info.pbi_start_tvusec)
    }

    /// Whether `pid` is a zombie awaiting its parent's `wait`. Uses
    /// `KERN_PROC_PID` because `proc_pidinfo` skips zombies on macOS.
    static func isZombie(_ pid: Int32) -> Bool {
        guard pid > 0 else { return false }
        var mib: [Int32] = [CTL_KERN, KERN_PROC, KERN_PROC_PID, pid]
        var info = kinfo_proc()
        var size = MemoryLayout<kinfo_proc>.size
        guard sysctl(&mib, UInt32(mib.count), &info, &size, nil, 0) == 0,
              size == MemoryLayout<kinfo_proc>.size else { return false }
        return Int32(info.kp_proc.p_stat) == SZOMB
    }

    /// Whether `pid` is a live, non-zombie process. A zombie has already exited
    /// and released its descriptors and file locks, so exit checks and stalled
    /// daemon detection treat it as gone.
    static func isAlive(_ pid: Int32) -> Bool {
        guard pid > 0 else { return false }
        if kill(pid, 0) != 0 && errno != EPERM { return false }
        return !isZombie(pid)
    }

    /// SIGTERM, then SIGKILL when it is still alive after `grace` s, waiting up
    /// to `grace` s after SIGKILL to confirm exit. Never signals this process
    /// or a pid `<= 1`, and re-checks `verify(pid)` immediately before both
    /// `SIGTERM` and `SIGKILL`. If `verify(pid)` fails, signaling is aborted
    /// and `true` is returned when the target is gone (or was recycled to a
    /// different process after matching `SIGTERM`). Returns whether the target
    /// is gone.
    @discardableResult
    static func stop(pid: Int32, grace: TimeInterval = 2, verify: (Int32) -> Bool) -> Bool {
        guard pid > 1, pid != getpid() else { return false }
        if !isAlive(pid) { return true }
        var initialStart: (UInt64, UInt64)?
        let isRecycled: () -> Bool = {
            guard let initialStart, let current = processStartTime(pid) else { return false }
            return current != initialStart
        }
        for sig in [SIGTERM, SIGKILL] {
            if !isAlive(pid) || isRecycled() { return true }
            let startBefore = sig == SIGTERM ? processStartTime(pid) : nil
            guard verify(pid) else {
                return !isAlive(pid) || isRecycled()
            }
            if sig == SIGTERM {
                initialStart = startBefore
            }
            if kill(pid, sig) != 0 {
                return errno == ESRCH || !isAlive(pid) || isRecycled()
            }
            let deadline = Date().addingTimeInterval(grace)
            while isAlive(pid), !isRecycled(), Date() < deadline {
                Thread.sleep(forTimeInterval: 0.05)
            }
            if !isAlive(pid) || isRecycled() { return true }
        }
        return !isAlive(pid) || isRecycled()
    }

    private func run(_ args: [String], timeout: TimeInterval) -> String? {
        let isStart = args.count >= 2 && args[0] == "daemon" && args[1] == "start"
        if isStart && (isStopping || isStartCancelled()) {
            return isStopping ? "Cua Spaces is quitting" : "cancelled"
        }
        let process = Process()
        process.executableURL = URL(fileURLWithPath: cua)
        process.arguments = args
        var env = ProcessInfo.processInfo.environment
        env["CUA_DAEMON_STARTED_BY"] = "app"
        // The daemon never waits on a keychain prompt nobody may see; the
        // app asks for access itself.
        env[AppEnvironment.keychainNonInteractiveEnv] = "1"
        if let keep = lock.withLock({ replaced.isEmpty ? nil : replaced.joined(separator: ":") }) {
            env[Self.keepEnv] = keep
        }
        process.environment = env
        let output = PipeDrain()
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = output.pipe
        process.standardError = output.pipe
        do { try process.run() } catch { return "could not run \(cua): \(error.localizedDescription)" }
        let pid = process.processIdentifier
        let active = ActiveProcess(
            process: process,
            pid: pid,
            startTime: Self.processStartTime(pid),
            mustBeOwn: pid > 1 && isOwn(pid: UInt32(pid))
        )
        let clearActive = { [self] in
            opCondition.lock()
            if activeProcess?.process === process {
                activeProcess = nil
                opCondition.broadcast()
            }
            opCondition.unlock()
        }
        if process.isRunning {
            opCondition.lock()
            activeProcess = active
            opCondition.broadcast()
            opCondition.unlock()
        }
        defer { clearActive() }
        let deadline = Date().addingTimeInterval(timeout)
        while process.isRunning && Date() < deadline {
            if isStart && (isStopping || isStartCancelled()) {
                clearActive()
                if process.isRunning { _ = stopActive(active, grace: 2) }
                if process.isRunning { process.waitUntilExit() }
                return isStopping ? "Cua Spaces is quitting" : "cancelled"
            }
            // A full pipe would block it until the timeout.
            output.drain()
            Thread.sleep(forTimeInterval: 0.05)
        }
        if process.isRunning {
            clearActive()
            _ = stopActive(active, grace: 2)
            if process.isRunning { process.waitUntilExit() }
            return "`cua \(args.joined(separator: " "))` did not finish in \(Int(timeout)) s"
        }
        // A reaped child's PID is never exposed to `withExclusive`.
        clearActive()
        // What it wrote, not the pipe's end: the daemon it started may hold
        // the pipe open for as long as it runs.
        output.drain()
        let text = output.text.trimmingCharacters(in: .whitespacesAndNewlines)
        if process.terminationStatus == 0 {
            NSLog("Cua Spaces: %@", text)
            return nil
        }
        return text.isEmpty ? "`cua \(args.joined(separator: " "))` exited with \(process.terminationStatus)" : text
    }

    /// While the returned task runs: every `interval`, `isUp` says whether
    /// this app's daemon answers (another build's does not count); when it
    /// does not, `start` runs again (replacing another build's), backing off
    /// from 2 s to a minute between tries. `report` hears why it could not
    /// (after three tries in a row) and `nil` once it answers again;
    /// `restarted` runs after each start that succeeded (the app connects
    /// again; `start` replaces `cua daemon start` in tests).
    ///
    /// Between probes it watches the daemon's process (`daemonPid`, by
    /// default the pid in `daemon.json`, when it is this app's): its exit
    /// wakes the loop at once (a kqueue exit event, no polling), so a killed
    /// daemon is started again in about a second, not at the next probe.
    ///
    /// `accepted` is the daemon this connection uses when it is another
    /// app's (kept because it is not older than this app's cua): a start
    /// that leaves exactly that daemon running does not connect again, so a
    /// daemon that stopped answering is a failure that backs off, never a
    /// reconnect every interval.
    public func supervise(interval: Duration = .seconds(10),
                          isUp: @escaping @Sendable () async -> Bool,
                          report: @escaping @MainActor @Sendable (String?) -> Void,
                          restarted: (@MainActor @Sendable () async -> Void)? = nil,
                          start: (@Sendable () -> String?)? = nil,
                          daemonPid: (@Sendable () -> Int32?)? = nil,
                          accepted: (@Sendable () async -> UInt32?)? = nil,
                          watching: (@Sendable (Int32) -> Void)? = nil) -> Task<Void, Never> {
        let wake = SupervisorWake()
        let watcher = ProcessExitWatcher { wake.fire() }
        let pidNow: @Sendable () -> Int32? = daemonPid ?? { [self] in
            Self.daemonPids(cuaHome: self.cuaHome).first { self.isOwn(pid: UInt32($0)) }
        }
        return Task.detached(priority: .utility) { [self] in
            defer { watcher.stop() }
            var failures = 0
            var reported = false
            // A daemon of this app's was watched or just started, so its pid
            // should be there to watch.
            var expectPid = false
            var watchedPid: Int32?
            while !Task.isCancelled {
                if failures == 0 {
                    if let pid = pidNow() {
                        // A daemon that already exited fires at once.
                        watcher.watch(pid)
                        watchedPid = pid
                        expectPid = true
                        watching?(pid)
                    } else if expectPid {
                        // That daemon is gone before its pid was read
                        // again: there is nothing to watch, so probe now
                        // instead of after a whole interval (once: a daemon
                        // this app cannot watch is probed every interval).
                        expectPid = false
                        watchedPid = nil
                        wake.fire()
                    }
                }
                await wake.wait(for: failures == 0 ? interval : Self.backoff(failures))
                if Task.isCancelled || self.isStopping { return }
                if await isUp() {
                    if reported { await report(nil) }
                    failures = 0
                    reported = false
                    continue
                }
                // If this app's own daemon is still alive (not a zombie), it is
                // merely slow or stalled: do not launch `cua daemon start`
                // while it runs, and keep watching its exit so a later crash
                // still wakes this loop immediately.
                if let pid = pidNow(), Self.isAlive(pid) {
                    var isCurrent = watchedPid == pid
                    if !isCurrent && watchedPid == nil {
                        isCurrent = await accepted?() == UInt32(pid)
                    }
                    if isCurrent {
                        watcher.watch(pid)
                        watchedPid = pid
                        expectPid = true
                        failures += 1
                        NSLog("Cua Spaces: the cua daemon (pid %d) is still running but not answering (try %d)", pid, failures)
                        if failures >= 3 && !reported {
                            reported = true
                            await report("Cua\u{2019}s background service is not answering. It is still running; Cua Spaces will keep checking.")
                        }
                        continue
                    }
                    if watchedPid != nil
                        || (failures > 0
                            && (daemonPid != nil || self.isOwn(pid: UInt32(pid)))
                            && self.orphaned()?.pid != pid) {
                        // Another own daemon replaced it externally, or a live
                        // non-orphaned own daemon is already running while
                        // backing off with no watched pid: watch and reconnect
                        // without spawning an extra launcher.
                        watcher.watch(pid)
                        watchedPid = pid
                        expectPid = true
                        watching?(pid)
                        if let restarted {
                            await restarted()
                            if Task.isCancelled { return }
                        }
                        if await isUp() {
                            if reported { await report(nil) }
                            failures = 0
                            reported = false
                        } else {
                            failures += 1
                            NSLog("Cua Spaces: the cua daemon (pid %d) is running but not answering after reconnect (try %d)", pid, failures)
                            if failures >= 3 && !reported {
                                reported = true
                                await report("Cua\u{2019}s background service is not answering. It is still running; Cua Spaces will keep checking.")
                            }
                        }
                        continue
                    }
                }
                watchedPid = nil
                var error = start.map { $0() } ?? self.start()
                if error == nil, let accepted, let running = Self.runningPid(cuaHome: self.cuaHome),
                   let used = await accepted(), UInt32(running) == used, !self.isOwn(pid: used) {
                    error = "the running cua daemon (pid \(running)) is another app's, which this app uses, and it does not answer"
                }
                if error == nil {
                    expectPid = true
                    // Running now (started again, or it ran and only this
                    // app's connection to it stopped answering): connect
                    // again, which supervises the new connection.
                    if let restarted {
                        await restarted()
                        if Task.isCancelled { return }
                    }
                    if await isUp() {
                        if reported { await report(nil) }
                        failures = 0
                        reported = false
                        continue
                    }
                }
                failures += 1
                NSLog("Cua Spaces: the cua daemon is not answering (try %d): %@", failures, error ?? "no answer")
                if failures >= 3 && !reported {
                    reported = true
                    await report("Cua\u{2019}s background service stopped and could not be started again: \(error ?? "it does not answer"). "
                                 + "The Keyvault, agents and Cua Volume need it; Cua Spaces keeps trying.")
                }
            }
        }
    }

    /// The wait before try `n` (1, 2, ...): 2 s doubling, at most a minute.
    static func backoff(_ n: Int) -> Duration {
        .seconds(min(60, 2 << min(max(n - 1, 0), 5)))
    }
}

/// Wakes the supervisor's wait early (the daemon exited).
final class SupervisorWake: @unchecked Sendable {
    private let lock = NSLock()
    private var waiting: CheckedContinuation<Void, Never>?
    private var token = 0
    private var fired = false

    /// Wakes the current wait, or the next one if none is running.
    func fire() {
        let c: CheckedContinuation<Void, Never>? = lock.withLock {
            guard let w = waiting else { fired = true; return nil }
            waiting = nil
            return w
        }
        c?.resume()
    }

    /// Returns after `d`, or as soon as `fire` is called.
    func wait(for d: Duration) async {
        let mine: Int = lock.withLock { token += 1; return token }
        await withCheckedContinuation { (c: CheckedContinuation<Void, Never>) in
            let now: Bool = lock.withLock {
                if fired { fired = false; return true }
                waiting = c
                return false
            }
            if now { c.resume(); return }
            Task { [weak self] in
                try? await Task.sleep(for: d)
                guard let self else { return }
                let w: CheckedContinuation<Void, Never>? = self.lock.withLock {
                    guard self.token == mine, let w = self.waiting else { return nil }
                    self.waiting = nil
                    return w
                }
                w?.resume()
            }
        }
    }
}

/// Calls `onExit` when the process it watches exits: a kqueue exit event
/// (`DispatchSource` process source), which needs no parent relationship.
final class ProcessExitWatcher: @unchecked Sendable {
    private let lock = NSLock()
    private var source: DispatchSourceProcess?
    private var pid: Int32?
    private let onExit: @Sendable () -> Void

    init(onExit: @escaping @Sendable () -> Void) { self.onExit = onExit }

    /// Watches `pid` (once; another pid replaces it). A pid already gone
    /// calls `onExit` at once.
    func watch(_ pid: Int32) {
        lock.withLock {
            guard self.pid != pid else { return }
            source?.cancel()
            self.pid = pid
            let s = DispatchSource.makeProcessSource(identifier: pid, eventMask: .exit,
                                                     queue: .global(qos: .utility))
            let onExit = self.onExit
            s.setEventHandler { [weak self, weak s] in
                s?.cancel()
                self?.lock.withLock { if self?.pid == pid { self?.pid = nil; self?.source = nil } }
                onExit()
            }
            source = s
            s.resume()
        }
        // Exited before the source was armed: kqueue would never report it.
        if !DaemonSupervisor.isAlive(pid) {
            let gone: Bool = lock.withLock {
                guard self.pid == pid else { return false }
                source?.cancel()
                source = nil
                self.pid = nil
                return true
            }
            if gone { onExit() }
        }
    }

    func stop() {
        lock.withLock {
            source?.cancel()
            source = nil
            pid = nil
        }
    }
}
