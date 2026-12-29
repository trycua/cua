import Darwin
import Foundation
import Testing
import Virtualization

@testable import lume

/// A storage root with an outside directory that nothing may touch.
private final class StorageFixture {
    let base: URL
    let root: URL
    let outside: URL
    var storage: String { root.path }

    init() throws {
        base = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-storage-\(UUID().uuidString)")
        root = base.appendingPathComponent("root")
        outside = base.appendingPathComponent("outside")
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: outside, withIntermediateDirectories: true)
        try makeVM(at: outside, disk: "outside")
    }

    deinit { try? FileManager.default.removeItem(at: base) }

    func directory(_ name: String) throws -> VMDirectory {
        try VMStorage.directory(named: name, in: Path(root.path))
    }

    @discardableResult
    func makeVM(_ name: String, disk: String) throws -> VMDirectory {
        let vm = try directory(name)
        try makeVM(at: vm.dir.url, disk: disk)
        return vm
    }

    func makeVM(at url: URL, disk: String) throws {
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
        let vm = VMDirectory(Path(url.path))
        try Data(disk.utf8).write(to: vm.diskPath.url)
        try Data("nvram".utf8).write(to: vm.nvramPath.url)
        try vm.saveConfig(
            VMConfig(os: "linux", cpuCount: 1, memorySize: 1024, diskSize: 1024, display: "1024x768"))
    }

    func staged(_ name: String, disk: String) throws -> URL {
        let url = base.appendingPathComponent(name)
        try makeVM(at: url, disk: disk)
        return url
    }

    func disk(_ name: String) throws -> String {
        try String(contentsOf: root.appendingPathComponent("\(name)/disk.img"), encoding: .utf8)
    }

    func link(_ name: String) throws {
        try FileManager.default.createSymbolicLink(
            at: root.appendingPathComponent(name), withDestinationURL: outside)
    }

    func requireOutsideUntouched() throws {
        #expect(try String(contentsOf: outside.appendingPathComponent("disk.img"), encoding: .utf8) == "outside")
    }

    /// VM directories and staged content left in the storage root.
    func directories() throws -> [String] {
        try FileManager.default.contentsOfDirectory(atPath: root.path)
            .filter { !$0.hasSuffix(".resize.guard") }.sorted()
    }
}

private struct UnusableVMFactory: VMFactory {
    struct Failure: Error {}
    @MainActor
    func createVM(vmDirContext: VMDirContext, imageLoader: ImageLoader?) throws -> VM {
        throw Failure()
    }
}

struct VMStorageTests {
    private let fixture: StorageFixture
    init() throws { fixture = try StorageFixture() }

