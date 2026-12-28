import Foundation
import Testing

@testable import lume

private func setupVMDirectory(_ tempDir: URL) throws -> VMDirectory {
    let vmDir = VMDirectory(Path(tempDir.path))

    // Create disk image file
    let diskPath = vmDir.diskPath
    let diskData = Data(repeating: 0, count: 1024 * 1024)  // 1MB mock disk
    try diskData.write(to: diskPath.url)

    // Create nvram file
    let nvramPath = vmDir.nvramPath
    let nvramData = Data(repeating: 0, count: 1024)  // 1KB mock nvram
    try nvramData.write(to: nvramPath.url)

    // Create initial config file
    var config = try VMConfig(
        os: "mock-os",
        cpuCount: 1,
        memorySize: 1024,
        diskSize: 1024,
        display: "1024x768"
    )
    config.setMacAddress("00:11:22:33:44:55")
    try vmDir.saveConfig(config)

    // Create .initialized file to mark VM as initialized
    let initializedPath = vmDir.dir.file(".initialized")
    try Data().write(to: initializedPath.url)

    return vmDir
}

@MainActor
@Test("VM virtualization context forwards additional disks")
func testVMVirtualizationContextForwardsAdditionalDisks() throws {
    let tempDir = try createTempDirectory()
    defer { try? FileManager.default.removeItem(at: tempDir) }
    let vmDir = try setupVMDirectory(tempDir)
    let additionalDiskURLs = [
        tempDir.appendingPathComponent("scratch.img"),
        tempDir.appendingPathComponent("cache.img"),
    ]
    for url in additionalDiskURLs {
        try Data(repeating: 0, count: 1024).write(to: url)
    }

    var config = try VMConfig(
        os: "mock-os",
        cpuCount: 1,
        memorySize: 1024,
        diskSize: 1024,
        display: "1024x768"
    )
    config.setMacAddress("00:11:22:33:44:55")
    let context = VMDirContext(
        dir: vmDir,
        config: config,
        home: Home(fileManager: FileManager.default),
        storage: nil
    )
    let vm = MockVM(
        vmDirContext: context,
        virtualizationServiceFactory: { _ in MockVMVirtualizationService() },
        vncServiceFactory: { MockVNCService(vmDirectory: $0) }
    )
    let additionalDisks = additionalDiskURLs.map(Path.init)

    let serviceContext = try vm.createVMVirtualizationServiceContext(
        cpuCount: 1,
        memorySize: 1024,
        display: "1024x768",
        additionalDiskPaths: additionalDisks
    )

    #expect(serviceContext.additionalDiskPaths?.map(\.path) == additionalDisks.map(\.path))
}

@MainActor
@Test("a stored gateway network is refused, and only this run's choice selects one")
func testStoredGatewayNetworkIsRefused() throws {
    let tempDir = try createTempDirectory()
    defer { try? FileManager.default.removeItem(at: tempDir) }
    let vmDir = VMDirectory(Path(tempDir.path))
    _ = FileManager.default.createFile(atPath: vmDir.diskPath.path, contents: Data("disk".utf8))
    let gateway = NetworkMode.gateway(socket: "/tmp/net.sock")
    func mode(stored: NetworkMode, chosen: NetworkMode?) throws -> NetworkMode {
        let config = try VMConfig(
            os: "mock-os", macAddress: "00:11:22:33:44:55", display: "1024x768",
            networkMode: stored)
        let vm = MockVM(
            vmDirContext: VMDirContext(
                dir: vmDir, config: config, home: Home(fileManager: FileManager.default),
                storage: nil),
            virtualizationServiceFactory: { _ in MockVMVirtualizationService() },
            vncServiceFactory: { MockVNCService(vmDirectory: $0) })
        return try vm.createVMVirtualizationServiceContext(
            cpuCount: 1, memorySize: 1024, display: "1024x768", networkMode: chosen
        ).networkMode
    }

    #expect(throws: (any Error).self) { try mode(stored: gateway, chosen: nil) }
    #expect(try mode(stored: gateway, chosen: .nat) == .nat)
    #expect(try mode(stored: .nat, chosen: gateway) == gateway)
    let bridged = NetworkMode.bridged(interface: "en0")
    #expect(try mode(stored: bridged, chosen: nil) == bridged)
}

private func createTempDirectory() throws -> URL {
    let tempDir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
    return tempDir
}
