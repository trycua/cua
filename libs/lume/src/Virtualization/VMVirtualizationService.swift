import Foundation
import Virtualization

/// Framework-agnostic VM configuration
struct VMVirtualizationServiceContext {
    let cpuCount: Int
    let memorySize: UInt64
    let display: String
    let sharedDirectories: [SharedDirectory]?
    let mount: Path?
    let hardwareModel: Data?
    let machineIdentifier: Data?
    let macAddress: String
    let diskPath: Path
    let nvramPath: Path
    let recoveryMode: Bool
    let usbMassStoragePaths: [Path]?
    let additionalDiskPaths: [Path]?
    let networkMode: NetworkMode
    /// Adds a virtio socket device (for host port forwards over vsock and
    /// the guest time service).
    var socketDevice: Bool = false
    /// Host audio and clipboard devices to attach; all by default.
    var hostDevices: HostDeviceOptions = .all
    /// Vsock port on which the host serves its wall-clock time to the guest
    /// ([`GuestTimeService`]). Setting it also adds the socket device.
    var guestTimePort: UInt32? = nil
    /// Guest vsock ports carried to host Unix sockets
    /// ([`VsockUnixForwarder`]). Any mapping also adds the socket device.
    var vsockUnixForwards: [VsockUnixForward] = []

    /// Whether the configuration needs a virtio socket device.
    var needsSocketDevice: Bool {
        socketDevice || guestTimePort != nil || !vsockUnixForwards.isEmpty
    }
}

/// Protocol defining the interface for virtualization operations
@MainActor
protocol VMVirtualizationService {
    var state: VZVirtualMachine.State { get }
    /// The framework VM used by native display and VNC. Test services may return nil.
    var displayVirtualMachine: VZVirtualMachine? { get }
    func start() async throws
    func stop() async throws
    func pause() async throws
    func resume() async throws
    func updateSharedDirectories(_ sharedDirectories: [SharedDirectory]) async throws
    func waitForStop() async throws
    /// Writes the paused VM's full state (memory and devices) to `url`
    /// (Virtualization.framework `saveMachineStateTo`, macOS 14+).
    func saveMachineState(to url: URL) async throws
    /// Loads a state written by `saveMachineState(to:)` into this stopped VM,
    /// which is left paused. The configuration must match the saved one.
    func restoreMachineState(from url: URL) async throws
    /// Opens vsock streams to the guest, when the VM has a virtio socket
    /// device.
    func vsockConnector() -> VsockForwarder.Connect?
    /// Stops the host services that serve guest vsock connections (the
    /// `--vsock-unix` forwards): their listeners are removed and their open
    /// connections closed. Called when the VM's run ends.
    func stopVsockServices()
}

extension VMVirtualizationService {
    func vsockConnector() -> VsockForwarder.Connect? { nil }
    func stopVsockServices() {}
}

/// Base implementation of VMVirtualizationService using VZVirtualMachine
@MainActor
class BaseVirtualizationService: VMVirtualizationService {
    final class VirtualMachineHandle: @unchecked Sendable {
        let machine: VZVirtualMachine
        let queue: DispatchQueue

        init(machine: VZVirtualMachine, queue: DispatchQueue) {
            self.machine = machine
            self.queue = queue
        }
    }

    let virtualMachineHandle: VirtualMachineHandle
    var virtualMachine: VZVirtualMachine { virtualMachineHandle.machine }
    let recoveryMode: Bool  // Store whether we should start in recovery mode
    private let lifecycleMonitor: VMVirtualMachineLifecycleMonitor
    /// The guest time service and its listener. The device holds the
    /// listener and the listener its delegate weakly, so both live here.
    private var guestTimeService: (service: GuestTimeService, listener: VZVirtioSocketListener)?
    /// The `--vsock-unix` forwarders and their listeners, held for the same
    /// reason.
    private var vsockUnixForwarders: [(forwarder: VsockUnixForwarder, listener: VZVirtioSocketListener)] = []

    var state: VZVirtualMachine.State {
        let handle = virtualMachineHandle
        return handle.queue.sync { handle.machine.state }
    }

    var displayVirtualMachine: VZVirtualMachine? {
        virtualMachine
    }

