import Foundation

@testable import lume

@MainActor
class MockVM: VM {
    private var mockIsRunning = false

    override func getOSType() -> String {
        return "mock-os"
    }

    override func setup(
        ipswPath: String, cpuCount: Int, memorySize: UInt64, diskSize: UInt64, display: String
    ) async throws {
        // Mock setup implementation
        vmDirContext.config.setCpuCount(cpuCount)
        vmDirContext.config.setMemorySize(memorySize)
        vmDirContext.config.setDiskSize(diskSize)
        vmDirContext.config.setMacAddress("00:11:22:33:44:55")
        try vmDirContext.saveConfig()
    }

    override func run(
        displayMode: DisplayMode = .vnc, sharedDirectories: [SharedDirectory], mount: Path?,
        vncPort: Int = 0, vncPassword: String? = nil, recoveryMode: Bool = false,
        usbMassStoragePaths: [Path]? = nil, additionalDiskPaths: [Path]? = nil,
        stackedDiskSpecs: [StackedDiskSpec]? = nil,
        rootDisk: RootDisk = RootDisk(),
        vsockForwards: [VsockPortForwarder.Rule]? = nil,
        nbdDisks: NBDDisks? = nil,
        stopTimeout: TimeInterval? = nil,
        flatSharedDirectory: Bool = false,
        networkMode: NetworkMode? = nil, clipboard: Bool = false,
        vncPolicy: VNCPolicy = .enabled, forwards: [UInt16] = [],
        hostDevices: HostDeviceOptions = .all,
        guestTimePort: UInt32? = nil
    ) async throws {
        mockIsRunning = true
        try await super.run(
            displayMode: displayMode, sharedDirectories: sharedDirectories, mount: mount,
            vncPort: vncPort, vncPassword: vncPassword, recoveryMode: recoveryMode,
            usbMassStoragePaths: usbMassStoragePaths,
            additionalDiskPaths: additionalDiskPaths,
            stackedDiskSpecs: stackedDiskSpecs,
            rootDisk: rootDisk,
            vsockForwards: vsockForwards,
            nbdDisks: nbdDisks,
            stopTimeout: stopTimeout,
            flatSharedDirectory: flatSharedDirectory,
            networkMode: networkMode, clipboard: clipboard,
            vncPolicy: vncPolicy, forwards: forwards,
            hostDevices: hostDevices,
            guestTimePort: guestTimePort
        )
    }

    override func stop(force: Bool, timeout: TimeInterval) async throws {
        mockIsRunning = false
        try await super.stop(force: force, timeout: timeout)
    }
}
