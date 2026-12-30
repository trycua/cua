import Darwin
import Foundation
import Testing

@testable import lume

private struct StaticRunLockProbe: RunLockProbe {
    let holdersByPath: [String: [pid_t]]
    var inconclusivePaths: Swift.Set<String> = []

    func lockHolderPIDs(ofFileAt path: String) -> [pid_t]? {
        if inconclusivePaths.contains(path) { return nil }
        return holdersByPath[path] ?? []
    }
}

private enum LockMode: Int32 {
    case shared = 5     // LOCK_SH | LOCK_NB
    case exclusive = 6  // LOCK_EX | LOCK_NB
}

/// Child process that holds requested `flock(2)` locks until asked to unlock,
/// exit, or killed abruptly.
private final class LockHolderProcess {
    private let process: Process
    private let input: Pipe
    private let output: Pipe
    let pid: pid_t
    private var finished = false

    init(locks: [(URL, LockMode)]) throws {
        let input = Pipe()
        let output = Pipe()
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/perl")
        var args = [
            "-e",
            """
            $| = 1;
            my @handles;
            while (@ARGV) {
                my $path = shift @ARGV;
                my $mode = int(shift @ARGV);
                open(my $fh, '+<', $path) or open($fh, '<', $path) or die "open $path: $!";
                flock($fh, $mode) or die "flock $path ($mode): $!";
                push @handles, $fh;
            }
            print '1';
            while (sysread(STDIN, my $cmd, 1)) {
                if ($cmd eq 'u') {
                    for my $fh (reverse @handles) {
                        flock($fh, 8) or die "unlock: $!";
                    }
                    print '2';
                } elsif ($cmd eq 'q') {
                    last;
                }
            }
            """,
        ]
        for (url, mode) in locks {
            args.append(url.path)
            args.append(String(mode.rawValue))
        }
        process.arguments = args
        process.standardInput = input
        process.standardOutput = output
        try process.run()

        let ready = output.fileHandleForReading.readData(ofLength: 1)
        guard ready == Data("1".utf8) else {
            try? input.fileHandleForWriting.close()
            process.waitUntilExit()
            throw LockHolderError.failedToAcquire
        }

        self.process = process
        self.input = input
        self.output = output
        self.pid = process.processIdentifier
    }

    func unlockAndStayAlive() throws {
        guard !finished else { return }
        try input.fileHandleForWriting.write(contentsOf: Data("u".utf8))
        let ack = output.fileHandleForReading.readData(ofLength: 1)
        guard ack == Data("2".utf8) else {
            throw LockHolderError.failedToUnlock
        }
    }

    func killAbruptly() {
        guard !finished else { return }
        finished = true
        precondition(pid > 1)
        _ = Darwin.kill(pid, SIGKILL)
        process.waitUntilExit()
        try? input.fileHandleForWriting.close()
        try? output.fileHandleForReading.close()
    }

    func stop() {
        guard !finished else { return }
        finished = true
        try? input.fileHandleForWriting.write(contentsOf: Data("q".utf8))
        try? input.fileHandleForWriting.close()
        process.waitUntilExit()
        try? output.fileHandleForReading.close()
    }

    deinit {
        stop()
    }
}

private enum LockHolderError: Error {
    case failedToAcquire
    case failedToUnlock
    case failedToBindListener
}

/// Opens a listening TCP socket on an ephemeral `127.0.0.1` port for testing
/// intact VNC session-marker liveness checks.
private func bindLoopbackListener() throws -> (fd: Int32, port: UInt16) {
    let fd = Darwin.socket(AF_INET, SOCK_STREAM, 0)
    guard fd >= 0 else { throw LockHolderError.failedToBindListener }
    var addr = sockaddr_in()
    addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
    addr.sin_family = sa_family_t(AF_INET)
    addr.sin_port = 0
    addr.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
    let bound = withUnsafePointer(to: &addr) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            Darwin.bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
        }
    }
    guard bound == 0, Darwin.listen(fd, 1) == 0 else {
        Darwin.close(fd)
        throw LockHolderError.failedToBindListener
    }
    var assigned = sockaddr_in()
    var length = socklen_t(MemoryLayout<sockaddr_in>.size)
    let gotName = withUnsafeMutablePointer(to: &assigned) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            Darwin.getsockname(fd, $0, &length)
        }
    }
    guard gotName == 0 else {
        Darwin.close(fd)
        throw LockHolderError.failedToBindListener
    }
    return (fd, UInt16(bigEndian: assigned.sin_port))
}

