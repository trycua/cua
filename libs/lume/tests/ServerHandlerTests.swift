import Foundation
import Testing
import Virtualization

@testable import lume

private func details(
  _ name: String, os: String, status: String = "running", location: String = "home"
) -> VMDetails {
  VMDetails(
    name: name,
    os: os,
    cpuCount: 1,
    memorySize: 1024,
    diskSize: DiskSize(allocated: 0, total: 1024),
    display: "1024x768",
    status: status,
    vncUrl: nil,
    ipAddress: nil,
    locationName: location
  )
}

@MainActor
@Test("Starting a macOS guest is refused when the host runs the most macOS guests")
func runVMRefusesMacOSGuestAtLimit() {
  let running = [details("mac-a", os: "macOS"), details("mac-b", os: "macOS")]
  let count = Server.runningMacOSGuestCount(running, excluding: details("mac-c", os: "macOS"))
  #expect(count == Server.maxRunningMacOSGuests)
  #expect(
    Server.macOSGuestCapacityError(targetOS: "macOS", runningMacOSGuests: count)
      == "VM start rejected: host limit of 2 running macOS guests reached")
  #expect(Server.macOSGuestCapacityError(targetOS: "macOS", runningMacOSGuests: 1) == nil)
}

@MainActor
@Test("Linux guests are never refused and do not count toward the macOS guest limit")
func runVMIgnoresLinuxGuestsForTheLimit() {
  let running = [
    details("linux-a", os: "linux"),
    details("linux-b", os: "linux"),
    details("linux-c", os: "linux"),
    details("mac-a", os: "macOS"),
    details("mac-stopped", os: "macOS", status: "stopped"),
  ]
  let count = Server.runningMacOSGuestCount(running, excluding: details("mac-b", os: "macOS"))
  #expect(count == 1)
  #expect(Server.macOSGuestCapacityError(targetOS: "macOS", runningMacOSGuests: count) == nil)
  #expect(
    Server.macOSGuestCapacityError(
      targetOS: "linux", runningMacOSGuests: Server.maxRunningMacOSGuests) == nil)
  // A VM is not counted against its own start.
  #expect(
    Server.runningMacOSGuestCount(running, excluding: details("mac-a", os: "macOS")) == 0)
}

@MainActor
@Test("A running macOS guest with the same name in another storage location counts toward the limit")
func runVMCountsSameNameInAnotherLocation() {
  let running = [
    details("mac-a", os: "macOS", location: "external"),
    details("mac-b", os: "macOS"),
  ]
  let count = Server.runningMacOSGuestCount(
    running, excluding: details("mac-a", os: "macOS", status: "stopped"))
  #expect(count == Server.maxRunningMacOSGuests)
}

@MainActor
@Test("The directory lume_run_vm shares has the tag that macOS guests mount by themselves")
func mcpSharedDirectoryUsesAutomountTag() throws {
  let directory = FileManager.default.temporaryDirectory
    .appendingPathComponent("lume-mcp-share-\(UUID().uuidString)")
  try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
  defer { try? FileManager.default.removeItem(at: directory) }

  let shared = try LumeMCPServer.sharedDirectories(["shared_dir": .string(directory.path)])
  #expect(shared.map(\.hostPath) == [directory.path])
  #expect(shared.map(\.tag) == [VZVirtioFileSystemDeviceConfiguration.macOSGuestAutomountTag])
  #expect(shared.map(\.readOnly) == [false])
  #expect(try LumeMCPServer.sharedDirectories([:]).isEmpty)
  #expect(throws: (any Error).self) {
    try LumeMCPServer.sharedDirectories(["shared_dir": .string(directory.path + "/missing")])
  }
}

@MainActor
private final class GuestStopVMFactory: VMFactory {
  private(set) var services: [MockVMVirtualizationService] = []

  func createVM(vmDirContext: VMDirContext, imageLoader: ImageLoader?) throws -> VM {
    MockVM(
      vmDirContext: vmDirContext,
      virtualizationServiceFactory: { [unowned self] _ in
        let service = MockVMVirtualizationService()
        self.services.append(service)
        return service
      },
      vncServiceFactory: { MockVNCService(vmDirectory: $0) }
    )
  }
}

@MainActor
@Test("A macOS guest that stopped by itself is not counted as running")
func guestStoppedVMIsNotCountedAsRunning() async throws {
  // The VM lives in a throwaway directory addressed by path, so the test
  // never reads or changes the user's Lume configuration.
  let storage = FileManager.default.temporaryDirectory
    .appendingPathComponent(UUID().uuidString)
  try FileManager.default.createDirectory(at: storage, withIntermediateDirectories: true)
  defer { try? FileManager.default.removeItem(at: storage) }

  let home = Home(fileManager: .default)
  let factory = GuestStopVMFactory()
  let controller = LumeController(home: home, vmFactory: factory)

  let name = "guest-stop-\(UUID().uuidString.prefix(8).lowercased())"
  let vmDir = try home.getVMDirectoryFromPath(name, storagePath: storage.path)
  try FileManager.default.createDirectory(at: vmDir.dir.url, withIntermediateDirectories: true)
  try Data(repeating: 0, count: 1024).write(to: vmDir.diskPath.url)
  try Data(repeating: 0, count: 1024).write(to: vmDir.nvramPath.url)
  var config = try VMConfig(
    os: "macOS", cpuCount: 1, memorySize: 1024, diskSize: 1024, display: "1024x768")
  config.setMacAddress("00:11:22:33:44:56")
  try vmDir.saveConfig(config)

  let run = Task { @MainActor in
    try await controller.runVM(
      name: name, noDisplay: true, storage: storage.path, vncPolicy: .disabled)
  }
  let clock = ContinuousClock()
  let deadline = clock.now.advanced(by: .seconds(5))
  while factory.services.first?.state != .running, clock.now < deadline {
    try await Task.sleep(for: .milliseconds(10))
  }
  let service = try #require(factory.services.first)
  #expect(service.state == .running)
  #expect(Server.runningMacOSGuestCount(try controller.runningVMs(storage: storage.path)) == 1)

  // The guest powers itself off; nothing calls stop.
  service.simulateGuestStop()
  try await run.value

  #expect(try controller.runningVMs(storage: storage.path).isEmpty)
  #expect(SharedVM.shared.liveVMs(named: name).isEmpty)
}
