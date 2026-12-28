import Foundation

/// Real `ContainerGrower` that attaches the raw image with hdiutil and grows the
/// main APFS container with `diskutil apfs resizeContainer`. Falls back to
/// pre-growing the partition entry (Plan B) if the one-shot grow (Plan A) will
/// not fill the adjacent gap on its own.
@MainActor
final class DiskutilContainerGrower: ContainerGrower {
  private let makeSession: (_ diskPath: String) -> DiskImageSession

  init(
    makeSession: @escaping (_ diskPath: String) -> DiskImageSession = {
      DiskImageSession(diskPath: $0)
    }
  ) {
    self.makeSession = makeSession
  }

  func inspect(diskPath: URL) throws {
    let session = makeSession(diskPath.path)
    let attached: Bool
    do {
      attached = try session.isAttached()
    } catch {
      throw DiskResizeError.commandFailed(
        command: "Checking whether disk.img is already attached",
        output: "\(error.localizedDescription) The disk was not modified.")
    }
    if attached { throw DiskResizeError.imageAttached }

    let wholeDisk = try session.attach(readWrite: false)
    try session.detachAfter {
      let container = try session.apfsContainer(forMainPartitionOf: wholeDisk)
      let list = try session.runPlist(
        "/usr/sbin/diskutil", ["apfs", "list", "-plist", container])
      if try Self.isEncrypted(container: container, in: list) {
        throw DiskResizeError.fileVaultEnabled
      }
    }
  }

  func grow(diskPath: URL, newRecoveryFirstLBA: UInt64) throws {
    let handle = try FileHandle(forReadingFrom: diskPath)
    let fileSize =
      (try FileManager.default.attributesOfItem(atPath: diskPath.path)[.size]
      as? NSNumber)?.uint64Value ?? 0
    let table = try GPTTable.read(from: handle, fileSizeBytes: fileSize)
    try handle.close()
    let mainStart = table.entries[MacDiskLayout.mainIndex].startingLBA
    guard newRecoveryFirstLBA > mainStart else {
      throw DiskResizeError.unsupportedLayout(
        "relocated recovery partition would start before the main partition")
    }
    let expectedSize = try GPTTable.byteOffset(ofLBA: newRecoveryFirstLBA - mainStart)

    // Plan A: diskutil normally stretches both P2 and its APFS container.
    if try resizeContainer(diskPath: diskPath, expectedSize: expectedSize) { return }

    Logger.info("resizeContainer did not fill the gap; pre-growing partition 2")
    try preGrowMainPartition(diskPath: diskPath, upToLBA: newRecoveryFirstLBA - 1)
    guard try resizeContainer(diskPath: diskPath, expectedSize: expectedSize) else {
      throw DiskResizeError.verificationFailed(
        "APFS physical store did not reach \(expectedSize) bytes")
    }
  }

  // MARK: - diskutil

  private func resizeContainer(diskPath: URL, expectedSize: UInt64) throws -> Bool {
    let session = makeSession(diskPath.path)
    let wholeDisk = try session.attach(readWrite: true)
    return try session.detachAfter {
      defer { session.unmountDiskIfMounted() }
      do {
        _ = try session.run(
          "/usr/sbin/diskutil", ["apfs", "resizeContainer", "\(wholeDisk)s2", "0"])
        let container = try session.apfsContainer(forMainPartitionOf: wholeDisk)
        let list = try session.runPlist(
          "/usr/sbin/diskutil", ["apfs", "list", "-plist", container])
        let matching = Self.containerEntry(container, in: list)
        let actualSize = (matching?["CapacityCeiling"] as? NSNumber)?.uint64Value ?? 0
        return actualSize >= expectedSize
      } catch DiskImageError.commandFailed(let command, let output) {
        if looksLikeDirtyContainer(output) {
          throw DiskResizeError.apfsCheckFailed(output)
        }
        throw DiskResizeError.commandFailed(command: command, output: output)
      }
    }
  }

  private func preGrowMainPartition(diskPath: URL, upToLBA endLBA: UInt64) throws {
    let handle = try FileHandle(forUpdating: diskPath)
    defer { try? handle.close() }
    let fileSize =
      ((try? FileManager.default.attributesOfItem(atPath: diskPath.path))?[.size]
      as? NSNumber)?.uint64Value ?? 0
    var table = try GPTTable.read(from: handle, fileSizeBytes: fileSize)
    // Validate we still have the expected layout (recovery already relocated).
    _ = try MacDiskLayout.fingerprint(table, fileSizeBytes: fileSize)
    guard endLBA > table.entries[MacDiskLayout.mainIndex].endingLBA else { return }
    table.entries[MacDiskLayout.mainIndex].endingLBA = endLBA
    try table.write(to: handle)
    try GPT.fullSync(handle)
  }

  private static func containerEntry(_ container: String, in list: [String: Any])
    -> [String: Any]?
  {
    let containers = list["Containers"] as? [[String: Any]] ?? []
    return containers.first {
      ($0["ContainerReference"] as? String) == container
        || ($0["APFSContainerReference"] as? String) == container
    }
  }

  /// Whether any volume of `container` is encrypted, from `diskutil apfs list`.
  /// Throws unless the encryption state of every volume is known.
  static func isEncrypted(container: String, in list: [String: Any]) throws -> Bool {
    func unreadable(_ reason: String) -> DiskResizeError {
      .commandFailed(
        command: "Checking disk.img for FileVault",
        output: "\(reason) The disk was not modified.")
    }
    guard let entry = containerEntry(container, in: list) else {
      throw unreadable("diskutil did not list APFS container \(container).")
    }
    guard let volumes = entry["Volumes"] as? [[String: Any]], !volumes.isEmpty else {
      throw unreadable("diskutil did not list the volumes of APFS container \(container).")
    }
    var encrypted = false
    for volume in volumes {
      guard let fileVault = volume["FileVault"] as? Bool,
        let encryption = volume["Encryption"] as? Bool
      else {
        throw unreadable("diskutil did not report the encryption state of a volume.")
      }
      encrypted = encrypted || fileVault || encryption
    }
    return encrypted
  }

  private func looksLikeDirtyContainer(_ output: String) -> Bool {
    let lowered = output.lowercased()
    return lowered.contains("could not be verified")
      || lowered.contains("fsck")
      || lowered.contains("not appear to be")
      || lowered.contains("run first aid")
      || lowered.contains("volume is not clean")
  }
}
