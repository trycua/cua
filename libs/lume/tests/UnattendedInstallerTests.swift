import CoreGraphics
import Darwin
import Foundation
import Testing
import Virtualization

@testable import lume

@MainActor
private final class AsyncSignal {
    private var signaled = false
    private var continuations: [CheckedContinuation<Void, Never>] = []

    func signal() {
        guard !signaled else { return }
        signaled = true
        let pending = continuations
        continuations.removeAll()
        for continuation in pending {
            continuation.resume()
        }
    }

    func wait() async {
        guard !signaled else { return }
        await withCheckedContinuation { continuation in
            continuations.append(continuation)
        }
    }
}

@MainActor
private final class DelayedStopVirtualizationService: VMVirtualizationService {
    private let inner = MockVMVirtualizationService()
    private let stopDelay: Duration
    private let stopGate: AsyncSignal?
    private let stopError: Error?
    private let onStart: (@MainActor () -> Void)?
    private let onStopEntered: (@MainActor () -> Void)?

    private(set) var maxConcurrentStops = 0
    private var activeStops = 0

    init(
        stopDelay: Duration = .milliseconds(50),
        stopGate: AsyncSignal? = nil,
        stopError: Error? = nil,
        onStart: (@MainActor () -> Void)? = nil,
        onStopEntered: (@MainActor () -> Void)? = nil
    ) {
        self.stopDelay = stopDelay
        self.stopGate = stopGate
        self.stopError = stopError
        self.onStart = onStart
        self.onStopEntered = onStopEntered
    }

    var state: VZVirtualMachine.State { inner.state }
    var displayVirtualMachine: VZVirtualMachine? { inner.displayVirtualMachine }
    var startCallCount: Int { inner.startCallCount }
    var stopCallCount: Int { inner.stopCallCount }

    func start() async throws {
        try await inner.start()
        onStart?()
    }

    func stop() async throws {
        activeStops += 1
        maxConcurrentStops = max(maxConcurrentStops, activeStops)
        onStopEntered?()
        defer { activeStops -= 1 }
        if let stopGate {
            await stopGate.wait()
        } else if stopDelay > .zero {
            try? await Task.sleep(for: stopDelay)
        }
        if let stopError {
            throw stopError
        }
        try await inner.stop()
    }

    func simulateFatalStop(error: Error = VMError.internalError("Mock VM stopped fatally")) {
        inner.simulateFatalStop(error: error)
    }

    func pause() async throws { try await inner.pause() }
    func resume() async throws { try await inner.resume() }
    func updateSharedDirectories(_ sharedDirectories: [SharedDirectory]) async throws {
        try await inner.updateSharedDirectories(sharedDirectories)
    }
    func waitForStop() async throws { try await inner.waitForStop() }
    func saveMachineState(to url: URL) async throws { try await inner.saveMachineState(to: url) }
    func restoreMachineState(from url: URL) async throws {
        try await inner.restoreMachineState(from: url)
    }
}

@MainActor
private final class SuspendingVNCService: VNCService {
    private let inner: MockVNCService
    private let startEnteredSignal = AsyncSignal()
    private var startContinuation: CheckedContinuation<Void, Never>?

    init(vmDirectory: VMDirectory) {
        self.inner = MockVNCService(vmDirectory: vmDirectory)
    }

    var url: String? { inner.url }
    var virtualMachine: VZVirtualMachine? { inner.virtualMachine }
    var stopCallCount: Int { inner.stopCallCount }

    func start(port: Int, password: String?, virtualMachine: VZVirtualMachine?) async throws {
        startEnteredSignal.signal()
        await withCheckedContinuation { continuation in
            startContinuation = continuation
        }
        try await inner.start(port: port, password: password, virtualMachine: virtualMachine)
    }

    func waitUntilStartEntered() async {
        await startEnteredSignal.wait()
    }

    func resumeStart() {
        startContinuation?.resume()
        startContinuation = nil
    }