private func makeIsolatedVM(named name: String) throws -> (URL, VMDirectory) {
    let storage = FileManager.default.temporaryDirectory
        .appendingPathComponent("lume-lock-status-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: storage, withIntermediateDirectories: true)

    let vmDir = VMDirectory(Path(storage.path).directory(name))
    try FileManager.default.createDirectory(at: vmDir.dir.url, withIntermediateDirectories: true)
    try Data(repeating: 0, count: 1024).write(to: vmDir.diskPath.url)
    try Data(repeating: 0, count: 1024).write(to: vmDir.nvramPath.url)
    try vmDir.saveConfig(
        VMConfig(
            os: "macOS",
            cpuCount: 1,
            memorySize: 1024,
            diskSize: 1024,
            display: "1024x768"
        ))
    return (storage, vmDir)
}

@MainActor
private func makeController(
    holdersByPath: [String: [pid_t]] = [:],
    inconclusivePaths: Swift.Set<String> = []
) -> LumeController {
    LumeController(
        home: Home(fileManager: .default),
        runLockProbe: StaticRunLockProbe(
            holdersByPath: holdersByPath,
            inconclusivePaths: inconclusivePaths
        )
    )
}

@MainActor
@Test("Active VM stays running after sessions.json is moved aside, then stops on release")
func activeVMWithMovedSessionMarkerReportsRunning() throws {
    let (storage, vmDir) = try makeIsolatedVM(named: "marker-loss")
    defer { try? FileManager.default.removeItem(at: storage) }

    FileManager.default.createFile(atPath: vmDir.resizeGuardPath.path, contents: Data())
    let holder = try LockHolderProcess(locks: [
        (vmDir.resizeGuardPath.url, .shared),
        (vmDir.configPath.url, .exclusive),
    ])
    defer { holder.stop() }

    let owner = try #require(RunOwner.current(holder.pid))
    try owner.save(vmDir.runOwnerURL)

    let listener = try bindLoopbackListener()
    defer { Darwin.close(listener.fd) }
    let expectedVNC = "vnc://:secret@127.0.0.1:\(listener.port)"
    try vmDir.saveSession(VNCSession(url: expectedVNC))

    let controller = makeController()

    // Intact VNC session marker continues to report running with its URL.
    let intact = try controller.getDetails(name: vmDir.name, storage: storage.path)
    #expect(intact.status == "running")
    #expect(intact.vncUrl == expectedVNC)

    // Move sessions.json aside while the owner still holds the run lock.
    let backupURL = vmDir.dir.url.appendingPathComponent("sessions.json.bak")
    try FileManager.default.moveItem(at: vmDir.sessionsPath.url, to: backupURL)

    let afterLoss = try controller.getDetails(name: vmDir.name, storage: storage.path)
    #expect(afterLoss.status == "running")
    #expect(afterLoss.vncUrl == nil)

    let listed = try #require(controller.list(storage: storage.path).first)
    #expect(listed.name == vmDir.name)
    #expect(listed.status == "running")
    #expect(listed.vncUrl == nil)

    // Once the holder exits, the kernel releases the lock and status flips to stopped.
    holder.stop()
    let afterStop = try controller.getDetails(name: vmDir.name, storage: storage.path)
    #expect(afterStop.status == "stopped")
    #expect(try #require(controller.list(storage: storage.path).first).status == "stopped")
}

@MainActor
@Test("Active VM reports running even when sessions.json, run-owner, and resize guard are absent")
func activeVMWithoutAnyMarkersReportsRunning() throws {
    let (storage, vmDir) = try makeIsolatedVM(named: "no-markers")
    defer { try? FileManager.default.removeItem(at: storage) }

    let holder = try LockHolderProcess(locks: [(vmDir.configPath.url, .exclusive)])
    defer { holder.stop() }

    #expect(!vmDir.sessionsPath.exists())
    #expect(!FileManager.default.fileExists(atPath: vmDir.runOwnerURL.path))
    #expect(!vmDir.resizeGuardPath.exists())

    let controller = makeController()
    let details = try controller.getDetails(name: vmDir.name, storage: storage.path)
    #expect(details.status == "running")
    #expect(details.vncUrl == nil)
    #expect(try #require(controller.list(storage: storage.path).first).status == "running")
}

@MainActor
@Test("Active VM with corrupted sessions.json reports running")
func activeVMWithCorruptedSessionMarkerReportsRunning() throws {
    let (storage, vmDir) = try makeIsolatedVM(named: "corrupt-marker")
    defer { try? FileManager.default.removeItem(at: storage) }

    try Data("{truncated".utf8).write(to: vmDir.sessionsPath.url)
    let holder = try LockHolderProcess(locks: [(vmDir.configPath.url, .exclusive)])
    defer { holder.stop() }

    let controller = makeController()
    let details = try controller.getDetails(name: vmDir.name, storage: storage.path)
    #expect(details.status == "running")
    #expect(details.vncUrl == nil)
    #expect(try #require(controller.list(storage: storage.path).first).status == "running")
}

@MainActor
@Test("Active VM with unverified VNC marker reports running and preserves the marker")
func activeVMWithUnverifiedVNCMarkerPreservesMarker() throws {
    let (storage, vmDir) = try makeIsolatedVM(named: "unverified-vnc")
    defer { try? FileManager.default.removeItem(at: storage) }

    // Port 1 is not bound, simulating a timed-out probe or a starting VM.
    try vmDir.saveSession(VNCSession(url: "vnc://:secret@127.0.0.1:1"))
    let holder = try LockHolderProcess(locks: [(vmDir.configPath.url, .exclusive)])
    defer { holder.stop() }

    let controller = makeController()
    let whileLocked = try controller.getDetails(name: vmDir.name, storage: storage.path)
    #expect(whileLocked.status == "running")
    #expect(whileLocked.vncUrl == nil)
    #expect(vmDir.sessionsPath.exists())

    holder.stop()
    let afterStop = try controller.getDetails(name: vmDir.name, storage: storage.path)
    #expect(afterStop.status == "stopped")
    #expect(!vmDir.sessionsPath.exists())
}

@MainActor
@Test("A stopped VM whose old VNC port something else now uses reports stopped")
func reusedVNCPortDoesNotReportRunning() throws {
    let (storage, vmDir) = try makeIsolatedVM(named: "reused-port")
    defer { try? FileManager.default.removeItem(at: storage) }

    // The marker of a run that was killed, and an unrelated listener.
    let listener = try bindLoopbackListener()
    defer { Darwin.close(listener.fd) }
    try vmDir.saveSession(VNCSession(url: "vnc://:secret@127.0.0.1:\(listener.port)"))

    let controller = makeController()
    let details = try controller.getDetails(name: vmDir.name, storage: storage.path)
    #expect(details.status == "stopped")
    #expect(details.vncUrl == nil)
    #expect(!vmDir.sessionsPath.exists())
}

@MainActor
@Test("Active VNC-disabled VM reports running when lsof probe is inconclusive")
func activeVNCDisabledVMReportsRunningWhenProbeInconclusive() throws {
    let (storage, vmDir) = try makeIsolatedVM(named: "no-vnc-inconclusive-live")
    defer { try? FileManager.default.removeItem(at: storage) }

    let holder = try LockHolderProcess(locks: [(vmDir.configPath.url, .exclusive)])
    defer { holder.stop() }

    try vmDir.saveSession(
        VNCSession.vncDisabled(pid: holder.pid, startedAt: Date().timeIntervalSince1970))
    let controller = makeController(inconclusivePaths: [vmDir.configPath.path])

    let details = try controller.getDetails(name: vmDir.name, storage: storage.path)
    #expect(details.status == "running")
    #expect(details.vncUrl == nil)
    #expect(vmDir.sessionsPath.exists())

    // Even if lsof returns no holder (e.g. a probe mismatch), the active run
    // lock keeps status running and preserves the marker until release.
    let emptyProbeController = makeController(holdersByPath: [:])
    let mismatched = try emptyProbeController.getDetails(name: vmDir.name, storage: storage.path)
    #expect(mismatched.status == "running")
    #expect(mismatched.vncUrl == nil)
    #expect(vmDir.sessionsPath.exists())

    holder.stop()
    #expect(
        try emptyProbeController.getDetails(name: vmDir.name, storage: storage.path).status
            == "stopped")
    #expect(!vmDir.sessionsPath.exists())
}

