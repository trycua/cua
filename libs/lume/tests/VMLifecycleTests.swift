import Darwin
import Foundation
import enum MCP.CallTool
import Testing
import os

@testable import lume

/// Two storage locations, addressed by path, so nothing here reads or changes
/// the user's Lume configuration.
private final class LifecycleFixture: Sendable {
    let base: URL
    let first: String
    let second: String

    init() throws {
        base = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-lifecycle-\(UUID().uuidString)")
        first = base.appendingPathComponent("first").path
        second = base.appendingPathComponent("second").path
        for path in [first, second] {
            try FileManager.default.createDirectory(atPath: path, withIntermediateDirectories: true)
        }
        // Whatever the umask: a run refuses a parent that others can change.
        try #require(chmod(base.path, 0o700) == 0)
    }

    deinit { try? FileManager.default.removeItem(at: base) }

    @discardableResult
    func makeVM(_ name: String, in storage: String, mac: String) throws -> VMDirectory {
        let vm = VMDirectory(Path(storage).directory(name))
        try FileManager.default.createDirectory(at: vm.dir.url, withIntermediateDirectories: true)
        try Data("disk of \(storage)".utf8).write(to: vm.diskPath.url)
        try Data("nvram".utf8).write(to: vm.nvramPath.url)
        var config = try VMConfig(
            os: "linux", cpuCount: 1, memorySize: 1024, diskSize: 1024, display: "1024x768")
        config.setMacAddress(mac)
        try vm.saveConfig(config)
        return vm
    }
}

@MainActor
private final class LifecycleVMFactory: VMFactory {
    private(set) var services: [String: MockVMVirtualizationService] = [:]
    private(set) var sharedDirectories: [String: [SharedDirectory]] = [:]
    var vsockConnect: VsockForwarder.Connect?

    func createVM(vmDirContext: VMDirContext, imageLoader: ImageLoader?) throws -> VM {
        let path = vmDirContext.dir.canonicalPath
        return MockVM(
            vmDirContext: vmDirContext,
            virtualizationServiceFactory: { [unowned self] context in
                let service = MockVMVirtualizationService()
                service.vsockConnect = self.vsockConnect
                self.services[path] = service
                self.sharedDirectories[path] = context.sharedDirectories
                return service
            },
            vncServiceFactory: { MockVNCService(vmDirectory: $0) })
    }

    func service(of vm: VMDirectory) -> MockVMVirtualizationService? { services[vm.canonicalPath] }
}

/// A registry whose pull and push wait until told to go on.
private final class GatedRegistry: ImageRegistry, @unchecked Sendable {
    let started = AsyncStream<Void>.makeStream()
    let gate = AsyncStream<Void>.makeStream()
    let pulled: (@Sendable () throws -> VMDirectory)?

    init(pulled: (@Sendable () throws -> VMDirectory)? = nil) { self.pulled = pulled }

    private func pass() async {
        started.continuation.yield()
        for await _ in gate.stream { break }
    }

    func waitForStart() async { for await _ in started.stream { break } }

    func pull(
        image: String, name: String?, locationName: String?, force: Bool,
        progressHandler: PullProgressHandler?
    ) async throws -> VMDirectory {
        await pass()
        guard let pulled else { throw VMError.internalError("pull failed") }
        return try pulled()
    }

    func push(
        vmDirPath: String, imageName: String, tags: [String], chunkSizeMb: Int, verbose: Bool,
        dryRun: Bool, reassemble: Bool, singleLayer: Bool, legacy: Bool
    ) async throws { await pass() }

    func getImages() async throws -> [CachedImage] { [] }
}

/// Waits for a task, and cancels it when the test runs out of time.
private func finish(_ task: Task<Void, Error>) async throws {
    try await withTaskCancellationHandler { try await task.value } onCancel: { task.cancel() }
}

@MainActor
@Suite(.timeLimit(.minutes(1)))
struct VMLifecycleTests {
    private let fixture: LifecycleFixture
    private let factory = LifecycleVMFactory()
    private let controller: LumeController
    private let name = "vm-\(UUID().uuidString.prefix(8).lowercased())"
    private let mac = "02:00:00:00:10:01"

    init() throws {
        fixture = try LifecycleFixture()
        controller = LumeController(home: Home(), vmFactory: factory)
    }

    private func start(
        _ vm: VMDirectory, in storage: String, vncPolicy: VNCPolicy = .disabled,
        diskPath: Path? = nil, nvramPath: Path? = nil, forwards: [UInt16] = []
    ) async throws -> Task<Void, Error> {
        let run = Task { @MainActor in
            try await controller.runVM(
                name: vm.name, noDisplay: true, storage: storage, diskPath: diskPath,
                nvramPath: nvramPath, vncPolicy: vncPolicy, forwards: forwards)
        }
        let deadline = Date().addingTimeInterval(5)
        while factory.service(of: vm)?.state != .running, Date() < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        try #require(factory.service(of: vm)?.state == .running)
        return run
    }

    @Test("a VM whose disk and NVRAM are kept elsewhere runs, is listed and can be stopped")
    func filesOutsideDirectory() async throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let disk = fixture.base.appendingPathComponent("own.img")
        let nvram = fixture.base.appendingPathComponent("own.nvram")
        try FileManager.default.moveItem(at: vm.diskPath.url, to: disk)
        try FileManager.default.moveItem(at: vm.nvramPath.url, to: nvram)