    func stop() { inner.stop() }
    func openClient(url: String) async throws { try await inner.openClient(url: url) }
    func relocate(to vmDirectory: VMDirectory) { inner.relocate(to: vmDirectory) }
    func captureFramebuffer() async throws -> CGImage { try await inner.captureFramebuffer() }
    func sendMouseClick(at point: CGPoint, button: VNCMouseButton) async throws {
        try await inner.sendMouseClick(at: point, button: button)
    }
    func sendKeyPress(_ keyCode: UInt16, modifiers: VNCKeyModifiers) async throws {
        try await inner.sendKeyPress(keyCode, modifiers: modifiers)
    }
    func sendText(_ text: String, delayMs: Int?) async throws {
        try await inner.sendText(text, delayMs: delayMs)
    }
    func sendCharWithModifiers(_ char: Character, modifiers: VNCKeyModifiers) async throws {
        try await inner.sendCharWithModifiers(char, modifiers: modifiers)
    }
    func connectInputClient() async throws { try await inner.connectInputClient() }
    func disconnectInputClient() { inner.disconnectInputClient() }
    func getFrameBufferSize() async -> (width: UInt16, height: UInt16)? {
        await inner.getFrameBufferSize()
    }
}

private func makeUnattendedTestFixture() throws -> (URL, VMDirContext) {
    let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
    let directory = VMDirectory(Path(root.path))
    try Data(repeating: 0, count: 1024).write(to: directory.diskPath.url)
    try Data(repeating: 0, count: 1024).write(to: directory.nvramPath.url)

    var config = try VMConfig(
        os: "mock-os",
        cpuCount: 1,
        memorySize: 1024,
        diskSize: 1024,
        display: "1024x768"
    )
    config.setMacAddress("00:11:22:33:44:59")
    try directory.saveConfig(config)
    try Data().write(to: directory.dir.file(".initialized").url)

    return (
        root,
        VMDirContext(
            dir: directory,
            config: config,
            home: Home(fileManager: .default),
            storage: nil
        )
    )
}

@MainActor
private func waitForCondition(
    timeout: Duration = .seconds(60),
    _ condition: @escaping @MainActor () -> Bool
) async throws {
    let clock = ContinuousClock()
    let deadline = clock.now.advanced(by: timeout)
    while !condition() {
        guard clock.now < deadline else {
            Issue.record("Timed out waiting for condition")
            return
        }
        try await Task.sleep(for: .milliseconds(10))
    }
}

@MainActor
@Test("guest finalization refreshes Recovery user metadata")
func guestFinalizationRefreshesPreboot() {
    let script = UnattendedInstaller.guestFinalizationScript

    #expect(script.contains("/usr/sbin/diskutil apfs updatePreboot / >/dev/null"))
    #expect(script.contains("/bin/launchctl enable system/com.openssh.sshd"))
    #expect(script.contains("MARKER_OWNER=%u:%g"))
}

@MainActor
@Test("unattended install stops the VM once and releases the config lock before returning on error")
func unattendedInstallStopsCleanlyAndReleasesLockOnError() async throws {
    let (root, context) = try makeUnattendedTestFixture()
    defer { try? FileManager.default.removeItem(at: root) }

    var createdService: DelayedStopVirtualizationService?
    var vmRef: MockVM?
    let vm = MockVM(
        vmDirContext: context,
        virtualizationServiceFactory: { _ in
            let service = DelayedStopVirtualizationService(stopDelay: .milliseconds(80)) {
                // Trigger an immediate waitForIPAddress failure once booted, without touching DHCP.
                if let configWithoutMAC = try? VMConfig(
                    os: "mock-os",
                    cpuCount: 1,
                    memorySize: 1024,
                    diskSize: 1024,
                    display: "1024x768"
                ) {
                    vmRef?.vmDirContext.config = configWithoutMAC
                }
            }
            createdService = service
            return service
        },
        vncServiceFactory: { MockVNCService(vmDirectory: $0) }
    )
    vmRef = vm

    let config = UnattendedConfig(bootWait: 0, bootCommands: [])
    let logs = LogCapture()

    await logs.capture {
        await #expect(throws: UnattendedError.self) {
            try await UnattendedInstaller().install(vm: vm, config: config)
        }
    }

    let stderrText = logs.stderr
    let stdoutText = logs.stdout

    let service = try #require(createdService)
    #expect(service.stopCallCount == 1)
    #expect(service.maxConcurrentStops == 1)
    #expect(RunOwner.lockHeld(context.dir.configPath.url) == false)
    #expect(RunOwner.load(context.dir.runOwnerURL) == nil)
    #expect(!stderrText.contains("Failed in VM.run"))
    #expect(!stderrText.contains("CancellationError"))
    #expect(stdoutText.contains("INFO: VM lifecycle ended"))
}

