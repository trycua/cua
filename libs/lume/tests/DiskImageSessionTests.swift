import Foundation
import Testing

@testable import lume

/// Answers hdiutil and diskutil the way a host with one attachable image does.
private final class FakeDiskHost {
  static let device = "/dev/disk9"
  static let container = "disk10"

  let diskPath = "/nonexistent/lume-\(UUID().uuidString)/disk.img"
  var attached = false
  var detachFails = false
  var forceDetachFails = false
  /// `hdiutil detach` reports an error although the device is gone.
  var detachReportsFalseError = false
  var attachOutputIsReadable = true
  /// Replaces the plist of `hdiutil info`; the string "invalid" is no plist.
  var infoOutput: String?
  var infoFails = false
  var volumes: Any? = [["FileVault": false, "Encryption": false, "Roles": ["Data"], "DeviceIdentifier": "disk10s1"]]
  var listedContainer = FakeDiskHost.container
  var resizeFails = false
  var mountPoint = ""
  private(set) var calls: [String] = []

  func session() -> DiskImageSession {
    DiskImageSession(diskPath: diskPath, detachRetryDelay: 0, commandRunner: run)
  }

  func run(_ executable: String, _ arguments: [String]) throws -> String {
    let tool = URL(fileURLWithPath: executable).lastPathComponent
    let call = ([tool] + arguments).joined(separator: " ")
    calls.append(call)
    func fail(_ output: String) -> DiskImageError { .commandFailed(command: call, output: output) }

    switch (tool, arguments[0]) {
    case ("hdiutil", "attach"):
      attached = true
      return attachOutputIsReadable
        ? "\(Self.device) \tGUID_partition_scheme\n\(Self.device)s2\tApple_APFS\n" : "surprise\n"
    case ("hdiutil", "detach"):
      if detachReportsFalseError {
        attached = false
        throw fail("No such file or directory")
      }
      if arguments.contains("-force") ? forceDetachFails : detachFails { throw fail("Resource busy") }
      attached = false
      return ""
    case ("hdiutil", "info"):
      if infoFails { throw fail("hdiutil: info failed") }
      if let infoOutput { return infoOutput }
      let entities = [
        ["dev-entry": "\(Self.device)s2", "content-hint": "Apple_APFS"],
        ["dev-entry": "/dev/\(Self.container)"],
        ["dev-entry": Self.device, "content-hint": "GUID_partition_scheme"],
      ]
      return try plist([
        "images": attached ? [["image-path": diskPath, "system-entities": entities]] : []
      ])
    case ("diskutil", "info"):
      return try plist(["APFSContainerReference": Self.container, "MountPoint": mountPoint])
    case ("diskutil", "apfs") where arguments[1] == "list":
      var entry: [String: Any] = ["ContainerReference": listedContainer, "CapacityCeiling": Int64.max]
      entry["Volumes"] = volumes
      return try plist(["Containers": [entry]])
    case ("diskutil", "apfs") where resizeFails:
      throw fail("resize refused")
    default:
      return ""
    }
  }

  private func plist(_ value: [String: Any]) throws -> String {
    let data = try PropertyListSerialization.data(fromPropertyList: value, format: .xml, options: 0)
    return String(decoding: data, as: UTF8.self)
  }
}

/// The error `body` throws; records an issue if that is not an `E`.
private func caught<E: Error, T>(_ type: E.Type, _ body: () throws -> T) -> E? {
  do {
    _ = try body()
    Issue.record("expected \(type), but nothing was thrown")
  } catch let error as E {
    return error
  } catch {
    Issue.record("expected \(type), got \(error)")
  }
  return nil
}

private func isDetachFailure(_ error: Error?) -> Bool {
  if case .detachFailed = error as? DiskImageError { return true }
  return false
}

@Suite("DiskImageSession detach")
struct DiskImageSessionTests {
  @Test("a failed detach throws and keeps the attached state, so it can be retried")
  func failedDetachThrows() throws {
    let host = FakeDiskHost()
    host.detachFails = true
    host.forceDetachFails = true
    let session = host.session()
    try session.attach()

    let error = caught(DiskImageError.self) { try session.detach() }
    #expect(isDetachFailure(error))
    #expect(session.attachedWholeDisk == "disk9")
    #expect(host.calls.contains("hdiutil detach -force /dev/disk9"))

    host.detachFails = false
    try session.detach()
    #expect(session.attachedWholeDisk == nil)
    #expect(!host.attached)
  }

  @Test("a forced detach that works clears the state")
  func forcedDetach() throws {
    let host = FakeDiskHost()
    host.detachFails = true
    let session = host.session()
    try session.attach()
    try session.detach()
    #expect(session.attachedWholeDisk == nil)
  }

