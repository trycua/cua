import ArgumentParser
import Foundation
import Testing

@testable import lume

@MainActor
private final class StorageVMFactory: VMFactory {
    private(set) var directories: [VMDirectory] = []

    func createVM(vmDirContext: VMDirContext, imageLoader: ImageLoader?) throws -> VM {
        directories.append(vmDirContext.dir)
        return MockVM(
            vmDirContext: vmDirContext,
            virtualizationServiceFactory: { _ in throw VMError.internalError("not started") },
            vncServiceFactory: { MockVNCService(vmDirectory: $0) })
    }
}

/// Records the pull it is asked for, and fails it.
private final class RefusingRegistry: ImageRegistry, @unchecked Sendable {
    private(set) var pulls: [String] = []

    func pull(
        image: String, name: String?, locationName: String?, force: Bool,
        progressHandler: PullProgressHandler?
    ) async throws -> VMDirectory {
        pulls.append("\(image) as \(name ?? "nil")")
        throw VMError.internalError("no such image")
    }

    func push(
        vmDirPath: String, imageName: String, tags: [String], chunkSizeMb: Int, verbose: Bool,
        dryRun: Bool, reassemble: Bool, singleLayer: Bool, legacy: Bool
    ) async throws {}

    func getImages() async throws -> [CachedImage] { [] }
}

/// The controller with settings of its own: locations `home` and `ssd`.
@MainActor
struct LumeControllerStorageTests {
    private final class Folder {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-storage-\(UUID().uuidString)")
        deinit { try? FileManager.default.removeItem(at: url) }
    }

    private let folder = Folder()
    private let settings: SettingsManager
    private let factory = StorageVMFactory()
    private let registry = RefusingRegistry()
    private let controller: LumeController

    init() throws {
        let url = folder.url
        settings = SettingsManager(layout: {
            LumeLayout.resolve(channel: .local, environment: ["LUME_HOME": url.path], userHome: url)
        })
        try settings.setHomeDirectory(path: url.appendingPathComponent("home").path)
        try settings.addLocation(VMLocation(name: "ssd", path: url.appendingPathComponent("ssd").path))
        let registry = registry
        controller = LumeController(
            home: Home(settingsManager: settings), vmFactory: factory,
            registryFactory: { _, _, _, _ in registry })
    }

    private func path(_ relative: String) -> String { folder.url.appendingPathComponent(relative).path }

    @discardableResult
    private func makeVM(
        _ name: String, in location: String, disk: Bool = true, mac: String? = "02:00:00:00:20:01"
    ) throws -> VMDirectory {
        let vm = VMDirectory(Path(path(location)).directory(name))
        try FileManager.default.createDirectory(at: vm.dir.url, withIntermediateDirectories: true)
        if disk {
            try Data("disk".utf8).write(to: vm.diskPath.url)
            try Data("nvram".utf8).write(to: vm.nvramPath.url)
        }
        try vm.saveConfig(
            VMConfig(
                os: "linux", cpuCount: 1, memorySize: 1024, diskSize: 1024, macAddress: mac,
                display: "1024x768"))
        return vm
    }

    private func create(
        _ name: String, cpu: Int = 1, memory: UInt64 = 1024, disk: UInt64 = 1024,
        display: String = "1024x768"
    ) async throws {
        try await controller.create(
            name: name, os: "linux", diskSize: disk, cpuCount: cpu, memorySize: memory,
            display: display, ipsw: nil)
    }

    // MARK: - Locations

    @Test("a location another process moves is used where it is now")
    func changedLocation() throws {
        #expect(try controller.home.getVMDirectory("vm", storage: "ssd").dir.path.contains("/ssd/"))
        try settings.removeLocation(name: "ssd")
        try settings.addLocation(VMLocation(name: "ssd", path: path("moved")))
        #expect(try controller.home.getVMDirectory("vm", storage: "ssd").dir.path.contains("/moved/"))
        try settings.addLocation(VMLocation(name: "added", path: path("added")))
        try controller.setDefaultLocation(name: "added")
        #expect(try controller.home.getVMDirectory("vm").dir.path.contains("/added/"))
        #expect(try controller.home.createTempVMDirectory().dir.path.contains("/added/"))
    }

    @Test("a default that names no location is an error to repair, not a crash")
    func danglingDefault() throws {
        try settings.update { $0.defaultLocationName = "gone" }
        let controller = LumeController(home: Home(settingsManager: settings), vmFactory: factory)
        #expect(throws: VMLocationError.self) { try controller.home.getVMDirectory("vm") }
        #expect(throws: VMLocationError.self) { try controller.home.createTempVMDirectory() }
        try controller.setDefaultLocation(name: "ssd")
        #expect(try controller.home.getVMDirectory("vm").dir.path.contains("/ssd/"))
    }

    @Test("a home directory is set while another location is not available")
    func homeDirectoryWithUnavailableLocation() throws {
        try FileManager.default.removeItem(atPath: path("ssd"))
        try Data().write(to: URL(fileURLWithPath: path("ssd")))
        try controller.setHomeDirectory(path("new"))
        #expect(settings.getSettings().homeDirectory == path("new"))
    }