@MainActor
@Test("cancelling unattended install during startup wait stops the VM and releases the lock")
func cancellingUnattendedInstallDuringStartupStopsVMAndReleasesLock() async throws {
    let (root, context) = try makeUnattendedTestFixture()
    defer { try? FileManager.default.removeItem(at: root) }

    var createdService: DelayedStopVirtualizationService?
    let started = AsyncSignal()
    let vm = MockVM(
        vmDirContext: context,
        virtualizationServiceFactory: { _ in
            let service = DelayedStopVirtualizationService(stopDelay: .milliseconds(30)) {
                started.signal()
            }
            createdService = service
            return service
        },
        vncServiceFactory: { MockVNCService(vmDirectory: $0) }
    )

    let config = UnattendedConfig(bootWait: 0, bootCommands: [])
    let logs = LogCapture()

    try await logs.capture {
        let installTask = Task { @MainActor in
            try await UnattendedInstaller().install(vm: vm, config: config)
        }

        await started.wait()
        #expect(RunOwner.lockHeld(context.dir.configPath.url) == true)

        installTask.cancel()
        await #expect(throws: CancellationError.self) {
            try await installTask.value
        }
    }

    let stderrText = logs.stderr

    let service = try #require(createdService)
    #expect(service.stopCallCount == 1)
    #expect(service.state == .stopped)
    #expect(RunOwner.lockHeld(context.dir.configPath.url) == false)
    #expect(RunOwner.load(context.dir.runOwnerURL) == nil)
    #expect(!stderrText.contains("Failed in VM.run"))
    #expect(!stderrText.contains("CancellationError"))
}

@MainActor
@Test("stopRunningVM stops a running VM without CancellationError and releases the lock")
func stopRunningVMStopsCleanlyWithoutCancellationError() async throws {
    let (root, context) = try makeUnattendedTestFixture()
    defer { try? FileManager.default.removeItem(at: root) }

    let started = AsyncSignal()
    let service = DelayedStopVirtualizationService(stopDelay: .milliseconds(50)) {
        started.signal()
    }
    let vm = MockVM(
        vmDirContext: context,
        virtualizationServiceFactory: { _ in service },
        vncServiceFactory: { MockVNCService(vmDirectory: $0) }
    )

    let logs = LogCapture()
    try await logs.capture {
        let runTask = Task {
            try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil)
        }
        await started.wait()
        #expect(RunOwner.load(context.dir.runOwnerURL) != nil)

        try await UnattendedInstaller.stopRunningVM(vm, runTask: runTask)

        // The run task must exit cleanly rather than throwing CancellationError.
        try await runTask.value
    }

    #expect(service.stopCallCount == 1)
    #expect(service.maxConcurrentStops == 1)
    #expect(service.state == .stopped)
    #expect(RunOwner.lockHeld(context.dir.configPath.url) == false)
    #expect(RunOwner.load(context.dir.runOwnerURL) == nil)
    #expect(!logs.stderr.contains("Failed in VM.run"))
    #expect(!logs.stderr.contains("CancellationError"))
    #expect(logs.stdout.contains("INFO: VM lifecycle ended"))
}

@MainActor
@Test("stopRunningVM falls back to cancelling a non-running background task")
func stopRunningVMFallsBackToCancellingIdleTask() async throws {
    let (root, context) = try makeUnattendedTestFixture()
    defer { try? FileManager.default.removeItem(at: root) }

    let vm = MockVM(
        vmDirContext: context,
        virtualizationServiceFactory: { _ in MockVMVirtualizationService() },
        vncServiceFactory: { MockVNCService(vmDirectory: $0) }
    )

    let sleepingTask = Task {
        try await Task.sleep(for: .seconds(60))
    }

    try await UnattendedInstaller.stopRunningVM(vm, runTask: sleepingTask)

    await #expect(throws: CancellationError.self) {
        try await sleepingTask.value
    }
}