  @Test("a detach error counts as success only when the image list proves it is gone")
  func alreadyGone() throws {
    let host = FakeDiskHost()
    host.detachReportsFalseError = true
    let session = host.session()
    try session.attach()
    host.infoFails = true
    #expect(throws: DiskImageError.self) { try session.detach() }
    #expect(session.attachedWholeDisk == "disk9")
    host.infoFails = false
    try session.detach()
    #expect(session.attachedWholeDisk == nil)
  }

  @Test("detachAfter reports the detach failure along with the error from its body")
  func detachAfterReportsBoth() throws {
    let host = FakeDiskHost()
    host.detachFails = true
    host.forceDetachFails = true
    let session = host.session()
    try session.attach()
    let error = caught(DiskImageError.self) {
      try session.detachAfter { throw DiskResizeError.fileVaultEnabled }
    }
    let description = error?.localizedDescription ?? ""
    #expect(description.contains("FileVault"))
    #expect(description.contains("Could not detach"))
  }

  @Test("unreadable attach output detaches the image, and says so when it cannot")
  func unreadableAttachOutput() throws {
    let host = FakeDiskHost()
    host.attachOutputIsReadable = false
    #expect(throws: DiskImageError.self) { try host.session().attach() }
    #expect(!host.attached)
    #expect(host.calls.last == "hdiutil detach /dev/disk9")

    host.detachFails = true
    host.forceDetachFails = true
    let session = host.session()
    let error = caught(DiskImageError.self) { try session.attach() }
    #expect(error?.localizedDescription.contains("Could not detach") == true)
    #expect(session.attachedWholeDisk == "disk9")
  }
}