    init(
        virtualMachine: VZVirtualMachine,
        queue: DispatchQueue,
        recoveryMode: Bool = false
    ) {
        self.virtualMachineHandle = VirtualMachineHandle(machine: virtualMachine, queue: queue)
        self.recoveryMode = recoveryMode
        self.lifecycleMonitor = VMVirtualMachineLifecycleMonitor()
        let handle = virtualMachineHandle
        let monitor = lifecycleMonitor
        handle.queue.sync {
            handle.machine.delegate = monitor
        }
    }

    func start() async throws {
        let handle = virtualMachineHandle
        let recoveryMode = recoveryMode
        try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<Void, Error>) in
            handle.queue.async {
                if #available(macOS 13, *) {
                    let startOptions = VZMacOSVirtualMachineStartOptions()
                    startOptions.startUpFromMacOSRecovery = recoveryMode
                    if recoveryMode {
                        Logger.info("Starting VM in recovery mode")
                    }
                    handle.machine.start(options: startOptions) { error in
                        if let error = error {
                            continuation.resume(throwing: error)
                        } else {
                            continuation.resume()
                        }
                    }
                } else {
                    Logger.info("Starting VM in normal mode")
                    handle.machine.start { result in
                        switch result {
                        case .success:
                            continuation.resume()
                        case .failure(let error):
                            continuation.resume(throwing: error)
                        }
                    }
                }
            }
        }
    }

    /// Whether `state` is a terminal Virtualization.framework state in which
    /// the guest is already gone and no further stop action is needed.
    nonisolated static func isTerminalState(_ state: VZVirtualMachine.State) -> Bool {
        state == .stopped || state == .error
    }

    /// Reconciles `VZVirtualMachine.stop(completionHandler:)` completion against
    /// `monitor` and the machine's current state.
    ///
    /// When the framework reports an error during a stop that raced with guest
    /// power-off (for example "The virtual machine stopped unexpectedly") while
    /// the machine is already in a terminal state, finish the lifecycle monitor
    /// so `VM.run()` exits and releases its config-file lock and owner record.
    nonisolated static func resolveStopCompletion(
        error: Error?,
        machineState: VZVirtualMachine.State,
        monitor: VMVirtualMachineLifecycleMonitor
    ) -> Result<Void, Error> {
        if let error, !isTerminalState(machineState) {
            return .failure(error)
        }
        monitor.stoppedByHost()
        return .success(())
    }

    func stop() async throws {
        let handle = virtualMachineHandle
        let monitor = lifecycleMonitor
        try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<Void, Error>) in
            handle.queue.async {
                if Self.isTerminalState(handle.machine.state) {
                    monitor.stoppedByHost()
                    continuation.resume()
                    return
                }
                handle.machine.stop { error in
                    switch Self.resolveStopCompletion(
                        error: error,
                        machineState: handle.machine.state,
                        monitor: monitor
                    ) {
                    case .success:
                        continuation.resume()
                    case .failure(let stopError):
                        continuation.resume(throwing: stopError)
                    }
                }
            }
        }
    }

    func pause() async throws {
        let handle = virtualMachineHandle
        try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<Void, Error>) in
            handle.queue.async {
                handle.machine.pause { result in
                    switch result {
                    case .success:
                        continuation.resume()
                    case .failure(let error):
                        continuation.resume(throwing: error)
                    }
                }
            }
        }
    }

    func resume() async throws {
        let handle = virtualMachineHandle
        try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<Void, Error>) in
            handle.queue.async {
                handle.machine.resume { result in
                    switch result {
                    case .success:
                        continuation.resume()
                    case .failure(let error):
                        continuation.resume(throwing: error)
                    }
                }
            }
        }
    }

    func updateSharedDirectories(_ sharedDirectories: [SharedDirectory]) async throws {
        let handle = virtualMachineHandle
        try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<Void, Error>) in
            handle.queue.async {
                guard let device = handle.machine.directorySharingDevices.first(where: {
                    ($0 as? VZVirtioFileSystemDevice)?.tag
                        == VZVirtioFileSystemDeviceConfiguration.macOSGuestAutomountTag
                }) as? VZVirtioFileSystemDevice else {
                    continuation.resume(
                        throwing: VMError.internalError(
                            "The VM was not started with a live shared-folder device"))
                    return
                }
                device.share = Self.createDirectoryShare(
                    sharedDirectories,
                    withLiveUpdatePlaceholder: true
                )
                continuation.resume()
            }
        }
    }

    func waitForStop() async throws {
        try await lifecycleMonitor.waitForStop()
    }

    /// Starts serving the host's time on vsock `port` ([`GuestTimeService`]).
    /// Called before the VM starts, so the guest finds it from early boot.
    func startGuestTimeService(port: UInt32) throws {
        let service = GuestTimeService(port: port)
        let listener = VZVirtioSocketListener()
        listener.delegate = service
        let handle = virtualMachineHandle
        let attached = handle.queue.sync { () -> Bool in
            guard let device = handle.machine.socketDevices.first as? VZVirtioSocketDevice
            else { return false }
            device.setSocketListener(listener, forPort: port)
            return true
        }
        guard attached else {
            throw VMError.internalError(
                "The guest time service needs a virtio socket device")
        }
        guestTimeService = (service, listener)
        Logger.info("Serving the host's time to the guest over vsock", metadata: ["port": "\(port)"])
    }

    /// Carries guest connections on each mapping's vsock port to its host
    /// Unix socket ([`VsockUnixForwarder`]). Called before the VM starts.
    func startVsockUnixForwards(
        _ forwards: [VsockUnixForward], guestTimePort: UInt32? = nil
    ) throws {
        try VsockUnixForward.validate(forwards, guestTimePort: guestTimePort)
        var started: [(forwarder: VsockUnixForwarder, listener: VZVirtioSocketListener)] = []
        for forward in forwards {
            let forwarder = try VsockUnixForwarder(forward: forward)
            let listener = VZVirtioSocketListener()
            listener.delegate = forwarder
            started.append((forwarder, listener))
        }
        let handle = virtualMachineHandle
        let attached = handle.queue.sync { () -> Bool in
            guard let device = handle.machine.socketDevices.first as? VZVirtioSocketDevice
            else { return false }
            for (forwarder, listener) in started {
                device.setSocketListener(listener, forPort: forwarder.forward.port)
            }
            return true
        }
        guard attached else {
            throw VMError.internalError("--vsock-unix needs a virtio socket device")
        }
        vsockUnixForwarders.append(contentsOf: started)
        for forward in forwards {
            Logger.info(
                "Forwarding guest vsock connections to a host Unix socket",
                metadata: ["port": "\(forward.port)", "path": forward.path])
        }
    }

    func stopVsockServices() {
        guard !vsockUnixForwarders.isEmpty else { return }
        let forwarders = vsockUnixForwarders
        vsockUnixForwarders = []
        let handle = virtualMachineHandle
        handle.queue.sync {
            guard let device = handle.machine.socketDevices.first as? VZVirtioSocketDevice
            else { return }
            for (forwarder, _) in forwarders {
                device.removeSocketListener(forPort: forwarder.forward.port)
            }
        }
        for (forwarder, _) in forwarders {
            forwarder.stop()
        }
    }

    func vsockConnector() -> VsockForwarder.Connect? {
        let handle = virtualMachineHandle
        let hasDevice = handle.queue.sync { !handle.machine.socketDevices.isEmpty }
        guard hasDevice else { return nil }
        return { port in
            let result = VsockConnectResult()
            handle.queue.async {
                guard let device = handle.machine.socketDevices.first as? VZVirtioSocketDevice
                else {
                    result.finish(nil)
                    return
                }
                device.connect(toPort: port) { outcome in
                    switch outcome {
                    case .success(let connection):
                        let box = VsockConnectionBox(connection)
                        result.finish(
                            VsockForwarder.Stream(
                                fd: connection.fileDescriptor,
                                close: { box.connection.close() }))
                    case .failure:
                        result.finish(nil)
                    }
                }
            }
            return result.wait(seconds: 5)
        }
    }

    func saveMachineState(to url: URL) async throws {
        let handle = virtualMachineHandle
        try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<Void, Error>) in
            handle.queue.async {
                handle.machine.saveMachineStateTo(url: url) { error in
                    if let error {
                        continuation.resume(throwing: error)
                    } else {
                        continuation.resume()
                    }
                }
            }
        }
    }

    func restoreMachineState(from url: URL) async throws {
        let handle = virtualMachineHandle
        try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<Void, Error>) in
            handle.queue.async {
                handle.machine.restoreMachineStateFrom(url: url) { error in
                    if let error {
                        continuation.resume(throwing: error)
                    } else {
                        continuation.resume()
                    }
                }
            }
        }
    }

    // Helper methods for creating common configurations
    static func createStorageDeviceConfiguration(
        diskPath: Path,
        readOnly: Bool = false,
        cachingMode: VZDiskImageCachingMode = .automatic
    ) throws
        -> VZStorageDeviceConfiguration
    {
        return VZVirtioBlockDeviceConfiguration(
            attachment: try VZDiskImageStorageDeviceAttachment(
                url: diskPath.url,
                readOnly: readOnly,
                cachingMode: cachingMode,
                synchronizationMode: VZDiskImageSynchronizationMode.fsync
            )
        )
    }

    static func createUSBMassStorageDeviceConfiguration(
        diskPath: Path,
        readOnly: Bool = false,
        cachingMode: VZDiskImageCachingMode = .automatic
    )
        throws
        -> VZStorageDeviceConfiguration
    {
        if #available(macOS 15.0, *) {
            return VZUSBMassStorageDeviceConfiguration(
                attachment: try VZDiskImageStorageDeviceAttachment(
                    url: diskPath.url,
                    readOnly: readOnly,
                    cachingMode: cachingMode,
                    synchronizationMode: VZDiskImageSynchronizationMode.fsync
                )
            )
        } else {
            // Fallback to normal storage device if USB mass storage not available
            return try createStorageDeviceConfiguration(
                diskPath: diskPath, readOnly: readOnly, cachingMode: cachingMode)
        }
    }

    static func createNetworkDeviceConfiguration(
        macAddress: String,
        networkMode: NetworkMode = .nat
    ) throws -> VZNetworkDeviceConfiguration {
        let network = VZVirtioNetworkDeviceConfiguration()
        guard let vzMacAddress = VZMACAddress(string: macAddress) else {
            throw VMConfigError.invalidMachineIdentifier
        }

        switch networkMode {
        case .nat:
            network.attachment = VZNATNetworkDeviceAttachment()
        case .bridged(let interfaceName):
            let availableInterfaces = VZBridgedNetworkInterface.networkInterfaces
            guard let bridgeInterface = availableInterfaces.first(where: { iface in
                if let name = interfaceName {
                    return iface.identifier == name
                }
                // Auto-select: prefer the first active interface
                return true
            }) else {
                if let name = interfaceName {
                    let available = availableInterfaces.map { $0.identifier }.joined(separator: ", ")
                    throw VMConfigError.noBridgeInterfaceFound(
                        requested: name,
                        available: available.isEmpty ? "none" : available
                    )
                }
                throw VMConfigError.noBridgeInterfaceFound(
                    requested: nil,
                    available: "none"
                )
            }
            Logger.info(
                "Using bridged network interface",
                metadata: [
                    "interface": bridgeInterface.identifier,
                    "localizedName": bridgeInterface.localizedDisplayName ?? "unknown",
                ])
            network.attachment = VZBridgedNetworkDeviceAttachment(interface: bridgeInterface)
        case .gateway(let socket):
            Logger.info("Using gateway networking", metadata: ["socket": socket])
            network.attachment = try GatewayNetwork.attachment(socket: socket)
        }

        network.macAddress = vzMacAddress
        return network
    }

    static func createDirectorySharingDevices(
        sharedDirectories: [SharedDirectory]?,
        withLiveUpdatePlaceholder: Bool = false
    )
        -> [VZDirectorySharingDeviceConfiguration]
    {
        let grouped = Dictionary(grouping: sharedDirectories ?? [], by: \.tag)
        let automountTag = VZVirtioFileSystemDeviceConfiguration.macOSGuestAutomountTag
        // Sorted by tag: a saved machine state restores only into the same
        // devices in the same order, so the order must not depend on
        // dictionary iteration.
        return grouped.sorted { $0.key < $1.key }.map { tag, directories in
            let device = VZVirtioFileSystemDeviceConfiguration(tag: tag)
            device.share = createDirectoryShare(
                directories,
                withLiveUpdatePlaceholder: withLiveUpdatePlaceholder && tag == automountTag
            )
            return device
        }
    }

    nonisolated static func createDirectoryShare(
        _ sharedDirectories: [SharedDirectory],
        withLiveUpdatePlaceholder: Bool = false
    ) -> VZDirectoryShare {
        var directories: [String: VZSharedDirectory] = [:]
        if withLiveUpdatePlaceholder {
            // Live updates work reliably when VZMultipleDirectoryShare starts populated.
            // Starting macOS with an entirely empty share leaves its automounted
            // VirtioFS root stale after the first update. Keep one hidden, harmless
            // entry so replacing the share invalidates the guest mount correctly.
            directories[".lume-live-share"] = VZSharedDirectory(
                url: URL(fileURLWithPath: "/var/empty", isDirectory: true),
                readOnly: true
            )
        }
        for sharedDirectory in sharedDirectories {
            let url = URL(fileURLWithPath: sharedDirectory.hostPath)
            let directory = VZSharedDirectory(url: url, readOnly: sharedDirectory.readOnly)
            let baseName = url.lastPathComponent.isEmpty ? "Shared Folder" : url.lastPathComponent
            var name = baseName
            var suffix = 2
            while directories[name] != nil {
                name = "\(baseName) (\(suffix))"
                suffix += 1
            }
            directories[name] = directory
        }
        return VZMultipleDirectoryShare(directories: directories)
    }
}

