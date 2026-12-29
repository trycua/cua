import Darwin
import Foundation

/// Errors thrown by ``DiskImageSession`` when a low-level disk command fails.
enum DiskImageError: Error, LocalizedError {
  case commandFailed(command: String, output: String)
  case unexpectedOutput(String)
  case detachFailed(device: String, diskPath: String, output: String)
  case cleanupFailed(original: String, cleanup: String)

  var errorDescription: String? {
    switch self {
    case .commandFailed(let command, let output):
      return "\(command) failed: \(output)"
    case .unexpectedOutput(let details):
      return details
    case .detachFailed(let device, let diskPath, let output):
      return
        "Could not detach \(diskPath) from the host (\(device)). Do not start the VM until `hdiutil detach \(device)` succeeds. Details: \(output)"
    case .cleanupFailed(let original, let cleanup):
      return "\(original) Cleanup also failed: \(cleanup)"
    }
  }
}

/// Wraps the `hdiutil`/`diskutil` machinery used to work on a stopped VM's raw
/// `disk.img` offline: attach it as a block device, inspect its partitions,
/// resolve the main APFS container, and detach it again.
///
/// The attach/detach/`run`/`runPlist`/`parseWholeDisk`/`apfsContainer` helpers
/// were originally private to `MacOSOfflineSetupPatcher`; they are extracted
/// here so both the unattended patcher and the disk-resize engine share one
/// audited implementation.
final class DiskImageSession {
  /// Runs an executable with arguments and returns its output, throwing if it
  /// exits non-zero.
  typealias CommandRunner = (_ executable: String, _ arguments: [String]) throws -> String

  let diskPath: String
  private let commandRunner: CommandRunner
  private let detachRetryDelay: TimeInterval

  /// The attached whole-disk node (e.g. `disk4`) once ``attach()`` succeeds.
  private(set) var attachedWholeDisk: String?

  init(
    diskPath: String,
    detachRetryDelay: TimeInterval = 0.5,
    commandRunner: @escaping CommandRunner = DiskImageSession.runProcess
  ) {
    self.diskPath = diskPath
    self.detachRetryDelay = detachRetryDelay
    self.commandRunner = commandRunner
  }

  // MARK: - Attach / detach

  /// Returns true if this image is already attached anywhere on the host.
  /// Throws if the host's list of attached images cannot be read.
  func isAttached() throws -> Bool {
    try attachedImage() != nil
  }

  /// This image's entry in `hdiutil info`, or nil if it is not attached.
  private func attachedImage() throws -> [String: Any]? {
    let plist = try runPlist("/usr/bin/hdiutil", ["info", "-plist"])
    guard let images = plist["images"] as? [[String: Any]] else {
      throw DiskImageError.unexpectedOutput("hdiutil info did not list the attached images")
    }
    let target = URL(fileURLWithPath: diskPath).resolvingSymlinksInPath().path
    for image in images {
      guard let imagePath = image["image-path"] as? String else {
        throw DiskImageError.unexpectedOutput("hdiutil info listed an image without a path")
      }
      if URL(fileURLWithPath: imagePath).resolvingSymlinksInPath().path == target {
        return image
      }
    }
    return nil
  }

  /// Attaches the image without mounting any volumes and records the
  /// whole-disk node. Returns the node name (e.g. `disk4`).
  @discardableResult
  func attach(readWrite: Bool = true) throws -> String {
    var args = ["attach"]
    args.append(readWrite ? "-readwrite" : "-readonly")
    args.append(contentsOf: ["-nomount", diskPath])
    let output = try run("/usr/bin/hdiutil", args)
    guard let wholeDisk = Self.parseWholeDisk(from: output) else {
      return try detachAfter {
        attachedWholeDisk = try findAttachedWholeDisk()
        throw DiskImageError.unexpectedOutput(
          "Could not determine attached disk from hdiutil output")
      }
    }
    attachedWholeDisk = wholeDisk
    return wholeDisk
  }

  /// Detaches the attached whole disk. Retries a few times because diskutil
  /// may briefly hold the device open (e.g. after auto-mounting a volume),
  /// then falls back to `-force`.
  ///
  /// Throws `DiskImageError.detachFailed` and keeps ``attachedWholeDisk`` when
  /// the host still has the image attached: booting a VM from it then would let
  /// host and guest write to the same disk.
  func detach() throws {
    guard let wholeDisk = attachedWholeDisk else { return }
    let device = "/dev/\(wholeDisk)"
    for _ in 0..<3 {
      if (try? run("/usr/bin/hdiutil", ["detach", device])) != nil {
        attachedWholeDisk = nil
        return
      }
      Thread.sleep(forTimeInterval: detachRetryDelay)
    }
    do {
      try run("/usr/bin/hdiutil", ["detach", "-force", device])
    } catch {
      // hdiutil also fails when the device is already gone. Only a readable
      // image list without this image proves that.
      guard (try? isAttached()) == false else {
        throw DiskImageError.detachFailed(
          device: device, diskPath: diskPath, output: error.localizedDescription)
      }
    }
    attachedWholeDisk = nil
  }

