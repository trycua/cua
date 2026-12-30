import Foundation
import Testing

@testable import lume

@MainActor
private final class QuietPresenter: VMDisplayPresenter {
  private(set) var showCount = 0
  func show(context: VMDisplayContext) async throws { showCount += 1 }
  func hide() {}
}

private func makeStateTestDirectory() throws -> (URL, VMDirContext) {
  let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
  try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
  let directory = VMDirectory(Path(root.path))
  try Data(repeating: 0, count: 1024).write(to: directory.diskPath.url)
  try Data(repeating: 0, count: 1024).write(to: directory.nvramPath.url)
  var config = try VMConfig(
    os: "mock-os", cpuCount: 1, memorySize: 1024, diskSize: 1024, display: "1024x768")
  config.setMacAddress("00:11:22:33:44:55")
  try directory.saveConfig(config)
  return (
    root,
    VMDirContext(dir: directory, config: config, home: Home(fileManager: .default), storage: nil)
  )
}

/// Checks `condition` a number of times instead of until a deadline: tests that run
/// at the same time can hold the main actor for longer than any deadline, and the
/// condition cannot become true meanwhile.
@MainActor
private func waitFor(_ condition: @escaping @MainActor () -> Bool) async throws {
  for _ in 0..<3000 {
    if condition() { return }
    try await Task.sleep(for: .milliseconds(10))
  }
  Issue.record("Timed out waiting for asynchronous VM state")
}

@MainActor
private func makeVM(_ context: VMDirContext, services: [MockVMVirtualizationService])
  -> (MockVM, QuietPresenter)
{
  var pending = services
  let presenter = QuietPresenter()
  let vm = MockVM(
    vmDirContext: context,
    virtualizationServiceFactory: { _ in pending.removeFirst() },
    vncServiceFactory: { MockVNCService(vmDirectory: $0) },
    displayPresenterFactory: { _, _ in presenter }
  )
  return (vm, presenter)
}

@MainActor
@Test("A run resumes the VM's saved state instead of booting it, and consumes the state")
func runResumesSavedState() async throws {
  let (root, context) = try makeStateTestDirectory()
  defer { try? FileManager.default.removeItem(at: root) }
  try Data("state".utf8).write(to: context.dir.statePath.url)

  let service = MockVMVirtualizationService()
  let (vm, presenter) = makeVM(context, services: [service])
  let run = Task { try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil) }
  try await waitFor { presenter.showCount == 1 }

  #expect(service.restoredStates.map(\.path) == [context.dir.statePath.path])
  #expect(service.startCallCount == 0)
  #expect(service.resumeCallCount == 1)
  #expect(!context.dir.hasSavedState())
  service.simulateGuestStop()
  try await run.value
}

@MainActor
@Test("The disk of a suspended guest of any system is not grown", arguments: [false, true])
func savedStateBlocksDiskGrowth(dryRun: Bool) throws {
  let (root, context) = try makeStateTestDirectory()
  defer { try? FileManager.default.removeItem(at: root) }
  try Data("state".utf8).write(to: context.dir.statePath.url)

  let (vm, _) = makeVM(context, services: [])
  #expect(throws: DiskResizeError.self) {
    try vm.resizeDiskSafely(to: 4096, options: DiskResizeOptions(dryRun: dryRun))
  }
  #expect(try Data(contentsOf: context.dir.diskPath.url).count == 1024)
  #expect(context.dir.hasSavedState())

  try context.dir.discardSavedState()
  try vm.resizeDiskSafely(to: 4096, options: DiskResizeOptions(dryRun: dryRun))
  #expect(try Data(contentsOf: context.dir.diskPath.url).count == (dryRun ? 1024 : 4096))
}