    @Test("a VM name cannot leave the storage root",
          arguments: ["", ".", "..", "../outside", "a/b", "/etc", "a\0b", "a\nb",
                      ".lume-staging-x", String(repeating: "a", count: 201)])
    func invalidNames(name: String) throws {
        #expect(throws: HomeError.self) { try fixture.directory(name) }
        #expect(throws: HomeError.self) {
            try Home().getVMDirectoryFromPath(name, storagePath: fixture.storage)
        }
        #expect(throws: HomeError.self) { try Home().getVMDirectory(name, storage: fixture.storage) }
        #expect(throws: HomeError.self) { try Home().getVMDirectory(name) }
        #expect(throws: HomeError.self) { try Home().getVMDirectory(name, storage: "ephemeral") }
    }

    @Test("ordinary names stay valid",
          arguments: ["vm", "macos-tahoe_latest", "my vm", "a.b", "..a", "%2e%2e", "\u{e9}t\u{e9}"])
    func validNames(name: String) throws {
        #expect(try fixture.directory(name).name == name)
    }

    @Test("a VM keeps its canonical path when its storage is created")
    func canonicalPathBeforeCreation() throws {
        let fm = FileManager.default
        let root = fm.temporaryDirectory.appendingPathComponent("lume-canonical-\(UUID().uuidString)")
        defer { try? fm.removeItem(at: root) }
        let real = root.appendingPathComponent("real")
        let link = root.appendingPathComponent("link")
        try fm.createDirectory(at: real, withIntermediateDirectories: true)
        try fm.createSymbolicLink(at: link, withDestinationURL: real)
        let vm = VMDirectory(Path(link.appendingPathComponent("new/storage/vm").path))
        let before = vm.canonicalPath
        #expect(before.hasSuffix("/real/new/storage/vm"))
        try fm.createDirectory(at: vm.dir.url, withIntermediateDirectories: true)
        #expect(vm.canonicalPath == before)
    }

    @Test("a symbolic link or a file in a VM's place is refused")
    func linkInPlace() throws {
        try fixture.link("linked")
        #expect(throws: HomeError.self) { try fixture.directory("linked") }
        try Data().write(to: fixture.root.appendingPathComponent("file"))
        #expect(throws: HomeError.self) { try fixture.directory("file") }
        // A storage root that is itself a link stays usable.
        let alias = fixture.base.appendingPathComponent("alias")
        try FileManager.default.createSymbolicLink(at: alias, withDestinationURL: fixture.root)
        try fixture.makeVM("vm", disk: "vm")
        #expect(try VMStorage.directory(named: "vm", in: Path(alias.path)).initialized())
    }

    @Test("deleting never follows a link that took the VM's place")
    func deleteLink() throws {
        let vm = try fixture.makeVM("vm", disk: "vm")
        try FileManager.default.moveItem(
            at: fixture.root.appendingPathComponent("vm"), to: fixture.base.appendingPathComponent("moved"))
        try fixture.link("vm")
        #expect(throws: HomeError.self) { try vm.delete() }
        try fixture.requireOutsideUntouched()
    }

    @Test("deleting removes the VM and links inside it, not what they name")
    func deleteWithInnerLink() throws {
        let vm = try fixture.makeVM("vm", disk: "vm")
        try FileManager.default.createSymbolicLink(
            at: vm.dir.url.appendingPathComponent("link"), withDestinationURL: fixture.outside)
        try vm.delete()
        #expect(try fixture.directories().isEmpty)
        try fixture.requireOutsideUntouched()
    }

    @Test("a name is created once, and the loser removes nothing")
    @MainActor
    func createOnce() throws {
        let vm = try fixture.directory("vm")
        let first = try CreatedVMDirectory(creating: vm)
        #expect(throws: HomeError.self) { try CreatedVMDirectory(creating: vm) }
        #expect(vm.exists())

        // After the first one is gone, another VM with the name is not its to remove.
        let staged = try fixture.staged("other", disk: "other")
        try VMStorage.install(staged, at: vm, replacing: first.identity)
        try first.remove()
        #expect(try fixture.disk("vm") == "other")
    }

    @Test("a created directory can be replaced by the finished VM and then undone")
    @MainActor
    func replaceCreated() throws {
        let vm = try fixture.directory("vm")
        let created = try CreatedVMDirectory(creating: vm)
        try created.replace(with: try fixture.staged("finished", disk: "finished"))
        #expect(try fixture.disk("vm") == "finished")
        #expect(try fixture.directories() == ["vm"])
        try created.remove()
        #expect(try fixture.directories().isEmpty)
    }

    @Test("installing never overwrites a VM unless it replaces exactly that one")
    func installConflicts() throws {
        let vm = try fixture.makeVM("vm", disk: "old")
        let staged = try fixture.staged("new", disk: "new")
        #expect(throws: HomeError.self) { try VMStorage.install(staged, at: vm) }
        #expect(throws: HomeError.self) {
            try VMStorage.install(
                staged, at: vm, replacing: DirectoryIdentity(device: 1, inode: 1))
        }
        #expect(try fixture.disk("vm") == "old")
        #expect(FileManager.default.fileExists(atPath: staged.path))

        let current = try #require(try VMStorage.identity(of: vm))
        try VMStorage.install(staged, at: vm, replacing: current)
        #expect(try fixture.disk("vm") == "new")
        #expect(try fixture.directories() == ["vm"])
        #expect(!FileManager.default.fileExists(atPath: staged.path))
    }

    @Test("a missing replacement leaves the existing VM alone")
    func installMissing() throws {
        let vm = try fixture.makeVM("vm", disk: "old")
        #expect(throws: HomeError.self) {
            try vm.install(fixture.base.appendingPathComponent("missing"), replacing: true)
        }
        #expect(try fixture.disk("vm") == "old")
    }

    @Test("a running VM is not replaced")
    func installWhileRunning() throws {
        let vm = try fixture.makeVM("vm", disk: "running")
        let staged = try fixture.staged("new", disk: "new")

        // As `VM.run` holds it.
        let shared = try #require(try vm.tryAcquireResizeGuard(exclusive: false))
        #expect(throws: DiskResizeError.self) { try vm.install(staged, replacing: true) }
        flock(shared.fileDescriptor, LOCK_UN)
        try shared.close()

        let run = try FileHandle(forWritingTo: vm.configPath.url)
        #expect(flock(run.fileDescriptor, LOCK_EX | LOCK_NB) == 0)
        #expect(throws: DiskResizeError.self) { try vm.install(staged, replacing: true) }
        #expect(try fixture.disk("vm") == "running")
        try run.close()

        try vm.install(staged, replacing: true)
        #expect(try fixture.disk("vm") == "new")
    }

    // MARK: - Clone

    @Test("a failed clone leaves nothing behind and refuses links in the source")
    func cloneFailure() throws {
        let home = Home()
        let source = try fixture.makeVM("source", disk: "source")
        try FileManager.default.removeItem(at: source.nvramPath.url)
        try FileManager.default.createSymbolicLink(
            at: source.nvramPath.url,
            withDestinationURL: fixture.outside.appendingPathComponent("disk.img"))
        #expect(throws: HomeError.self) {
            try home.cloneVMDirectory(
                from: "source", to: "copy", sourceLocation: fixture.storage, destLocation: fixture.storage)
        }
        #expect(try fixture.directories() == ["source"])

        try FileManager.default.removeItem(at: source.nvramPath.url)
        try Data("nvram".utf8).write(to: source.nvramPath.url)
        try home.cloneVMDirectory(
            from: "source", to: "copy", sourceLocation: fixture.storage, destLocation: fixture.storage)
        #expect(try fixture.directories() == ["copy", "source"])
        #expect(try fixture.disk("copy") == "source")
    }

    @Test("a clone onto an existing VM keeps that VM")
    func cloneOntoExisting() throws {
        try fixture.makeVM("source", disk: "source")
        try fixture.makeVM("existing", disk: "existing")
        #expect(throws: HomeError.self) {
            try Home().cloneVMDirectory(
                from: "source", to: "existing", sourceLocation: fixture.storage,
                destLocation: fixture.storage)
        }
        #expect(try fixture.disk("existing") == "existing")
    }

    @Test("a clone that cannot get its own identity is removed")
    @MainActor
    func cloneIdentityFailure() throws {
        let source = try fixture.makeVM("source", disk: "source")
        try Data("not json".utf8).write(to: source.configPath.url)
        let controller = LumeController(home: Home())
        #expect(throws: VMDirectoryError.self) {
            try controller.clone(
                name: "source", newName: "copy", sourceLocation: fixture.storage,
                destLocation: fixture.storage)
        }
        #expect(try fixture.directories() == ["source"])
    }

    @Test("a VM directory error says what went wrong")
    func directoryErrorMessage() {
        let error: Error = VMDirectoryError.diskOperationFailed("could not sync VM directory")
        #expect(
            error.localizedDescription == "Disk operation failed: could not sync VM directory")
    }

    // MARK: - Create, delete and rename through the controller

    @Test("a failed create removes only its own directory")
    @MainActor
    func createFailure() async throws {
        let controller = LumeController(home: Home(), vmFactory: UnusableVMFactory())
        func create(_ name: String) async throws {
            try await controller.create(
                name: name, os: "linux", diskSize: 1024, cpuCount: 1, memorySize: 1024,
                display: "1024x768", ipsw: nil, storage: fixture.storage)
        }
        await #expect(throws: UnusableVMFactory.Failure.self) { try await create("new") }
        #expect(try fixture.directories().isEmpty)

        try fixture.makeVM("existing", disk: "existing")
        await #expect(throws: VMError.self) { try await create("existing") }
        #expect(try fixture.disk("existing") == "existing")

        try fixture.link("linked")
        await #expect(throws: HomeError.self) { try await create("linked") }
        await #expect(throws: HomeError.self) { try await create("../outside") }
        try fixture.requireOutsideUntouched()
    }

    @Test("delete refuses names and links that lead outside the storage root")
    @MainActor
    func controllerDelete() async throws {
        let controller = LumeController(home: Home())
        try fixture.link("linked")
        for name in ["../outside", "linked", ".."] {
            await #expect(throws: HomeError.self) {
                try await controller.delete(name: name, storage: fixture.storage)
            }
        }
        try fixture.requireOutsideUntouched()
        try fixture.makeVM("vm", disk: "vm")
        try await controller.delete(name: "vm", storage: fixture.storage)
        #expect(try fixture.directories() == ["linked"])
    }

    @Test("rename refuses a target outside the storage root")
    @MainActor
    func controllerRename() throws {
        let controller = LumeController(home: Home())
        try fixture.makeVM("vm", disk: "vm")
        for target in ["../moved", "..", ".hidden", "a/b"] {
            #expect(throws: (any Error).self) {
                try controller.renameVM(name: "vm", newName: target, storage: fixture.storage)
            }
        }
        try controller.renameVM(name: "vm", newName: "renamed", storage: fixture.storage)
        #expect(try fixture.directories() == ["renamed"])
    }

    @Test("a cancelled pull keeps a VM that something else created meanwhile")
    @MainActor
    func cancelledPullKeepsForeignVM() async throws {
        let vm = try fixture.directory("vm")
        let task = Task { @MainActor in
            try await LumeController.removingNewVMDirectoryOnFailure(vm) { _ in
                try fixture.makeVM("vm", disk: "foreign")
                throw CancellationError()
            }
        }
        await #expect(throws: CancellationError.self) { try await task.value }
        #expect(try fixture.disk("vm") == "foreign")
    }

    // MARK: - Images

    @Test("an image with a link is refused")
    func imageWithLink() throws {
        let image = try fixture.staged("image", disk: "disk")
        try GCSImageRegistry.requireOrdinaryFiles(in: image)
        let nested = image.appendingPathComponent("nested")
        try FileManager.default.createDirectory(at: nested, withIntermediateDirectories: true)
        try FileManager.default.createSymbolicLink(
            at: nested.appendingPathComponent("disk.img"), withDestinationURL: fixture.outside)
        #expect(throws: GCSRegistryError.self) { try GCSImageRegistry.requireOrdinaryFiles(in: image) }
    }
}

