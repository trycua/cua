import Foundation
import Testing

@testable import lume

@MainActor
private final class TimestampTestVMFactory: VMFactory {
    func createVM(vmDirContext: VMDirContext, imageLoader: ImageLoader?) throws -> VM {
        MockVM(
            vmDirContext: vmDirContext,
            virtualizationServiceFactory: { _ in MockVMVirtualizationService() },
            vncServiceFactory: { MockVNCService(vmDirectory: $0) }
        )
    }
}

private func makeStorageDir() throws -> URL {
    let dir = FileManager.default.temporaryDirectory
        .appendingPathComponent("lume-created-at-tests-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    return dir
}

private func seedVM(
    name: String,
    in storage: URL,
    includeSavedState: Bool = false
) throws -> VMDirectory {
    let vmDir = VMDirectory(Path(storage.appendingPathComponent(name).path))
    try FileManager.default.createDirectory(at: vmDir.dir.url, withIntermediateDirectories: true)
    try Data(repeating: 0x11, count: 1024).write(to: vmDir.diskPath.url)
    try Data(repeating: 0x22, count: 1024).write(to: vmDir.nvramPath.url)
    if includeSavedState {
        try Data("saved state".utf8).write(to: vmDir.statePath.url)
    }
    try vmDir.saveConfig(
        VMConfig(
            os: "macOS",
            cpuCount: 2,
            memorySize: 2 * 1024 * 1024 * 1024,
            diskSize: 1024,
            macAddress: "02:00:00:00:00:10",
            display: "1024x768",
            hardwareModel: Data(repeating: 0x33, count: 32),
            machineIdentifier: Data(repeating: 0x44, count: 32)
        )
    )
    return vmDir
}

@MainActor
@Test("VMDetails createdAt stays stable across directory writes and rename")
func createdAtStableAcrossWritesAndRename() throws {
    let storage = try makeStorageDir()
    defer { try? FileManager.default.removeItem(at: storage) }

    let vmDir = try seedVM(name: "cua-base-seed", in: storage)
    let expected = 1_700_000_123.25
    try FileManager.default.setAttributes(
        [.creationDate: Date(timeIntervalSince1970: expected)],
        ofItemAtPath: vmDir.dir.path
    )

    let controller = LumeController(home: Home(fileManager: .default), vmFactory: TimestampTestVMFactory())
    let first = try controller.getDetails(name: "cua-base-seed", storage: storage.path)
    #expect(first.createdAt == expected)

    // Writing files inside the VM directory updates mtime, not the directory creation date.
    try Data("marker".utf8).write(to: vmDir.dir.url.appendingPathComponent("note.txt"))
    let afterWrite = try controller.getDetails(name: "cua-base-seed", storage: storage.path)
    #expect(afterWrite.createdAt == expected)

    let listed = try controller.list(storage: storage.path)
    #expect(listed.first(where: { $0.name == "cua-base-seed" })?.createdAt == expected)

    let vm = try controller.get(name: "cua-base-seed", storage: storage.path)
    #expect(vm.details.createdAt == expected)

    try controller.renameVM(name: "cua-base-seed", newName: "cua-base-renamed", storage: storage.path)
    let renamed = try controller.getDetails(name: "cua-base-renamed", storage: storage.path)
    #expect(renamed.createdAt == expected)
}

@MainActor
@Test("Cloned VMs get their own creation timestamp instead of inheriting the source's")
func cloneGetsOwnCreatedAt() throws {
    let storage = try makeStorageDir()
    defer { try? FileManager.default.removeItem(at: storage) }

    let sourceDir = try seedVM(name: "source-vm", in: storage, includeSavedState: true)
    let sourceTimestamp = 1_650_000_000.0
    try FileManager.default.setAttributes(
        [.creationDate: Date(timeIntervalSince1970: sourceTimestamp)],
        ofItemAtPath: sourceDir.dir.path
    )

    let controller = LumeController(home: Home(fileManager: .default), vmFactory: TimestampTestVMFactory())
    try controller.clone(
        name: "source-vm",
        newName: "cua-ckpt-plain",
        sourceLocation: storage.path,
        destLocation: storage.path
    )
    try controller.clone(
        name: "source-vm",
        newName: "cua-ckpt-saved",
        sourceLocation: storage.path,
        destLocation: storage.path,
        withSavedState: true
    )

    let sourceDetails = try controller.getDetails(name: "source-vm", storage: storage.path)
    let plainDetails = try controller.getDetails(name: "cua-ckpt-plain", storage: storage.path)
    let savedDetails = try controller.getDetails(name: "cua-ckpt-saved", storage: storage.path)

    #expect(sourceDetails.createdAt == sourceTimestamp)
    let plainCreatedAt = try #require(plainDetails.createdAt)
    let savedCreatedAt = try #require(savedDetails.createdAt)
    #expect(plainCreatedAt > sourceTimestamp)
    #expect(savedCreatedAt > sourceTimestamp)
}

@Test("creationTimestamp returns nil for missing or epoch-zero directories and JSON encodes conditionally")
func creationTimestampMissingAndEncoding() throws {
    let storage = try makeStorageDir()
    defer { try? FileManager.default.removeItem(at: storage) }

    let missingDir = VMDirectory(Path(storage.appendingPathComponent("does-not-exist").path))
    #expect(missingDir.creationTimestamp() == nil)

    let epochDir = VMDirectory(Path(storage.appendingPathComponent("epoch-zero").path))
    try FileManager.default.createDirectory(at: epochDir.dir.url, withIntermediateDirectories: true)
    try FileManager.default.setAttributes(
        [.creationDate: Date(timeIntervalSince1970: 0)],
        ofItemAtPath: epochDir.dir.path
    )
    #expect(epochDir.creationTimestamp() == nil)

    let withoutTimestamp = VMDetails(
        name: "no-ts",
        os: "macOS",
        cpuCount: 2,
        memorySize: 1024,
        diskSize: DiskSize(allocated: 0, total: 1024),
        display: "1024x768",
        status: "stopped",
        vncUrl: nil,
        ipAddress: nil,
        locationName: "home"
    )
    let encodedWithout = try JSONEncoder().encode(withoutTimestamp)
    let objectWithout = try #require(
        JSONSerialization.jsonObject(with: encodedWithout) as? [String: Any]
    )
    #expect(objectWithout["createdAt"] == nil)

    let withTimestamp = VMDetails(
        name: "with-ts",
        os: "macOS",
        cpuCount: 2,
        memorySize: 1024,
        diskSize: DiskSize(allocated: 0, total: 1024),
        display: "1024x768",
        status: "stopped",
        vncUrl: nil,
        ipAddress: nil,
        locationName: "home",
        createdAt: 1_700_000_000.5
    )
    let encodedWith = try JSONEncoder().encode(withTimestamp)
    let decodedWith = try JSONDecoder().decode(VMDetails.self, from: encodedWith)
    #expect(decodedWith.createdAt == 1_700_000_000.5)
}