/// macOS-specific virtualization service
@MainActor
final class DarwinVirtualizationService: BaseVirtualizationService {
    static func createConfiguration(_ config: VMVirtualizationServiceContext) throws
        -> VZVirtualMachineConfiguration
    {
        let vzConfig = VZVirtualMachineConfiguration()
        vzConfig.cpuCount = config.cpuCount
        vzConfig.memorySize = config.memorySize

        // Platform configuration
        guard let machineIdentifier = config.machineIdentifier else {
            throw VMConfigError.emptyMachineIdentifier
        }

        guard let hardwareModel = config.hardwareModel else {
            throw VMConfigError.emptyHardwareModel
        }

        let platform = VZMacPlatformConfiguration()
        platform.auxiliaryStorage = VZMacAuxiliaryStorage(url: config.nvramPath.url)
        Logger.info("Pre-VZMacHardwareModel: hardwareModel=\(hardwareModel)")
        guard let vzHardwareModel = VZMacHardwareModel(dataRepresentation: hardwareModel) else {
            throw VMConfigError.invalidHardwareModel
        }
        platform.hardwareModel = vzHardwareModel
        guard
            let vzMachineIdentifier = VZMacMachineIdentifier(dataRepresentation: machineIdentifier)
        else {
            throw VMConfigError.invalidMachineIdentifier
        }
        platform.machineIdentifier = vzMachineIdentifier
        vzConfig.platform = platform
        vzConfig.bootLoader = VZMacOSBootLoader()

        // Use an explicit framebuffer configuration. Deriving the display from host
        // points and backing scale can leave VZVirtualMachineView with a black
        // framebuffer when native and VNC displays are attached concurrently.
        let display = VMDisplayResolution(string: config.display)!
        let graphics = VZMacGraphicsDeviceConfiguration()
        graphics.displays = [
            VZMacGraphicsDisplayConfiguration(
                widthInPixels: display.width,
                heightInPixels: display.height,
                pixelsPerInch: 220
            )
        ]
        vzConfig.graphicsDevices = [graphics]

        // Common configurations
        vzConfig.keyboards = [VZUSBKeyboardConfiguration()]
        vzConfig.pointingDevices = [VZUSBScreenCoordinatePointingDeviceConfiguration()]
        var storageDevices = [try createStorageDeviceConfiguration(diskPath: config.diskPath)]
        if let mount = config.mount {
            storageDevices.append(
                try createStorageDeviceConfiguration(diskPath: mount, readOnly: true))
        }
        // Add USB mass storage devices if specified
        if #available(macOS 15.0, *), let usbPaths = config.usbMassStoragePaths, !usbPaths.isEmpty {
            for usbPath in usbPaths {
                storageDevices.append(
                    try createUSBMassStorageDeviceConfiguration(diskPath: usbPath, readOnly: true))
            }
        }
        // Attach additional read-write disks as virtio-blk (USB mass storage is rejected for macOS guests).
        if let extraDisks = config.additionalDiskPaths {
            for diskPath in extraDisks {
                storageDevices.append(
                    try createStorageDeviceConfiguration(diskPath: diskPath, readOnly: false))
            }
        }
        vzConfig.storageDevices = storageDevices
        vzConfig.networkDevices = [
            try createNetworkDeviceConfiguration(
                macAddress: config.macAddress,
                networkMode: config.networkMode
            )
        ]
        vzConfig.memoryBalloonDevices = [VZVirtioTraditionalMemoryBalloonDeviceConfiguration()]
        vzConfig.entropyDevices = [VZVirtioEntropyDeviceConfiguration()]
        if config.needsSocketDevice {
            vzConfig.socketDevices = [VZVirtioSocketDeviceConfiguration()]
        }
        