  /// Runs `body`, then detaches. A failed detach is always reported, together
  /// with the error from `body` if there was one.
  func detachAfter<T>(_ body: () throws -> T) throws -> T {
    let result: T
    do {
      result = try body()
    } catch let bodyError {
      do {
        try detach()
      } catch {
        throw DiskImageError.cleanupFailed(
          original: bodyError.localizedDescription, cleanup: error.localizedDescription)
      }
      throw bodyError
    }
    try detach()
    return result
  }

  /// Finds the whole-disk node of this image in `hdiutil info`, for when
  /// `hdiutil attach` succeeded but its textual output could not be parsed.
  private func findAttachedWholeDisk() throws -> String? {
    guard let image = try attachedImage() else { return nil }
    let entities = image["system-entities"] as? [[String: Any]] ?? []
    let wholeDisks = entities.filter {
      ($0["dev-entry"] as? String)?.range(
        of: "^/dev/disk[0-9]+$", options: .regularExpression) != nil
    }
    let match =
      wholeDisks.first { ($0["content-hint"] as? String) == "GUID_partition_scheme" }
      ?? wholeDisks.first
    guard let device = match?["dev-entry"] as? String else {
      throw DiskImageError.unexpectedOutput(
        "\(diskPath) is attached to the host, but its device is unknown")
    }
    return device.replacingOccurrences(of: "/dev/", with: "")
  }

  /// Best-effort `diskutil unmountDisk` in case diskutil auto-mounted volumes
  /// while we were attached. Safe to call even if nothing is mounted.
  func unmountDiskIfMounted() {
    guard let wholeDisk = attachedWholeDisk else { return }
    _ = try? run("/usr/sbin/diskutil", ["unmountDisk", "force", "/dev/\(wholeDisk)"])
  }

  // MARK: - Partition inspection

  /// Parses the whole-disk node from `hdiutil attach` output (the line whose
  /// second field is `GUID_partition_scheme`).
  static func parseWholeDisk(from hdiutilOutput: String) -> String? {
    for line in hdiutilOutput.split(separator: "\n") {
      let fields = line.split(whereSeparator: { $0 == " " || $0 == "\t" })
      guard fields.count >= 2 else { continue }
      if fields[1] == "GUID_partition_scheme" {
        return fields[0].replacingOccurrences(of: "/dev/", with: "")
      }
    }
    return nil
  }

  /// Resolves the APFS container reference backing the main partition
  /// (`<wholeDisk>s2`) of an attached macOS disk.
  func apfsContainer(forMainPartitionOf wholeDisk: String) throws -> String {
    let plist = try runPlist("/usr/sbin/diskutil", ["info", "-plist", "\(wholeDisk)s2"])
    guard let container = plist["APFSContainerReference"] as? String else {
      throw DiskImageError.unexpectedOutput(
        "Could not find APFS container for \(wholeDisk)s2")
    }
    return container
  }

  // MARK: - Process helpers

  func runPlist(_ executable: String, _ arguments: [String]) throws -> [String: Any] {
    let output = try run(executable, arguments)
    guard let data = output.data(using: .utf8),
      let plist = try PropertyListSerialization.propertyList(
        from: data, options: [], format: nil) as? [String: Any]
    else {
      throw DiskImageError.unexpectedOutput(
        "Command did not return a plist: \(executable) \(arguments.joined(separator: " "))")
    }
    return plist
  }

  @discardableResult
  func run(_ executable: String, _ arguments: [String]) throws -> String {
    try commandRunner(executable, arguments)
  }

  static func runProcess(_ executable: String, _ arguments: [String]) throws -> String {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: executable)
    process.arguments = arguments

    let output = Pipe()
    process.standardOutput = output
    process.standardError = output

    try process.run()
    let combined = try output.fileHandleForReading.readToEnd() ?? Data()
    process.waitUntilExit()
    let outputString = String(data: combined, encoding: .utf8) ?? ""

    guard process.terminationStatus == 0 else {
      throw DiskImageError.commandFailed(
        command: "\(executable) \(arguments.joined(separator: " "))",
        output: outputString)
    }

    return outputString
  }
}