        let run = try await start(
            vm, in: fixture.first, diskPath: Path(disk.path), nvramPath: Path(nvram.path))
        #expect(try controller.list(storage: fixture.first).map(\.name) == [name])
        try await controller.stopVM(name: name, storage: fixture.first)
        try await finish(run)
        #expect(!vm.initialized())
    }

    private func requireAlreadyRunning(_ body: () async throws -> Void) async {
        do {
            try await body()
            Issue.record("Expected VMError.alreadyRunning")
        } catch VMError.alreadyRunning {
        } catch {
            Issue.record("Expected VMError.alreadyRunning but got \(error)")
        }
    }

    // MARK: - Runs and the registry

    @Test("a second run is refused and the first one can still be stopped")
    func secondRunKeepsFirstStoppable() async throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let run = try await start(vm, in: fixture.first)
        let service = try #require(factory.service(of: vm))

        await requireAlreadyRunning {
            try await controller.runVM(
                name: name, noDisplay: true, storage: fixture.first, vncPolicy: .disabled)
        }
        #expect(controller.isGuestRunning(name: name))
        #expect(service.state == .running)

        try await controller.stopVM(name: name, storage: fixture.first)
        try await finish(run)
        #expect(service.state == .stopped)
        #expect(SharedVM.shared.liveVMs(named: name).isEmpty)
    }

    @Test("a VM is reserved from the moment its run is requested, by that run only")
    func startingRunIsReserved() throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let first = try SharedVM.shared.beginRun(of: vm)
        #expect(throws: VMError.self) { try SharedVM.shared.beginRun(of: vm) }
        SharedVM.shared.endRun(first)
        let second = try SharedVM.shared.beginRun(of: vm)
        // The first run ending late does not free the second one's place.
        SharedVM.shared.endRun(first)
        #expect(throws: VMError.self) { try SharedVM.shared.beginRun(of: vm) }
        SharedVM.shared.endRun(second)
    }

    @Test("a stop that fails leaves the running VM stoppable")
    func failedStopKeepsEntry() async throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let run = try await start(vm, in: fixture.first)
        let service = try #require(factory.service(of: vm))

        await service.configure(shouldFail: true)
        await #expect(throws: VMError.self) {
            try await controller.stopVM(name: name, storage: fixture.first)
        }
        #expect(SharedVM.shared.liveVM(in: vm) != nil)
        #expect(vm.heldRunLock() != nil)

        await service.configure(shouldFail: false)
        try await controller.stopVM(name: name, storage: fixture.first)
        try await finish(run)
        #expect(service.state == .stopped)
    }

    @Test("a start over MCP looks at the VM in the storage it names")
    func mcpStartNamesStorage() async throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let run = try await start(vm, in: fixture.first)
        let server = LumeMCPServer(controller: controller)
        func text(storage: String) async -> String {
            let result = await server.handleToolCall(
                .init(
                    name: "lume_run_vm",
                    arguments: ["name": .string(name), "storage": .string(storage)]))
            return "\(result.content)"
        }
        let running = VMError.alreadyRunning(name).localizedDescription
        #expect(await text(storage: fixture.first).contains(running))
        // The second storage has no such VM, whatever runs in the first.
        #expect(await text(storage: fixture.second).contains("did not start"))
        try await controller.stopVM(name: name, storage: fixture.first)
        try await finish(run)
    }

    @Test("a suspend over HTTP acts on the VM in the storage it names")
    func httpSuspendNamesStorage() async throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        try fixture.makeVM(name, in: fixture.second, mac: "02:00:00:00:10:02")
        let run = try await start(vm, in: fixture.first)
        let service = try #require(factory.service(of: vm))
        let server = Server(port: 0, apiToken: testAPIToken)
        func suspend(_ body: Data) async throws -> HTTPResponse {
            try await server.handleRequest(
                HTTPRequest(
                    method: "POST", path: "/lume/vms/\(name)/suspend", headers: testAPIHeaders,
                    body: body))
        }

        // The VM of that name in the second storage does not run.
        let other = try await suspend(JSONEncoder().encode(["storage": fixture.second]))
        #expect(other.statusCode == .badRequest)
        #expect(try await suspend(Data(#"{"storage":1}"#.utf8)).statusCode == .badRequest)
        #expect(service.state == .running)
        #expect(!vm.hasSavedState())

        let named = try await suspend(JSONEncoder().encode(["storage": fixture.first]))
        #expect(named.statusCode == .ok)
        try await finish(run)
        #expect(service.state == .stopped)
        #expect(vm.hasSavedState())
    }

    @Test("a dry-run disk resize over MCP does not claim that the disk grew")
    func mcpDryRunResize() async throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        try FileHandle(forWritingTo: vm.diskPath.url).truncate(atOffset: 4096)
        let server = LumeMCPServer(controller: controller)
        func resize(to size: String) async -> CallTool.Result {
            await server.handleToolCall(
                .init(
                    name: "lume_resize_disk",
                    arguments: [
                        "name": .string(name), "storage": .string(fixture.first),
                        "disk_size": .string(size), "dry_run": .bool(true),
                    ]))
        }

        let grown = await resize(to: "1GB")
        #expect(grown.isError != true)
        #expect("\(grown.content)".contains("Nothing was changed"))
        #expect(!"\(grown.content)".contains("resized to 1GB successfully"))
        // A resize that would be refused is refused in a dry run too.
        try FileHandle(forWritingTo: vm.diskPath.url).truncate(atOffset: 2 << 30)
        #expect(await resize(to: "1GB").isError == true)
        let size = try FileManager.default.attributesOfItem(atPath: vm.diskPath.path)[.size]
        #expect((size as? NSNumber)?.uint64Value == 2 << 30)
    }

    @Test("VMs that share a name in two storage locations are run and stopped apart")
    func sameNameInTwoLocations() async throws {
        let one = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let two = try fixture.makeVM(name, in: fixture.second, mac: "02:00:00:00:10:02")
        let runOne = try await start(one, in: fixture.first)
        #expect(try controller.getDetails(name: name, storage: fixture.second).status == "stopped")
        #expect(!controller.isGuestRunning(name: name, storage: fixture.second))

        // Deleting or changing the stopped one does not touch the running one.
        try controller.updateSettings(name: name, cpu: 2, storage: fixture.second)
        let runTwo = try await start(two, in: fixture.second)
        await #expect(throws: VMBusyError.ambiguousName(name)) {
            try await controller.suspendVM(name: name)
        }

        try await controller.stopVM(name: name, storage: fixture.second)
        try await finish(runTwo)
        #expect(factory.service(of: one)?.state == .running)
        try await controller.delete(name: name, storage: fixture.second)
        #expect(!two.exists())
        #expect(factory.service(of: one)?.state == .running)
        #expect(try controller.getDetails(name: name, storage: fixture.first).status == "running")

        try await controller.stopVM(name: name, storage: fixture.first)
        try await finish(runOne)
    }

    /// A controller whose settings are in the fixture and whose only location is `home`.
    private func isolatedController(home: String) -> LumeController {
        let base = fixture.base
        let settings = SettingsManager(layout: {
            LumeLayout.resolve(channel: .local, environment: ["LUME_HOME": home], userHome: base)
        })
        return LumeController(home: Home(settingsManager: settings), vmFactory: factory)
    }

    @Test("a VM that runs outside the configured locations is counted once as running")
    func runningOutsideLocations() async throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let run = try await start(vm, in: fixture.first)

        // Other tests run VMs in this process, too.
        let outside = isolatedController(home: fixture.second)
        #expect(try outside.list().isEmpty)
        let found = try outside.runningVMs().filter { $0.name == name }
        #expect(found.map(\.locationName) == [fixture.first])
        let inside = isolatedController(home: fixture.first)
        #expect(try inside.runningVMs().filter { $0.name == name }.count == 1)

        try await controller.stopVM(name: name, storage: fixture.first)
        try await finish(run)
        #expect(try outside.runningVMs().filter { $0.name == name }.isEmpty)
    }

    @Test("ephemeral storage is listed when it is asked for")
    func ephemeralStorageIsListed() throws {
        let place = try Home().getVMDirectory(name, storage: "ephemeral").dir.url
        let vm = try fixture.makeVM(
            name, in: place.deletingLastPathComponent().path, mac: mac)
        defer { try? FileManager.default.removeItem(at: vm.dir.url) }
        let found = try controller.list(storage: "ephemeral").filter { $0.name == name }
        #expect(found.map(\.locationName) == ["ephemeral"])
    }

    @Test("a storage path reached through a link names the same VM")
    func linkedStorageIsTheSameVM() async throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let alias = fixture.base.appendingPathComponent("alias").path
        try FileManager.default.createSymbolicLink(
            atPath: alias, withDestinationPath: fixture.first)
        let run = try await start(vm, in: fixture.first)
        await requireAlreadyRunning {
            try await controller.runVM(
                name: name, noDisplay: true, storage: alias, vncPolicy: .disabled)
        }
        try await controller.stopVM(name: name, storage: alias)
        try await finish(run)
    }

    // MARK: - The run lock and settings

    @Test("replacing config.json does not free the run lock")
    func runLockSurvivesConfigReplacement() throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let held = try #require(try vm.tryAcquireRunLock())
        let config = try Data(contentsOf: vm.configPath.url)
        try config.write(to: vm.configPath.url, options: .atomic)

        #expect(try vm.tryAcquireRunLock() == nil)
        #expect(vm.heldRunLock()?.path == vm.runLockPath.path)
        #expect(throws: DiskResizeError.self) { try vm.acquireExclusiveUse() }
        held.release()
        #expect(vm.heldRunLock() == nil)
        try #require(try vm.tryAcquireRunLock()).release()
    }

    @Test("a run of an older Lume, which locks config.json, still excludes")
    func olderRunExcludes() throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let older = try FileHandle(forWritingTo: vm.configPath.url)
        #expect(flock(older.fileDescriptor, LOCK_EX | LOCK_NB) == 0)
        #expect(try vm.tryAcquireRunLock() == nil)
        #expect(RunOwner.lockHeld(vm.runLockPath.url) == false)
        #expect(throws: VMError.self) {
            try controller.updateSettings(name: name, cpu: 2, storage: fixture.first)
        }
        try older.close()
        try controller.updateSettings(name: name, cpu: 2, storage: fixture.first)
    }

    @Test("no setting of a running VM changes, though its guest has no address yet")
    func settingsRefusedWhileRunning() async throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let run = try await start(vm, in: fixture.first)
        let before = try Data(contentsOf: vm.configPath.url)
        let other = try controller.get(name: name, storage: fixture.first)
        let changes: [() throws -> Void] = [
            { try controller.updateSettings(name: name, cpu: 4, storage: fixture.first) },
            { try controller.updateSettings(name: name, memory: 4096, storage: fixture.first) },
            { try controller.updateSettings(name: name, display: "800x600", storage: fixture.first) },
            { try controller.updateSettings(name: name, macAddress: "random", storage: fixture.first) },
            { try controller.updateSettings(name: name, diskSize: 4096, storage: fixture.first) },
            { try other.setCpuCount(4) },
            { try other.setMemorySize(4096) },
            { try other.setDiskSize(4096) },
            { try other.setMacAddress("02:00:00:00:10:03") },
            { try other.updateVMConfig(vmConfig: other.config) },
        ]
        for (index, change) in changes.enumerated() {
            #expect(throws: (any Error).self, "change \(index)") { try change() }
        }
        #expect(try Data(contentsOf: vm.configPath.url) == before)

        try await controller.stopVM(name: name, storage: fixture.first)
        try await finish(run)
        try controller.updateSettings(name: name, cpu: 4, storage: fixture.first)
        #expect(try vm.loadConfig().cpuCount == 4)
    }

    @Test("settings wait for another operation and change nothing when one value is wrong")
    func settingsNeedExclusiveUse() throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let use = try vm.acquireExclusiveUse()
        #expect(throws: VMBusyError.inUse(name)) {
            try controller.updateSettings(name: name, cpu: 2, storage: fixture.first)
        }
        LockFile.release(use)
        #expect(throws: VMError.self) {
            try controller.updateSettings(
                name: name, cpu: 2, display: "wrong", storage: fixture.first)
        }
        #expect(try vm.loadConfig().cpuCount == 1)
    }

    // MARK: - Clone, push and rename

    @Test("push refuses a running VM and keeps it from starting until it ends")
    func pushHasExclusiveUse() async throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let registry = GatedRegistry()
        let controller = LumeController(
            home: Home(), vmFactory: factory, registryFactory: { _, _, _, _ in registry })
        func push() async throws {
            try await controller.pushImage(
                name: name, imageName: "image", tags: ["latest"], registry: "ghcr.io",
                organization: "trycua", storage: fixture.first)
        }

        let run = try await start(vm, in: fixture.first)
        registry.gate.continuation.yield()
        await requireAlreadyRunning { try await push() }
        try await controller.stopVM(name: name, storage: fixture.first)
        try await finish(run)

        let other = GatedRegistry()
        let pusher = LumeController(
            home: Home(), vmFactory: factory, registryFactory: { _, _, _, _ in other })
        let pushing = Task { @MainActor in
            try await pusher.pushImage(
                name: name, imageName: "image", tags: ["latest"], registry: "ghcr.io",
                organization: "trycua", storage: fixture.first)
        }
        await other.waitForStart()
        await #expect(throws: VMBusyError.inUse(name)) {
            try await controller.runVM(
                name: name, noDisplay: true, storage: fixture.first, vncPolicy: .disabled)
        }
        #expect(throws: VMBusyError.inUse(name)) {
            try controller.updateSettings(name: name, cpu: 2, storage: fixture.first)
        }
        other.gate.continuation.yield()
        try await finish(pushing)
        let again = try await start(vm, in: fixture.first)
        try await controller.stopVM(name: name, storage: fixture.first)
        try await finish(again)
    }

    @Test("clone copies only the VM's own files, from the storage it was found in")
    func cloneCopiesAllowlist() throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        try fixture.makeVM(name, in: fixture.second, mac: "02:00:00:00:10:02")
        try Data("sha256:abc".utf8).write(to: vm.manifestDigestPath.url)
        for leftover in [
            "sessions.json", "vsock.json", ".run-owner.json", ".run.lock", "disk.img.pre-resize",
            "config.json.pre-resize", "state.vzvmsave", "state.vsock", "notes.txt",
        ] {
            try Data("secret".utf8).write(to: vm.dir.url.appendingPathComponent(leftover))
        }
        try controller.clone(
            name: name, newName: "copy", sourceLocation: fixture.first,
            destLocation: fixture.second)
        let copy = VMDirectory(Path(fixture.second).directory("copy"))
        #expect(
            try FileManager.default.contentsOfDirectory(atPath: copy.dir.path).sorted()
                == [".manifest-digest", "config.json", "disk.img", "nvram.bin"])
        #expect(try String(contentsOf: copy.diskPath.url, encoding: .utf8) == "disk of \(fixture.first)")
        #expect(try copy.loadConfig().macAddress != mac)
        #expect(try vm.loadConfig().macAddress == mac)
    }

    @Test("clone and rename are refused while another operation has the VM")
    func cloneAndRenameNeedExclusiveUse() throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let use = try vm.acquireExclusiveUse()
        #expect(throws: VMBusyError.inUse(name)) {
            try controller.clone(
                name: name, newName: "copy", sourceLocation: fixture.first,
                destLocation: fixture.first)
        }
        #expect(throws: VMBusyError.inUse(name)) {
            try controller.renameVM(name: name, newName: "renamed", storage: fixture.first)
        }
        LockFile.release(use)

        // Shared, as a run or an older Lume's push holds it.
        let shared = try #require(try vm.tryAcquireResizeGuard(exclusive: false))
        #expect(throws: VMError.self) {
            try controller.renameVM(name: name, newName: "renamed", storage: fixture.first)
        }
        LockFile.release(shared)
        #expect(
            try FileManager.default.contentsOfDirectory(atPath: fixture.first).sorted()
                == [".\(name).resize.guard", name])
    }

    @Test("a VM with an unfinished resize is not renamed")
    func renameRefusesPendingResize() throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        try vm.saveResizeMarker(
            ResizeMarker(
                version: ResizeMarker.currentVersion, phase: 1, oldSizeBytes: 1024,
                newSizeBytes: 2048, backupDiskPath: vm.diskBackupPath.path, startedAt: 0))
        #expect(throws: DiskResizeError.self) {
            try controller.renameVM(name: name, newName: "renamed", storage: fixture.first)
        }
        #expect(vm.exists())
        try vm.clearResizeMarker()
        try controller.renameVM(name: name, newName: "renamed", storage: fixture.first)
        #expect(!vm.exists())
        #expect(!vm.resizeGuardPath.exists())
    }

    @Test("a running VM stays locked and stoppable under its new name")
    func renameRunning() async throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let run = try await start(vm, in: fixture.first)
        let newName = "\(name)-renamed"
        try controller.renameVM(name: name, newName: newName, storage: fixture.first)
        let renamed = VMDirectory(Path(fixture.first).directory(newName))

        #expect(SharedVM.shared.liveVM(in: renamed) != nil)
        #expect(try renamed.tryAcquireResizeGuard(exclusive: true) == nil)
        await requireAlreadyRunning {
            try await controller.runVM(
                name: newName, noDisplay: true, storage: fixture.first, vncPolicy: .disabled)
        }
        #expect(throws: VMError.self) {
            try controller.updateSettings(name: newName, cpu: 2, storage: fixture.first)
        }
        // The old name is free for another VM.
        LockFile.release(try vm.acquireExclusiveUse())

        try await controller.stopVM(name: newName, storage: fixture.first)
        try await finish(run)
        try controller.updateSettings(name: newName, cpu: 2, storage: fixture.first)
    }

    @Test("a VM renamed before its guest agent answers still reports its forwards")
    func renameBeforeAgentAnswers() async throws {
        let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let agentUp = OSAllocatedUnfairLock(initialState: false)
        factory.vsockConnect = { _ in
            guard agentUp.withLock({ $0 }) else { return nil }
            var fds: [Int32] = [0, 0]
            guard socketpair(AF_UNIX, SOCK_STREAM, 0, &fds) == 0 else { return nil }
            let (host, guest) = (fds[0], fds[1])
            VsockForwarder.writeAll(guest, Data("{\"ok\":true}\n".utf8))
            return VsockForwarder.Stream(
                fd: host,
                close: {
                    Darwin.close(host)
                    Darwin.close(guest)
                })
        }
        let run = try await start(vm, in: fixture.first, forwards: [3211])
        while vm.loadVsockSession() == nil { try await Task.sleep(for: .milliseconds(10)) }
        let before = try #require(vm.loadVsockSession())
        #expect(!before.agent)

        let newName = "\(name)-renamed"
        try controller.renameVM(name: name, newName: newName, storage: fixture.first)
        agentUp.withLock { $0 = true }
        let renamed = VMDirectory(Path(fixture.first).directory(newName))
        let deadline = Date().addingTimeInterval(30)
        while renamed.loadVsockSession()?.agent != true, Date() < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        let after = try #require(renamed.loadVsockSession())
        #expect(after.agent)
        #expect(after.forwards == before.forwards)

        try await controller.stopVM(name: newName, storage: fixture.first)
        try await finish(run)
        #expect(renamed.loadVsockSession() == nil)
    }

    // MARK: - Pulls

    @Test("two pulls into one directory: the second is refused, whatever name reached it")
    func overlappingPulls() async throws {
        let target = VMDirectory(Path(fixture.first).directory(name))
        let mac = mac
        let (fixture, name) = (fixture, name)
        let registry = GatedRegistry {
            try fixture.makeVM(name, in: fixture.first, mac: mac)
        }
        let controller = LumeController(
            home: Home(), vmFactory: factory, registryFactory: { _, _, _, _ in registry })
        func pull(_ storage: String, force: Bool = false) async throws {
            try await controller.pullImage(
                image: "image:latest", name: name, registry: "ghcr.io", organization: "trycua",
                storage: storage, force: force)
        }
        let first = Task { @MainActor in try await pull(fixture.first) }
        await registry.waitForStart()
        await #expect(throws: VMBusyError.pulling(name)) { try await pull(fixture.first, force: true) }
        registry.gate.continuation.yield()
        try await finish(first)
        #expect(target.isReadable())
        #expect(try target.loadConfig().macAddress != mac)
        await #expect(throws: VMError.self) { try await pull(fixture.first) }
        // Nothing of the reservation stays behind.
        try await controller.delete(name: name, storage: fixture.first)
        #expect(try FileManager.default.contentsOfDirectory(atPath: fixture.first).isEmpty)
    }

    @Test("a pull that fails after installing its VM leaves none behind")
    func failedPullRemovesNewVM() async throws {
        let (fixture, name, mac) = (fixture, name, mac)
        let registry = GatedRegistry {
            let vm = try fixture.makeVM(name, in: fixture.first, mac: mac)
            try Data("broken".utf8).write(to: vm.configPath.url)
            return vm
        }
        registry.gate.continuation.yield()
        let controller = LumeController(
            home: Home(), vmFactory: factory, registryFactory: { _, _, _, _ in registry })
        await #expect(throws: VMDirectoryError.self) {
            try await controller.pullImage(
                image: "image:latest", name: name, registry: "ghcr.io", organization: "trycua",
                storage: fixture.first)
        }
        #expect(try FileManager.default.contentsOfDirectory(atPath: fixture.first).isEmpty)
    }

    // MARK: - The VNC config directory

    @Test("each run hands over its VNC password in a private directory and removes it")
    func runConfigDirectoryIsPrivate() async throws {
        let one = try fixture.makeVM(name, in: fixture.first, mac: mac)
        let two = try fixture.makeVM(name, in: fixture.second, mac: "02:00:00:00:10:02")
        let runs = [
            try await start(one, in: fixture.first, vncPolicy: .enabled),
            try await start(two, in: fixture.second, vncPolicy: .enabled),
        ]
        let paths = try [one, two].map { vm in
            try #require(
                factory.sharedDirectories[vm.canonicalPath]?.first { $0.tag == "lume-config" }
            ).hostPath
        }
        #expect(paths[0] != paths[1])
        for path in paths {
            var info = stat()
            #expect(lstat(path, &info) == 0)
            #expect(info.st_mode & 0o777 == 0o700)
            #expect(info.st_uid == getuid())
        }
        try await controller.stopVM(name: name, storage: fixture.first)
        try await controller.stopVM(name: name, storage: fixture.second)
        for run in runs { try await finish(run) }
        for path in paths { #expect(!FileManager.default.fileExists(atPath: path)) }
    }

    /// The name of a run's directory whose process has ended.
    private func staleRunConfigName() throws -> String {
        let ended = Process()
        ended.executableURL = URL(fileURLWithPath: "/usr/bin/true")
        try ended.run()
        ended.waitUntilExit()
        return "lume-run-config-\(ended.processIdentifier)-abcdef"
    }

    /// Makes what a run leaves behind, and returns its `vnc.env`.
    @discardableResult
    private func makeRunConfig(_ directory: URL, mode: mode_t = 0o700) throws -> URL {
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        let file = directory.appendingPathComponent("vnc.env")
        try Data("VNC_PASSWORD=secret".utf8).write(to: file)
        try #require(chmod(directory.path, mode) == 0)
        return file
    }

    private func exists(_ url: URL) -> Bool {
        var info = stat()
        return lstat(url.path, &info) == 0
    }

    private func expectAccessDenied(
        in parent: URL, sourceLocation: SourceLocation = #_sourceLocation
    ) {
        #expect(sourceLocation: sourceLocation) {
            try RunConfigDirectory.create(in: parent)
        } throws: { error in
            if case HomeError.directoryAccessDenied = error { return true }
            return false
        }
    }

    @Test("directories of processes that are gone are swept, others stay")
    func staleRunConfigDirectories() throws {
        let first = try RunConfigDirectory.create(in: fixture.base)
        let root = first.deletingLastPathComponent()
        let stale = root.appendingPathComponent(try staleRunConfigName())
        try Data().write(
            to: makeRunConfig(stale).deletingLastPathComponent()
                .appendingPathComponent("vnc.env.\(UUID().uuidString)"))
        let others = ["lume-run-config-other", "lume-run-config-+99999-abcdef"].map {
            root.appendingPathComponent($0)
        }
        for url in others { try makeRunConfig(url) }
        // Names that only resemble those `PrivateFile` stages.
        let resembling = root.appendingPathComponent(try staleRunConfigName())
        let vncFile = try makeRunConfig(resembling)
        let kept = ["vnc.env.backup", "vnc.env.\(UUID().uuidString.lowercased())"].map {
            resembling.appendingPathComponent($0)
        }
        for url in kept { try Data().write(to: url) }

        let second = try RunConfigDirectory.create(in: fixture.base)
        #expect(first != second)
        #expect(!exists(stale))
        #expect(!exists(vncFile))
        for url in others + kept + [first, second] { #expect(exists(url)) }
        for url in [root, first, second] {
            var info = stat()
            #expect(lstat(url.path, &info) == 0)
            #expect(info.st_mode & 0o777 == 0o700)
        }
    }

    @Test("runs use the user's own temporary directory, where others cannot create names")
    func runConfigDirectoryLocation() throws {
        let created = try RunConfigDirectory.create()
        defer { rmdir(created.path) }
        var buffer = [CChar](repeating: 0, count: Int(PATH_MAX))
        let length = confstr(_CS_DARWIN_USER_TEMP_DIR, &buffer, buffer.count)
        try #require(length > 1)
        let path = buffer.prefix(length - 1).map { UInt8(bitPattern: $0) }
        let parent = URL(
            fileURLWithPath: String(decoding: path, as: UTF8.self), isDirectory: true)
        #expect(
            created.deletingLastPathComponent().path
                == parent.appendingPathComponent("lume-run-configs").path)
        var info = stat()
        #expect(stat(parent.path, &info) == 0)
        #expect(info.st_uid == geteuid())
        #expect(info.st_mode & 0o022 == 0)
    }

    @Test("a temporary directory that is not an absolute path is refused", arguments: ["", "tmp", "./"])
    func relativeTemporaryDirectory(path: String) {
        #expect(throws: HomeError.self) { try RunConfigDirectory.temporaryDirectory(atPath: path) }
    }

    @Test("a run refuses a parent of another user", .enabled(if: geteuid() != 0, "root owns /usr"))
    func foreignRunConfigParent() {
        // It could not write there either, but is refused before it tries.
        expectAccessDenied(in: URL(fileURLWithPath: "/usr"))
    }

    @Test("a run refuses a parent in which another user can create names, and leaves it alone")
    func sharedRunConfigParent() throws {
        let stale = fixture.base.appendingPathComponent(try staleRunConfigName())
        try makeRunConfig(stale)
        for mode: mode_t in [0o777, 0o1777, 0o770] {
            try #require(chmod(fixture.base.path, mode) == 0)
            expectAccessDenied(in: fixture.base)
            RunConfigDirectory.removeStale(in: fixture.base)
        }
        #expect(exists(stale))
        #expect(!exists(fixture.base.appendingPathComponent("lume-run-configs")))
        try #require(chmod(fixture.base.path, 0o700) == 0)

        let link = fixture.base.appendingPathComponent("link")
        try FileManager.default.createSymbolicLink(
            at: link, withDestinationURL: URL(fileURLWithPath: fixture.first))
        expectAccessDenied(in: link)
        expectAccessDenied(in: URL(fileURLWithPath: link.path, isDirectory: true))
    }

    @Test("a run refuses a config root that others can use or that is not a directory")
    func unsafeRunConfigRoot() throws {
        let root = fixture.base.appendingPathComponent("lume-run-configs", isDirectory: false)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false)
        for mode: mode_t in [0o777, 0o755, 0o710] {
            try #require(chmod(root.path, mode) == 0)
            expectAccessDenied(in: fixture.base)
        }
        #expect(try FileManager.default.contentsOfDirectory(atPath: root.path).isEmpty)

        try FileManager.default.removeItem(at: root)
        try FileManager.default.createSymbolicLink(
            at: root, withDestinationURL: URL(fileURLWithPath: fixture.first))
        expectAccessDenied(in: fixture.base)
        #expect(try FileManager.default.contentsOfDirectory(atPath: fixture.first).isEmpty)

        try FileManager.default.removeItem(at: root)
        try Data().write(to: root)
        expectAccessDenied(in: fixture.base)
    }

    // MARK: Directories of earlier releases

    private var sweepMarker: URL {
        fixture.base.appendingPathComponent("lume-run-configs/earlier-releases-swept")
    }

    @Test("the directory of a VM started before an upgrade is removed once its process is gone")
    func runConfigDirectoryOfEarlierRelease() throws {
        let running = Process()
        running.executableURL = URL(fileURLWithPath: "/bin/sleep")
        running.arguments = ["60"]
        try running.run()
        defer { if running.isRunning { running.terminate() } }
        let live = fixture.base.appendingPathComponent(
            "lume-run-config-\(running.processIdentifier)-abcdef")
        let ended = fixture.base.appendingPathComponent(try staleRunConfigName())
        let liveFile = try makeRunConfig(live)
        try makeRunConfig(ended)

        // `lume stop` can be the first command after the upgrade.
        RunConfigDirectory.removeStale(in: fixture.base)
        #expect(!exists(ended))
        #expect(exists(liveFile))
        #expect(!exists(sweepMarker))
        let current = try RunConfigDirectory.create(in: fixture.base)

        running.terminate()
        running.waitUntilExit()
        RunConfigDirectory.removeStale(in: fixture.base)
        #expect(!exists(live))
        #expect(exists(current))
        #expect(exists(sweepMarker))
    }

    @Test("only private directories of an earlier release are removed, and only Lume's files")
    func foreignEntriesOfEarlierRelease() throws {
        let kept = fixture.base.appendingPathComponent("kept")
        let keptFile = try makeRunConfig(kept)

        let shared = fixture.base.appendingPathComponent(try staleRunConfigName())
        let sharedFile = try makeRunConfig(shared, mode: 0o755)
        let file = fixture.base.appendingPathComponent(try staleRunConfigName())
        try Data("file".utf8).write(to: file)
        let link = fixture.base.appendingPathComponent(
            try staleRunConfigName(), isDirectory: false)
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: kept)
        // A private directory renamed to look like a run's.
        let renamed = fixture.base.appendingPathComponent(try staleRunConfigName())
        try makeRunConfig(renamed)
        let document = renamed.appendingPathComponent("document")
        try Data("mine".utf8).write(to: document)
        // A run's directory in which a link took the file's place.
        let linked = fixture.base.appendingPathComponent(try staleRunConfigName())
        try FileManager.default.removeItem(at: makeRunConfig(linked))
        try FileManager.default.createSymbolicLink(
            at: linked.appendingPathComponent("vnc.env"), withDestinationURL: keptFile)

        let created = try RunConfigDirectory.create(in: fixture.base)
        for url in [keptFile, sharedFile, file, link, document] { #expect(exists(url)) }
        #expect(!exists(linked))
        // None of them is recorded, or makes the next run look again.
        let root = created.deletingLastPathComponent()
        #expect(
            try FileManager.default.contentsOfDirectory(atPath: root.path).sorted()
                == [sweepMarker.lastPathComponent, created.lastPathComponent].sorted())
    }

    @Test("a live process's entry that is not private does not keep the sweep going")
    func foreignLiveEntryOfEarlierRelease() throws {
        let planted = fixture.base.appendingPathComponent("lume-run-config-1-abcdef")
        try makeRunConfig(planted, mode: 0o777)
        RunConfigDirectory.removeStale(in: fixture.base)
        #expect(exists(planted))
        #expect(exists(sweepMarker))
    }

    @Test(
        "a sweep that failed or was cut short is repeated by the next run",
        .enabled(if: geteuid() != 0, "root can list and change any directory"))
    func interruptedSweepOfEarlierReleases() throws {
        let stale = fixture.base.appendingPathComponent(try staleRunConfigName())
        try makeRunConfig(stale)
        // The state after a crash between making the root and the sweep.
        let root = sweepMarker.deletingLastPathComponent()
        try FileManager.default.createDirectory(
            at: root, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        // Entries can be made and removed by name, but not listed.
        try #require(chmod(fixture.base.path, 0o300) == 0)
        defer { chmod(fixture.base.path, 0o700) }
        #expect(throws: (any Error).self) {
            try FileManager.default.contentsOfDirectory(atPath: fixture.base.path)
        }
        _ = try RunConfigDirectory.create(in: fixture.base)
        #expect(exists(stale))
        #expect(!exists(sweepMarker))

        try #require(chmod(fixture.base.path, 0o700) == 0)
        // One directory that cannot be listed, and one whose file cannot be
        // removed, do not keep the others from being swept.
        let unlisted = fixture.base.appendingPathComponent(try staleRunConfigName())
        try makeRunConfig(unlisted, mode: 0o300)
        let unchangeable = fixture.base.appendingPathComponent(try staleRunConfigName())
        try makeRunConfig(unchangeable, mode: 0o500)
        defer { for url in [unlisted, unchangeable] { chmod(url.path, 0o700) } }
        _ = try RunConfigDirectory.create(in: fixture.base)
        #expect(!exists(stale))
        #expect(exists(unlisted))
        #expect(exists(unchangeable))
        #expect(!exists(sweepMarker))

        try #require(chmod(unlisted.path, 0o700) == 0)
        RunConfigDirectory.removeStale(in: fixture.base)
        #expect(!exists(unlisted))
        #expect(!exists(sweepMarker))

        try #require(chmod(unchangeable.path, 0o700) == 0)
        RunConfigDirectory.removeStale(in: fixture.base)
        #expect(!exists(unchangeable))
        #expect(exists(sweepMarker))
    }

    @Test("only a regular file counts as the note of the last sweep, and only this user reads it")
    func sweepMarkerIsAPrivateFile() throws {
        let root = try RunConfigDirectory.create(in: fixture.base).deletingLastPathComponent()
        let target = fixture.base.appendingPathComponent("target")
        try Data("target".utf8).write(to: target)
        try FileManager.default.removeItem(at: sweepMarker)
        try FileManager.default.createSymbolicLink(at: sweepMarker, withDestinationURL: target)
        let stale = fixture.base.appendingPathComponent(try staleRunConfigName())
        try makeRunConfig(stale)

        RunConfigDirectory.removeStale(in: fixture.base)
        #expect(!exists(stale))
        var info = stat()
        #expect(lstat(sweepMarker.path, &info) == 0)
        #expect(info.st_mode == S_IFREG | 0o600)
        #expect(try Data(contentsOf: target) == Data("target".utf8))
        #expect(
            try FileManager.default.contentsOfDirectory(atPath: root.path)
                .filter { $0.hasPrefix(sweepMarker.lastPathComponent) }.count == 1)
    }

    @Test("the temporary directory is listed again only after a day")
    func sweepOfEarlierReleasesIsDaily() throws {
        let root = try RunConfigDirectory.create(in: fixture.base).deletingLastPathComponent()
        // As made by an earlier release that is still installed or running.
        let legacy = fixture.base.appendingPathComponent(try staleRunConfigName())
        try makeRunConfig(legacy)
        let sweeps: [() throws -> Void] = [
            { _ = try RunConfigDirectory.create(in: fixture.base) },
            { RunConfigDirectory.removeStale(in: fixture.base) },
        ]
        for sweep in sweeps {
            let stale = root.appendingPathComponent(try staleRunConfigName())
            try makeRunConfig(stale)
            try sweep()
            #expect(!exists(stale))
            #expect(exists(legacy))
        }

        try FileManager.default.setAttributes(
            [.modificationDate: Date(timeIntervalSinceNow: -25 * 60 * 60)],
            ofItemAtPath: sweepMarker.path)
        RunConfigDirectory.removeStale(in: fixture.base)
        #expect(!exists(legacy))
        var info = stat()
        #expect(lstat(sweepMarker.path, &info) == 0)
        #expect(Date().timeIntervalSince1970 - Double(info.st_mtimespec.tv_sec) < 60 * 60)
    }
}