        // Host audio and clipboard devices (each can be left out).
        config.hostDevices.apply(to: vzConfig)

        // Optional serial console for debugging. When LUME_SERIAL_CONSOLE points
        // at a writable path, attach a virtio serial port whose output is written
        // there. Useful for observing early boot / recoveryOS behaviour that has
        // no other headless channel.
        if let serialLogPath = ProcessInfo.processInfo.environment["LUME_SERIAL_CONSOLE"],
            !serialLogPath.isEmpty
        {
            if !FileManager.default.fileExists(atPath: serialLogPath) {
                FileManager.default.createFile(atPath: serialLogPath, contents: nil)
            }
            if let writeHandle = FileHandle(forWritingAtPath: serialLogPath) {
                writeHandle.seekToEndOfFile()
                let serialAttachment = VZFileHandleSerialPortAttachment(
                    fileHandleForReading: nil,
                    fileHandleForWriting: writeHandle
                )
                // 1) Classic virtio serial port.
                let serialPort = VZVirtioConsoleDeviceSerialPortConfiguration()
                serialPort.attachment = serialAttachment
                vzConfig.serialPorts = [serialPort]
                // 2) A virtio console port marked isConsole, which designates it
                //    as the system console — some guests route console output here.
                let consoleDevice = VZVirtioConsoleDeviceConfiguration()
                let consolePort = VZVirtioConsolePortConfiguration()
                consolePort.isConsole = true
                consolePort.name = "lume.console"
                consolePort.attachment = serialAttachment
                consoleDevice.ports[0] = consolePort
                vzConfig.consoleDevices.append(consoleDevice)
                Logger.info("Attached serial console", metadata: ["path": serialLogPath])
            } else {
                Logger.error(
                    "Failed to open serial console log for writing",
                    metadata: ["path": serialLogPath])
            }
        }