@MainActor
@Test("Genuinely stopped VM with missing sessions.json or shared reader reports stopped")
func stoppedVMWithMissingSessionMarkerReportsStopped() throws {
    let (storage, vmDir) = try makeIsolatedVM(named: "stopped-vm")
    defer { try? FileManager.default.removeItem(at: storage) }

    let controller = makeController()
    #expect(try controller.getDetails(name: vmDir.name, storage: storage.path).status == "stopped")
    #expect(try #require(controller.list(storage: storage.path).first).status == "stopped")

    // A plain reader or shared flock must not be mistaken for a running VM.
    let sharedHolder = try LockHolderProcess(locks: [(vmDir.configPath.url, .shared)])
    defer { sharedHolder.stop() }
    #expect(try controller.getDetails(name: vmDir.name, storage: storage.path).status == "stopped")
    #expect(try #require(controller.list(storage: storage.path).first).status == "stopped")
}

@MainActor
@Test("Unlocked or SIGKILLed holder with stale run-owner marker does not report running")
func unlockedOrKilledHolderReportsStopped() throws {
    let (storage, vmDir) = try makeIsolatedVM(named: "stale-holder")
    defer { try? FileManager.default.removeItem(at: storage) }
    let controller = makeController()

    let unlocking = try LockHolderProcess(locks: [(vmDir.configPath.url, .exclusive)])
    defer { unlocking.stop() }
    try #require(RunOwner.current(unlocking.pid)).save(vmDir.runOwnerURL)
    #expect(try controller.getDetails(name: vmDir.name, storage: storage.path).status == "running")

    try unlocking.unlockAndStayAlive()
    #expect(try controller.getDetails(name: vmDir.name, storage: storage.path).status == "stopped")
    unlocking.stop()

    let killed = try LockHolderProcess(locks: [(vmDir.configPath.url, .exclusive)])
    defer { killed.stop() }
    try #require(RunOwner.current(killed.pid)).save(vmDir.runOwnerURL)
    #expect(try controller.getDetails(name: vmDir.name, storage: storage.path).status == "running")

    killed.killAbruptly()
    #expect(FileManager.default.fileExists(atPath: vmDir.runOwnerURL.path))
    #expect(try controller.getDetails(name: vmDir.name, storage: storage.path).status == "stopped")
    #expect(try #require(controller.list(storage: storage.path).first).status == "stopped")
}