@MainActor
@Test("A state that does not restore boots the VM instead and is dropped")
func unrestorableStateBoots() async throws {
  let (root, context) = try makeStateTestDirectory()
  defer { try? FileManager.default.removeItem(at: root) }
  try Data("state".utf8).write(to: context.dir.statePath.url)

  let refusing = MockVMVirtualizationService()
  await refusing.configure(shouldFail: true)
  let fresh = MockVMVirtualizationService()
  let (vm, presenter) = makeVM(context, services: [refusing, fresh])
  let run = Task { try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil) }
  try await waitFor { presenter.showCount == 1 }

  #expect(refusing.restoredStates.isEmpty)
  #expect(fresh.startCallCount == 1)
  #expect(!context.dir.hasSavedState())
  fresh.simulateGuestStop()
  try await run.value
}

@MainActor
@Test("The saved state is gone before the guest runs, so a killed lume cannot resume it twice")
func savedStateIsConsumedBeforeTheGuestRuns() async throws {
  let (root, context) = try makeStateTestDirectory()
  defer { try? FileManager.default.removeItem(at: root) }
  try Data("state".utf8).write(to: context.dir.statePath.url)

  let service = MockVMVirtualizationService()
  var stateAtResume: [Bool] = []
  service.onResume = { stateAtResume.append(context.dir.hasSavedState()) }
  let (vm, presenter) = makeVM(context, services: [service])
  let run = Task { try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil) }
  try await waitFor { presenter.showCount == 1 }

  #expect(stateAtResume == [false])
  service.simulateGuestStop()
  try await run.value
}

@MainActor
@Test(
  "A VM whose saved state cannot be removed does not run", arguments: [false, true])
func unremovableStateRefusesToRun(recoveryMode: Bool) async throws {
  let (root, context) = try makeStateTestDirectory()
  let state = context.dir.statePath
  try Data("state".utf8).write(to: state.url)
  try FileManager.default.setAttributes([.immutable: true], ofItemAtPath: state.path)
  defer {
    try? FileManager.default.setAttributes([.immutable: false], ofItemAtPath: state.path)
    try? FileManager.default.removeItem(at: root)
  }

  // Recovery mode boots cold; otherwise the state is restored.
  let service = MockVMVirtualizationService()
  let (vm, presenter) = makeVM(context, services: [service, MockVMVirtualizationService()])
  let run = Task {
    try await vm.run(
      displayMode: .none, sharedDirectories: [], mount: nil, recoveryMode: recoveryMode)
  }
  let watchdog = Task {
    // Without the refusal the guest runs until it is stopped.
    try await waitFor { presenter.showCount == 1 || !vm.isRunActive }
    service.simulateGuestStop()
  }
  await #expect(throws: VMDirectoryError.self) { try await run.value }
  try await watchdog.value

  #expect(service.startCallCount == 0)
  #expect(service.resumeCallCount == 0)
  #expect(service.state == .stopped)
  #expect(context.dir.hasSavedState())
}

@MainActor
@Test("Suspend saves the running VM's state next to its disk and stops it")
func suspendSavesStateAndStops() async throws {
  let (root, context) = try makeStateTestDirectory()
  defer { try? FileManager.default.removeItem(at: root) }

  let service = MockVMVirtualizationService()
  let (vm, presenter) = makeVM(context, services: [service])
  let run = Task { try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil) }
  try await waitFor { presenter.showCount == 1 }

  try await vm.suspend()
  try await run.value
  #expect(service.pauseCallCount == 1)
  #expect(service.savedStates.count == 1)
  #expect(service.stopCallCount == 1)
  #expect(context.dir.hasSavedState())
  // Written under a temporary name and moved into place.
  #expect(service.savedStates.first?.lastPathComponent == "state.vzvmsave.partial")
  #expect(
    !FileManager.default.fileExists(atPath: context.dir.statePath.path + ".partial"))
}

@MainActor
@Test("A failed save keeps the VM running and leaves no state")
func failedSaveKeepsRunning() async throws {
  let (root, context) = try makeStateTestDirectory()
  defer { try? FileManager.default.removeItem(at: root) }

  let service = MockVMVirtualizationService()
  let (vm, presenter) = makeVM(context, services: [service])
  let run = Task { try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil) }
  try await waitFor { presenter.showCount == 1 }

  await service.configure(shouldFail: true)
  await #expect(throws: (any Error).self) { try await vm.suspend() }
  #expect(!context.dir.hasSavedState())
  #expect(service.stopCallCount == 0)
  await service.configure(shouldFail: false)
  service.simulateGuestStop()
  try await run.value
}