        // Directory sharing. Keep a populated macOS automount device available so
        // the native toolbar can replace its share while the VM is running.
        var directorySharingDevices = createDirectorySharingDevices(
            sharedDirectories: config.sharedDirectories,
            withLiveUpdatePlaceholder: true
        )
        let automountTag = VZVirtioFileSystemDeviceConfiguration.macOSGuestAutomountTag
        if !directorySharingDevices.contains(where: {
            ($0 as? VZVirtioFileSystemDeviceConfiguration)?.tag == automountTag
        }) {
            let device = VZVirtioFileSystemDeviceConfiguration(tag: automountTag)
            device.share = createDirectoryShare([], withLiveUpdatePlaceholder: true)
            directorySharingDevices.append(device)
        }
        vzConfig.directorySharingDevices = directorySharingDevices

        // USB Controller configuration
        if #available(macOS 15.0, *) {
            let usbControllerConfiguration = VZXHCIControllerConfiguration()
            vzConfig.usbControllers = [usbControllerConfiguration]
        }

        try vzConfig.validate()
        return vzConfig
    }

    static func generateMacAddress() -> String {
        VZMACAddress.randomLocallyAdministered().string
    }

    static func generateMachineIdentifier() -> Data {
        VZMacMachineIdentifier().dataRepresentation
    }

    func createAuxiliaryStorage(at path: Path, hardwareModel: Data) throws {
        guard let vzHardwareModel = VZMacHardwareModel(dataRepresentation: hardwareModel) else {
            throw VMConfigError.invalidHardwareModel
        }
        _ = try VZMacAuxiliaryStorage(creatingStorageAt: path.url, hardwareModel: vzHardwareModel)
    }

    init(configuration: VMVirtualizationServiceContext) throws {
        let vzConfig = try Self.createConfiguration(configuration)
        let queue = DispatchQueue(
            label: "ai.cua.lume.virtual-machine.darwin",
            qos: .userInteractive
        )
        super.init(
            virtualMachine: VZVirtualMachine(configuration: vzConfig, queue: queue),
            queue: queue,
            recoveryMode: configuration.recoveryMode)
        if let port = configuration.guestTimePort {
            try startGuestTimeService(port: port)
        }
        if !configuration.vsockUnixForwards.isEmpty {
            try startVsockUnixForwards(
                configuration.vsockUnixForwards, guestTimePort: configuration.guestTimePort)
        }
    }

    func installMacOS(imagePath: Path, progressHandler: (@Sendable (Double) -> Void)?) async throws
    {
        let handle = virtualMachineHandle
        try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<Void, Error>) in
            handle.queue.async {
                let installer = VZMacOSInstaller(
                    virtualMachine: handle.machine, restoringFromImageAt: imagePath.url)
                Logger.info("Starting macOS installation")

                let progressObserver = progressHandler.map { progressHandler in
                    installer.progress.observe(
                        \.fractionCompleted, options: [.initial, .new]
                    ) { (progress, change) in
                        if let newValue = change.newValue {
                            progressHandler(newValue)
                        }
                    }
                }

                installer.install { result in
                    withExtendedLifetime(progressObserver) {
                        switch result {
                        case .success:
                            continuation.resume()
                        case .failure(let error):
                            Logger.error("Failed to install, error=\(error))")
                            continuation.resume(throwing: error)
                        }
                    }
                }
            }
        }
        Logger.info("macOS installation finished")
    }
}