@MainActor
@Suite("Offline setup patcher detach")
struct OfflineSetupPatcherDetachTests {
  private func withVolume(_ body: (FakeDiskHost, MacOSOfflineSetupPatcher) throws -> Void) throws {
    let volume = FileManager.default.temporaryDirectory
      .appendingPathComponent("lume-patcher-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: volume) }
    let users = volume.appendingPathComponent("private/var/db/dslocal/nodes/Default/users")
    try FileManager.default.createDirectory(at: users, withIntermediateDirectories: true)

    let host = FakeDiskHost()
    host.mountPoint = volume.path
    try body(host, MacOSOfflineSetupPatcher(makeSession: { _ in host.session() }))
  }

  @Test("patching succeeds only after the disk is detached")
  func success() throws {
    try withVolume { host, patcher in
      try patcher.patchDisk(at: host.diskPath)
      #expect(!host.attached)
    }
  }

  private func withVM(_ body: (VM) throws -> Void) throws {
    let storage = FileManager.default.temporaryDirectory
      .appendingPathComponent("lume-patcher-vm-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: storage) }
    let directory = VMDirectory(Path(storage.path).directory("vm"))
    try FileManager.default.createDirectory(at: directory.dir.url, withIntermediateDirectories: true)
    let config = try VMConfig(os: "macOS", display: "1024x768")
    try directory.saveConfig(config)
    try body(
      MockVM(
        vmDirContext: VMDirContext(dir: directory, config: config, home: Home(), storage: nil),
        virtualizationServiceFactory: { _ in MockVMVirtualizationService() },
        vncServiceFactory: { MockVNCService(vmDirectory: $0) }))
  }

  @Test("the VM cannot start while its disk is patched")
  func patchHoldsVM() throws {
    try withVolume { host, _ in
      try withVM { vm in
        let directory = vm.vmDirContext.dir
        var wasReserved = false
        let patcher = MacOSOfflineSetupPatcher(makeSession: { _ in
          // What a run takes first.
          wasReserved = (try? directory.tryAcquireResizeGuard(exclusive: false)) == .some(nil)
          return host.session()
        })
        try patcher.patch(vm: vm)
        #expect(wasReserved)
        #expect(!host.attached)
        LockFile.release(try directory.acquireExclusiveUse())
      }
    }
  }

  @Test("a VM that runs or is starting is not patched")
  func patchRefusesRun() throws {
    try withVolume { host, patcher in
      try withVM { vm in
        let directory = vm.vmDirContext.dir
        let starting = try #require(try directory.tryAcquireResizeGuard(exclusive: false))
        #expect(throws: VMError.self) { try patcher.patch(vm: vm) }
        LockFile.release(starting)
        let running = try #require(try directory.tryAcquireRunLock())
        #expect(throws: VMError.self) { try patcher.patch(vm: vm) }
        running.release()
        #expect(host.calls.isEmpty)
      }
    }
  }

  @Test("a failed detach fails the patch, so the installer does not boot the VM")
  func detachFailure() throws {
    try withVolume { host, patcher in
      host.detachFails = true
      host.forceDetachFails = true
      let error = caught(DiskImageError.self) { try patcher.patchDisk(at: host.diskPath) }
      #expect(isDetachFailure(error))
    }
  }

  @Test("a failed detach after a failed mount is reported too")
  func mountAndDetachFailure() throws {
    try withVolume { host, patcher in
      host.volumes = nil
      host.detachFails = true
      host.forceDetachFails = true
      let error = caught(DiskImageError.self) { try patcher.patchDisk(at: host.diskPath) }
      #expect(error?.localizedDescription.contains("Data volume") == true)
      #expect(error?.localizedDescription.contains("Could not detach") == true)
    }
  }
}

@MainActor
@Suite("DiskutilContainerGrower safety checks")
struct DiskutilContainerGrowerTests {
  private func inspect(_ host: FakeDiskHost) throws {
    try DiskutilContainerGrower(makeSession: { _ in host.session() })
      .inspect(diskPath: URL(fileURLWithPath: host.diskPath))
  }

  private nonisolated static let unreadableInfo = [
    "invalid",
    "<plist version=\"1.0\"><dict/></plist>",
    "<plist version=\"1.0\"><dict><key>images</key><array><dict/></array></dict></plist>",
  ]

  @Test("a detached, unencrypted image passes and is detached again")
  func passes() throws {
    let host = FakeDiskHost()
    try inspect(host)
    #expect(!host.attached)
  }

  @Test("an image that is already attached is refused")
  func alreadyAttached() {
    let host = FakeDiskHost()
    host.attached = true
    let error = caught(DiskResizeError.self) { try inspect(host) }
    guard case .imageAttached = error else {
      Issue.record("expected .imageAttached, got \(String(describing: error))")
      return
    }
  }

  @Test("an unreadable list of attached images stops before attaching", arguments: unreadableInfo)
  func unreadableAttachState(output: String) {
    let host = FakeDiskHost()
    host.infoOutput = output
    #expect(throws: DiskResizeError.self) { try inspect(host) }
    #expect(!host.calls.contains { $0.hasPrefix("hdiutil attach") })
  }

  @Test("a failing hdiutil info stops before attaching")
  func failingInfo() {
    let host = FakeDiskHost()
    host.infoFails = true
    #expect(throws: DiskResizeError.self) { try inspect(host) }
    #expect(!host.calls.contains { $0.hasPrefix("hdiutil attach") })
  }

  @Test("an encrypted volume is refused")
  func encrypted() {
    for key in ["FileVault", "Encryption"] {
      let host = FakeDiskHost()
      var volume = ["FileVault": false, "Encryption": false]
      volume[key] = true
      host.volumes = [volume]
      let error = caught(DiskResizeError.self) { try inspect(host) }
      guard case .fileVaultEnabled = error else {
        Issue.record("expected .fileVaultEnabled, got \(String(describing: error))")
        return
      }
      #expect(!host.attached)
    }
  }

  @Test("an unknown encryption state is refused")
  func unknownEncryption() {
    let known = ["FileVault": false, "Encryption": false]
    let unreadable: [Any?] = [
      nil, [[String: Bool]](), "volumes", [[String: Bool]()], [known, ["FileVault": false]],
      [["FileVault": "no", "Encryption": "no"]],
    ]
    for volumes in unreadable {
      let host = FakeDiskHost()
      host.volumes = volumes
      #expect(throws: DiskResizeError.self) { try inspect(host) }
      #expect(!host.attached)
    }
    let host = FakeDiskHost()
    host.listedContainer = "disk77"
    #expect(throws: DiskResizeError.self) { try inspect(host) }
  }

  @Test("inspect fails when the image cannot be detached")
  func inspectDetachFailure() {
    let host = FakeDiskHost()
    host.detachFails = true
    host.forceDetachFails = true
    let error = caught(DiskImageError.self) { try inspect(host) }
    #expect(isDetachFailure(error))
  }

  @Test("grow fails when the image cannot be detached, also after a failed resize")
  func growDetachFailure() throws {
    let (url, table) = try GPTFixtures.makeDisk(fillRecovery: false)
    defer { GPTFixtures.remove(url) }
    for resizeFails in [false, true] {
      let host = FakeDiskHost()
      let grower = DiskutilContainerGrower(makeSession: { _ in host.session() })
      if !resizeFails {
        try grower.grow(diskPath: url, newRecoveryFirstLBA: table.entries[2].startingLBA)
        #expect(!host.attached)
      }
      host.resizeFails = resizeFails
      host.detachFails = true
      host.forceDetachFails = true
      let error = caught(DiskImageError.self) {
        try grower.grow(diskPath: url, newRecoveryFirstLBA: table.entries[2].startingLBA)
      }
      #expect(error?.localizedDescription.contains("Could not detach") == true)
      #expect(error?.localizedDescription.contains("resize refused") == resizeFails)
    }
  }
}