@MainActor
@Test("unattended install never signals another process that already holds the VM lock")
func unattendedInstallDoesNotStopOtherProcessVMWhenAlreadyRunning() async throws {
    let (root, context) = try makeUnattendedTestFixture()
    defer { try? FileManager.default.removeItem(at: root) }

    let ready = Pipe()
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/usr/bin/perl")
    process.arguments = [
        "-e",
        """
        $| = 1;
        open(my $file, '<', $ARGV[0]) or die $!;
        flock($file, 6) or die $!;
        print '1';
        sleep 60;
        """,
        context.dir.configPath.path,
    ]
    process.standardOutput = ready
    try process.run()
    let childPID = process.processIdentifier
    defer {
        kill(childPID, SIGKILL)
        process.waitUntilExit()
    }
    let readyHandle = ready.fileHandleForReading
    _ = await Task.detached {
        readyHandle.readData(ofLength: 1)
    }.value

    let owner = try #require(RunOwner.current(childPID))
    try owner.save(context.dir.runOwnerURL)
    #expect(RunOwner.lockHeld(context.dir.configPath.url) == true)

    let vm = MockVM(
        vmDirContext: context,
        virtualizationServiceFactory: { _ in MockVMVirtualizationService() },
        vncServiceFactory: { MockVNCService(vmDirectory: $0) }
    )
    let config = UnattendedConfig(bootWait: 0, bootCommands: [])

    await #expect(throws: VMError.self) {
        try await UnattendedInstaller().install(vm: vm, config: config)
    }

    // Even direct stopRunningVM on a failed lock-acquisition task must not touch the external owner.
    let failedRun = Task {
        try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil)
    }
    await #expect(throws: VMError.self) {
        try await UnattendedInstaller.stopRunningVM(vm, runTask: failedRun)
    }

    #expect(process.isRunning)
    #expect(RunOwner.lockHeld(context.dir.configPath.url) == true)
    #expect(RunOwner.load(context.dir.runOwnerURL) == owner)
}

@MainActor
@Test("stopRunningVM propagates virtualization stop failures instead of swallowing them")
func stopRunningVMPropagatesStopFailure() async throws {
    let (root, context) = try makeUnattendedTestFixture()
    defer { try? FileManager.default.removeItem(at: root) }

    let started = AsyncSignal()
    let service = DelayedStopVirtualizationService(
        stopDelay: .milliseconds(20),
        stopError: VMError.internalError("Simulated framework stop failure"),
        onStart: { started.signal() }
    )
    let vm = MockVM(
        vmDirContext: context,
        virtualizationServiceFactory: { _ in service },
        vncServiceFactory: { MockVNCService(vmDirectory: $0) }
    )

    let logs = LogCapture()
    try await logs.capture {
        let runTask = Task {
            try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil)
        }
        await started.wait()

        await #expect(throws: VMError.self) {
            try await UnattendedInstaller.stopRunningVM(vm, runTask: runTask)
        }
    }

    #expect(logs.stderr.contains("Failed to stop VM during cancellation cleanup"))
    #expect(!logs.stderr.contains("Failed in VM.run"))
}

@MainActor
@Test("stopRunningVM propagates background fatal guest stops")
func stopRunningVMPropagatesBackgroundFatalStop() async throws {
    let (root, context) = try makeUnattendedTestFixture()
    defer { try? FileManager.default.removeItem(at: root) }

    let started = AsyncSignal()
    let service = DelayedStopVirtualizationService(stopDelay: .zero) {
        started.signal()
    }
    let vm = MockVM(
        vmDirContext: context,
        virtualizationServiceFactory: { _ in service },
        vncServiceFactory: { MockVNCService(vmDirectory: $0) }
    )

    let runTask = Task {
        try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil)
    }
    await started.wait()

    service.simulateFatalStop()
    _ = await runTask.result

    await #expect(throws: VMError.self) {
        try await UnattendedInstaller.stopRunningVM(vm, runTask: runTask)
    }
}