    @Test("looking for a VM does not create the storage directory")
    func lookupCreatesNothing() async throws {
        let missing = path("missing/storage")
        #expect(throws: VMError.self) { try controller.getDetails(name: "vm", storage: missing) }
        await #expect(throws: VMError.self) {
            try await controller.delete(name: "vm", storage: missing)
        }
        #expect(!FileManager.default.fileExists(atPath: path("missing")))
    }

    @Test("of VMs that share a name, the one in the default location is meant")
    func defaultLocationFirst() async throws {
        let home = try makeVM("vm", in: "home")
        let ssd = try makeVM("vm", in: "ssd")
        try settings.setDefaultLocation(name: "ssd")
        try await controller.delete(name: "vm")
        #expect(home.exists())
        #expect(!ssd.exists())
        try await controller.delete(name: "vm")
        #expect(!home.exists())
    }

    // MARK: - Running

    @Test("a run with its own disk uses the VM in the requested location")
    func overridesKeepLocation() async throws {
        try makeVM("vm", in: "home")
        let disk = path("own.img")
        try Data("disk".utf8).write(to: URL(fileURLWithPath: disk))
        func run() async throws {
            try await controller.runVM(
                name: "vm", noDisplay: true, storage: "ssd", diskPath: Path(disk),
                nvramPath: Path(disk), vncPolicy: .disabled)
        }
        await #expect(throws: VMError.self) { try await run() }
        #expect(factory.directories.isEmpty)

        let ssd = try makeVM("vm", in: "ssd", disk: false)
        // The run gets as far as the factory's virtualization service.
        do {
            try await run()
            Issue.record("Expected the factory's error")
        } catch {
            #expect(error.localizedDescription.contains("not started"), "\(error)")
        }
        #expect(factory.directories.map(\.canonicalPath) == [ssd.canonicalPath])
    }

    @Test("running an image that was not pulled yet pulls it, and one that was does not")
    func runPullsImage() async throws {
        func run() async throws {
            try await controller.runVM(name: "image:tag", noDisplay: true, vncPolicy: .disabled)
        }
        await #expect(throws: VMError.self) { try await run() }
        #expect(registry.pulls == ["image:tag as image_tag"])

        let vm = try makeVM("image_tag", in: "home")
        await #expect(throws: (any Error).self) { try await run() }
        #expect(registry.pulls.count == 1)
        #expect(factory.directories.map(\.canonicalPath) == [vm.canonicalPath])
    }

    @Test("a VM without a MAC address is refused, not a crash")
    func runWithoutMACAddress() async throws {
        try makeVM("vm", in: "home", mac: nil)
        await #expect(throws: ValidationError.self) {
            try await controller.runVM(name: "vm", noDisplay: true, vncPolicy: .disabled)
        }
    }

    // MARK: - Values

    @Test("a VM created with a colon in its name can be found by it")
    func createdNameIsFound() async throws {
        try await create("image:tag")
        // The mock's setup installs no guest.
        let vm = VMDirectory(Path(path("home")).directory("image_tag"))
        try Data("disk".utf8).write(to: vm.diskPath.url)
        try Data("nvram".utf8).write(to: vm.nvramPath.url)
        #expect(try controller.getDetails(name: "image:tag").name == "image_tag")
        try await controller.delete(name: "image:tag")
        #expect(try controller.list().isEmpty)
    }

    @Test("a VM that could not start is not created")
    func createRefusesUnusableValues() async throws {
        await #expect(throws: (any Error).self) { try await create("vm", cpu: 0) }
        await #expect(throws: (any Error).self) { try await create("vm", memory: 0) }
        await #expect(throws: (any Error).self) { try await create("vm", disk: 0) }
        await #expect(throws: (any Error).self) { try await create("vm", display: "wide") }
        #expect(try FileManager.default.contentsOfDirectory(atPath: path("home")).isEmpty)
    }

    @Test("settings a VM could not start with are refused and change nothing")
    func updateRefusesUnusableValues() throws {
        let vm = try makeVM("vm", in: "home")
        let before = try Data(contentsOf: vm.configPath.url)
        for (cpu, memory) in [(0, nil), (-1, nil), (2, 0)] as [(Int, UInt64?)] {
            #expect(throws: (any Error).self) {
                try controller.updateSettings(name: "vm", cpu: cpu, memory: memory)
            }
        }
        #expect(try Data(contentsOf: vm.configPath.url) == before)
    }

    @Test("a dry run changes no other setting either")
    func dryRunChangesNothing() throws {
        let vm = try makeVM("vm", in: "home")
        let before = try Data(contentsOf: vm.configPath.url)
        try controller.updateSettings(
            name: "vm", cpu: 4, memory: 4096, diskSize: 4096, display: "800x600", dryRun: true)
        #expect(try Data(contentsOf: vm.configPath.url) == before)
    }
}