/// Linux-specific virtualization service
@MainActor
final class LinuxVirtualizationService: BaseVirtualizationService {
    static func createConfiguration(_ config: VMVirtualizationServiceContext) throws
        -> VZVirtualMachineConfiguration
    {
        let vzConfig = VZVirtualMachineConfiguration()
        vzConfig.cpuCount = config.cpuCount
        vzConfig.memorySize = config.memorySize

        // Platform configuration
        let platform = VZGenericPlatformConfiguration()
        if #available(macOS 15, *) {
            platform.isNestedVirtualizationEnabled =
                VZGenericPlatformConfiguration.isNestedVirtualizationSupported
        }
        vzConfig.platform = platform

        let bootLoader = VZEFIBootLoader()
        bootLoader.variableStore = VZEFIVariableStore(url: config.nvramPath.url)
        vzConfig.bootLoader = bootLoader

        // Graphics configuration
        let display = VMDisplayResolution(string: config.display)!
        let graphics = VZVirtioGraphicsDeviceConfiguration()
        graphics.scanouts = [
            VZVirtioGraphicsScanoutConfiguration(
                widthInPixels: display.width,
                heightInPixels: display.height
            )
        ]
        vzConfig.graphicsDevices = [graphics]

        // Common configurations
        vzConfig.keyboards = [VZUSBKeyboardConfiguration()]
        vzConfig.pointingDevices = [VZUSBScreenCoordinatePointingDeviceConfiguration()]
        // Use .cached caching mode for Linux VMs to prevent filesystem corruption.
        // The default .automatic mode causes EXT4/filesystem corruption in Linux guests
        // due to a known issue in Apple's Virtualization framework.
        // See: https://github.com/utmapp/UTM/pull/5919, https://github.com/lima-vm/lima/pull/2026
        let diskCachingMode = VZDiskImageCachingMode.cached
        var storageDevices = [try createStorageDeviceConfiguration(
            diskPath: config.diskPath, cachingMode: diskCachingMode)]
        if let mount = config.mount {
            storageDevices.append(
                try createStorageDeviceConfiguration(
                    diskPath: mount, readOnly: true, cachingMode: diskCachingMode))
        }
        // Add USB mass storage devices if specified
        if #available(macOS 15.0, *), let usbPaths = config.usbMassStoragePaths, !usbPaths.isEmpty {
            for usbPath in usbPaths {
                storageDevices.append(
                    try createUSBMassStorageDeviceConfiguration(
                        diskPath: usbPath, readOnly: true, cachingMode: diskCachingMode))
            }
        }
        // Attach additional read-write disks as virtio-blk.
        if let extraDisks = config.additionalDiskPaths {
            for diskPath in extraDisks {
                storageDevices.append(
                    try createStorageDeviceConfiguration(
                        diskPath: diskPath, readOnly: false, cachingMode: diskCachingMode))
            }
        }
        vzConfig.storageDevices = storageDevices
        vzConfig.networkDevices = [
            try createNetworkDeviceConfiguration(
                macAddress: config.macAddress,
                networkMode: config.networkMode
            )
        ]
        vzConfig.memoryBalloonDevices = [VZVirtioTraditionalMemoryBalloonDeviceConfiguration()]
        vzConfig.entropyDevices = [VZVirtioEntropyDeviceConfiguration()]
        if config.needsSocketDevice {
            vzConfig.socketDevices = [VZVirtioSocketDeviceConfiguration()]
        }

        // Host audio and clipboard devices (each can be left out).
        config.hostDevices.apply(to: vzConfig)

        // Directory sharing
        var directorySharingDevices = createDirectorySharingDevices(
            sharedDirectories: config.sharedDirectories)

        // Add Rosetta support if available
        if #available(macOS 13.0, *) {
            if VZLinuxRosettaDirectoryShare.availability == .installed {
                do {
                    let rosettaShare = try VZLinuxRosettaDirectoryShare()
                    let rosettaDevice = VZVirtioFileSystemDeviceConfiguration(tag: "rosetta")
                    rosettaDevice.share = rosettaShare
                    directorySharingDevices.append(rosettaDevice)
                    Logger.info("Added Rosetta support to Linux VM")
                } catch {
                    Logger.info("Failed to add Rosetta support: \(error.localizedDescription)")
                }
            } else {
                Logger.info("Rosetta not installed, skipping Rosetta support")
            }
        }

        if !directorySharingDevices.isEmpty {
            vzConfig.directorySharingDevices = directorySharingDevices
        }

        // USB Controller configuration
        if #available(macOS 15.0, *) {
            let usbControllerConfiguration = VZXHCIControllerConfiguration()
            vzConfig.usbControllers = [usbControllerConfiguration]
        }

        try vzConfig.validate()
        return vzConfig
    }

    func generateMacAddress() -> String {
        VZMACAddress.randomLocallyAdministered().string
    }

    func createNVRAM(at path: Path) throws {
        _ = try VZEFIVariableStore(creatingVariableStoreAt: path.url)
    }

    init(configuration: VMVirtualizationServiceContext) throws {
        let vzConfig = try Self.createConfiguration(configuration)
        let queue = DispatchQueue(
            label: "ai.cua.lume.virtual-machine.linux",
            qos: .userInteractive
        )
        super.init(
            virtualMachine: VZVirtualMachine(configuration: vzConfig, queue: queue),
            queue: queue
        )
        if let port = configuration.guestTimePort {
            try startGuestTimeService(port: port)
        }
        if !configuration.vsockUnixForwards.isEmpty {
            try startVsockUnixForwards(
                configuration.vsockUnixForwards, guestTimePort: configuration.guestTimePort)
        }
    }
}

/// One vsock connect's answer, handed from the VM's queue to the waiting
/// thread.
final class VsockConnectResult: @unchecked Sendable {
    private let done = DispatchSemaphore(value: 0)
    private let lock = NSLock()
    private var stream: VsockForwarder.Stream?
    private var finished = false
    private var abandoned = false

    func finish(_ stream: VsockForwarder.Stream?) {
        lock.lock()
        let late = abandoned
        if !late {
            self.stream = stream
            finished = true
        }
        lock.unlock()
        // An answer after the waiter gave up: nobody will use the stream.
        if late { stream?.close() }
        done.signal()
    }

    func wait(seconds: Double) -> VsockForwarder.Stream? {
        let timedOut = done.wait(timeout: .now() + seconds) == .timedOut
        lock.lock()
        defer { lock.unlock() }
        if timedOut && !finished {
            abandoned = true
            return nil
        }
        return stream
    }
}

/// Keeps a vsock connection open until its stream is closed (closing it is
/// thread-safe).
final class VsockConnectionBox: @unchecked Sendable {
    let connection: VZVirtioSocketConnection
    init(_ connection: VZVirtioSocketConnection) { self.connection = connection }
}