@MainActor
@Test("A suspend whose stop fails keeps the VM running and leaves no state")
func failedStopAfterSaveKeepsRunning() async throws {
  let (root, context) = try makeStateTestDirectory()
  defer { try? FileManager.default.removeItem(at: root) }

  let service = MockVMVirtualizationService()
  let (vm, presenter) = makeVM(context, services: [service])
  let run = Task { try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil) }
  try await waitFor { presenter.showCount == 1 }

  service.stopError = VMError.internalError("stop failed")
  await #expect(throws: (any Error).self) { try await vm.suspend() }
  #expect(service.state == .running)
  #expect(!context.dir.hasSavedState())
  #expect(vm.isRunActive)

  service.stopError = nil
  try await vm.stop()
  try await run.value
}

@MainActor
@Test("A suspend whose guest ends during the stop keeps the saved state")
func guestEndingDuringSuspendKeepsState() async throws {
  let (root, context) = try makeStateTestDirectory()
  defer { try? FileManager.default.removeItem(at: root) }

  let service = MockVMVirtualizationService()
  let (vm, presenter) = makeVM(context, services: [service])
  let run = Task { try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil) }
  try await waitFor { presenter.showCount == 1 }

  service.stopError = VMError.internalError("stop failed")
  service.stateAfterFailedStop = .stopped
  try await vm.suspend()
  #expect(context.dir.hasSavedState())
  #expect(!vm.isRunActive)
  _ = await run.result
}

@MainActor
@Test("A run does not count as over before its session is cleaned up")
func cleanupIsNotSplit() async throws {
  let (root, context) = try makeStateTestDirectory()
  defer { try? FileManager.default.removeItem(at: root) }

  let service = MockVMVirtualizationService()
  let (vm, presenter) = makeVM(context, services: [service])
  let vnc = try #require(vm.vncService as? MockVNCService)
  let run = Task {
    try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil, clipboard: true)
  }
  try await waitFor { presenter.showCount == 1 }

  // `run` returns, and frees the VM for the next run, once it sees that the
  // session is over: nothing of the old session may be cleaned up after that.
  let watch = Task { @MainActor in
    while vm.isRunActive { await Task.yield() }
    return vnc.stopCallCount
  }
  try await vm.stop()
  #expect(await watch.value == 1)
  try await run.value
}

@MainActor
@Test("A stop that arrives while the state is being restored waits for it, then stops the VM")
func stopDuringRestoreWaits() async throws {
  let (root, context) = try makeStateTestDirectory()
  defer { try? FileManager.default.removeItem(at: root) }
  try Data("state".utf8).write(to: context.dir.statePath.url)

  let service = MockVMVirtualizationService()
  service.restoreDelayNanos = 300_000_000
  let (vm, _) = makeVM(context, services: [service])
  let run = Task { try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil) }
  try await Task.sleep(for: .milliseconds(50))
  try await vm.stop()
  try await run.value

  #expect(service.restoredStates.count == 1)
  #expect(service.stopCallCount == 1)
  #expect(service.state == .stopped)
}

@MainActor
@Test("A stop that arrives while the VNC server starts leaves no guest running")
func stopDuringVNCStartWaits() async throws {
  let (root, context) = try makeStateTestDirectory()
  defer { try? FileManager.default.removeItem(at: root) }

  let service = MockVMVirtualizationService()
  let (vm, _) = makeVM(context, services: [service])
  let vnc = try #require(vm.vncService as? MockVNCService)
  vnc.startDelayNanos = 300_000_000
  let run = Task { try await vm.run(displayMode: .none, sharedDirectories: [], mount: nil) }
  try await waitFor { vnc.startCallCount == 1 }
  #expect(service.startCallCount == 0)
  try await vm.stop()
  try await run.value

  #expect(service.startCallCount == 1)
  #expect(service.state == .stopped)
  #expect(!vnc.isRunning)
  #expect(!vm.isRunActive)
}