@MainActor
@Test("Offline disk resize holding config lock does not report stopped VM as running")
func offlineResizeDoesNotReportRunning() throws {
    let (storage, vmDir) = try makeIsolatedVM(named: "resizing-vm")
    defer { try? FileManager.default.removeItem(at: storage) }
    FileManager.default.createFile(atPath: vmDir.resizeGuardPath.path, contents: Data())

    // MacDiskResizer holds resizeGuard exclusively before locking config.json.
    let resizer = try LockHolderProcess(locks: [
        (vmDir.resizeGuardPath.url, .exclusive),
        (vmDir.configPath.url, .exclusive),
    ])
    defer { resizer.stop() }

    let controller = makeController()
    #expect(try controller.getDetails(name: vmDir.name, storage: storage.path).status == "stopped")
    #expect(try #require(controller.list(storage: storage.path).first).status == "stopped")
    resizer.stop()

    // An armed resize transaction marker also prevents reporting running.
    try vmDir.saveResizeMarker(
        ResizeMarker(
            version: ResizeMarker.currentVersion,
            phase: 2,
            oldSizeBytes: 1024,
            newSizeBytes: 2048,
            backupDiskPath: nil,
            startedAt: 0
        ))
    let locked = try LockHolderProcess(locks: [(vmDir.configPath.url, .exclusive)])
    defer { locked.stop() }
    #expect(try controller.getDetails(name: vmDir.name, storage: storage.path).status == "stopped")
}

@MainActor
@Test("clone, rename, and delete refuse an active VM even when sessions.json is missing")
func mutatingCommandsRefuseActiveVMWithoutSessionMarker() async throws {
    let (storage, vmDir) = try makeIsolatedVM(named: "locked-vm")
    defer { try? FileManager.default.removeItem(at: storage) }

    let holder = try LockHolderProcess(locks: [(vmDir.configPath.url, .exclusive)])
    defer { holder.stop() }

    let controller = makeController()

    do {
        try controller.clone(
            name: vmDir.name,
            newName: "locked-vm-copy",
            sourceLocation: storage.path,
            destLocation: storage.path
        )
        Issue.record("Expected clone to refuse a VM with an active run lock")
    } catch VMError.alreadyRunning(let name) {
        #expect(name == vmDir.name)
    }

    do {
        try controller.renameVM(name: vmDir.name, newName: "locked-vm-renamed", storage: storage.path)
        Issue.record("Expected renameVM to refuse a VM with an active run lock")
    } catch VMError.internalError {
        // Expected refusal for a VM running in another process.
    }

    do {
        try await controller.delete(name: vmDir.name, storage: storage.path)
        Issue.record("Expected delete to refuse a VM with an active run lock")
    } catch DiskResizeError.vmRunning(let name) {
        #expect(name == vmDir.name)
    }
    #expect(vmDir.exists())

    holder.stop()
    try await controller.delete(name: vmDir.name, storage: storage.path)
    #expect(!vmDir.exists())
}