@MainActor
@Test("stopping during VNC setup cancels cleanly without starting or stopping the guest")
func stoppingDuringVNCSetupExitsWithoutStartingOrStoppingGuest() async throws {
    let (root, context) = try makeUnattendedTestFixture()
    defer { try? FileManager.default.removeItem(at: root) }

    let service = DelayedStopVirtualizationService(stopDelay: .zero)
    let vnc = SuspendingVNCService(vmDirectory: context.dir)
    let vm = MockVM(
        vmDirContext: context,
        virtualizationServiceFactory: { _ in service },
        vncServiceFactory: { _ in vnc }
    )

    let logs = LogCapture()
    try await logs.capture {
        let runTask = Task {
            try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil)
        }
        await vnc.waitUntilStartEntered()
        #expect(service.startCallCount == 0)

        let stopTask = Task {
            try await UnattendedInstaller.stopRunningVM(vm, runTask: runTask)
        }
        try await waitForCondition { runTask.isCancelled }

        vnc.resumeStart()
        try await stopTask.value
    }

    #expect(service.startCallCount == 0)
    #expect(service.stopCallCount == 0)
    #expect(vnc.stopCallCount == 1)
    #expect(RunOwner.lockHeld(context.dir.configPath.url) == false)
    #expect(RunOwner.load(context.dir.runOwnerURL) == nil)
    #expect(!logs.stderr.contains("Failed in VM.run"))
    #expect(!logs.stderr.contains("Failed to stop VM"))
    #expect(!logs.stderr.contains("CancellationError"))
    #expect(logs.stdout.contains("INFO: VM lifecycle cancelled"))
}

@MainActor
@Test("waitForIPAddress ignores stale DHCP leases while VM startup retries fail")
func waitForIPAddressIgnoresStaleLeaseUntilVMRunsAndSurfacesRetryError() async throws {
    let (root, context) = try makeUnattendedTestFixture()
    defer { try? FileManager.default.removeItem(at: root) }

    let vm = MockVM(
        vmDirContext: context,
        virtualizationServiceFactory: { _ in MockVMVirtualizationService() },
        vncServiceFactory: { MockVNCService(vmDirectory: $0) }
    )

    var polls = 0
    await #expect(throws: VMError.self) {
        _ = try await UnattendedInstaller.waitForIPAddress(
            vm: vm,
            timeoutSeconds: 60,
            pollInterval: .milliseconds(10),
            ipLookup: { _ in "192.168.64.99" },
            backgroundError: {
                polls += 1
                return polls >= 3
                    ? VMError.internalError("Failed to lock auxiliary storage")
                    : nil
            }
        )
    }
    #expect(polls == 3)
    #expect(vm.hasRunningService == false)
}

@MainActor
@Test("stopRunningVM finishes teardown and propagates caller cancellation")
func stopRunningVMThrowsCancellationAfterTeardownWhenCallerIsCancelled() async throws {
    let (root, context) = try makeUnattendedTestFixture()
    defer { try? FileManager.default.removeItem(at: root) }

    let started = AsyncSignal()
    let stopEntered = AsyncSignal()
    let allowStopFinish = AsyncSignal()
    let service = DelayedStopVirtualizationService(
        stopDelay: .zero,
        stopGate: allowStopFinish,
        onStart: { started.signal() },
        onStopEntered: { stopEntered.signal() }
    )
    let vm = MockVM(
        vmDirContext: context,
        virtualizationServiceFactory: { _ in service },
        vncServiceFactory: { MockVNCService(vmDirectory: $0) }
    )

    let runTask = Task {
        try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil)
    }
    await started.wait()

    let callerTask = Task { @MainActor in
        try await UnattendedInstaller.stopRunningVM(vm, runTask: runTask)
    }
    await stopEntered.wait()
    callerTask.cancel()
    allowStopFinish.signal()

    await #expect(throws: CancellationError.self) {
        try await callerTask.value
    }

    #expect(service.stopCallCount == 1)
    #expect(service.state == .stopped)
    #expect(RunOwner.lockHeld(context.dir.configPath.url) == false)
    #expect(RunOwner.load(context.dir.runOwnerURL) == nil)
}