struct OCIReferenceTests {
    @Test("only canonical digests are accepted")
    func digests() throws {
        try OCIReference.validateDigest("sha256:" + String(repeating: "0a", count: 32))
        try OCIReference.validateDigest("sha512:" + String(repeating: "f", count: 128))
        for digest in [
            "", "sha256", "sha256:", "sha256:abc", "../../../x", "sha256:../../../../x",
            "sha256:" + String(repeating: "A", count: 64), "md5:" + String(repeating: "a", count: 32),
            "sha256:" + String(repeating: "a", count: 64) + "/..",
            "sha256:" + String(repeating: "a", count: 64) + ":x",
        ] {
            #expect(throws: PullError.self) { try OCIReference.validateDigest(digest) }
        }
    }

    @Test("repository names and tags cannot be path components like '..'")
    func names() throws {
        for name in ["trycua", "trycua/macos-tahoe-cua", "Org_1/a.b/c"] {
            try OCIReference.validateRepository(name)
        }
        for name in ["", "..", "a/../b", "/a", "a//b", ".hidden", "a b", "a?b"] {
            #expect(throws: PullError.self) { try OCIReference.validateRepository(name) }
        }
        try OCIReference.validateTag("latest")
        for tag in ["", "../x", "a/b", ".x"] {
            #expect(throws: PullError.self) { try OCIReference.validateTag(tag) }
        }
        #expect(throws: PullError.self) { try RegistryFactory.createRegistry(organization: "../../x") }
    }
}
