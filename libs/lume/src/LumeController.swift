import ArgumentParser
import Foundation
import Virtualization

// MARK: - Shared VM Manager

@MainActor
final class SharedVM {
    static let shared: SharedVM = SharedVM()
    private var runningVMs: [String: VM] = [:]

    private init() {}

    func getVM(name: String) -> VM? {
        return runningVMs[name]
    }

    func setVM(name: String, vm: VM) {
        runningVMs[name] = vm
    }

    func removeVM(name: String) {
        runningVMs.removeValue(forKey: name)
    }

    /// A VM other than `name` this process runs with MAC address `mac`.
    func runningName(withMAC mac: String, except name: String) -> String? {
        runningVMs.first { $0.key != name && $0.value.config.macAddress?.lowercased() == mac.lowercased() }?.key
    }

    /// Removes the entry for `name` only while it still holds `vm`, so a run
    /// that ends never drops a later run's entry.
    func removeVM(name: String, ifSame vm: VM) {
        if runningVMs[name] === vm {
            runningVMs.removeValue(forKey: name)
        }
    }

    /// The cached VM for `name` while its guest still runs in this process.
    /// An entry for a guest that already stopped is dropped.
    func liveVM(name: String) -> VM? {
        guard let vm = runningVMs[name] else { return nil }
        guard vm.isRunActive else {
            runningVMs.removeValue(forKey: name)
            return nil
        }
        return vm
    }

    /// Drops cached VMs whose guest no longer runs in this process, such as a
    /// guest that shut itself down.
    func removeStoppedVMs() {
        runningVMs = runningVMs.filter { $0.value.isRunActive }
    }
}

// MARK: - Pull Progress Tracker

/// Tracks async pulls keyed by VM name: their byte progress (read by
/// `GET /lume/vms/:name`), their errors, and the task running each async pull
/// so `POST /lume/pull/cancel` can stop it.
///
/// Every pull gets a token from `begin`; progress and the final outcome are
/// only applied while that token is the name's current pull, so a late
/// progress update can never bring back a finished or cancelled entry.
actor PullProgressTracker {
    static let shared = PullProgressTracker()

    enum Outcome: Sendable {
        case completed
        case failed(String)
        case cancelled
    }

    enum CancelOutcome: Sendable, Equatable {
        /// No cancellable pull runs for the name.
        case notFound
        /// The pull task ended; its partial files are gone.
        case cancelled
        /// The pull task did not end within the timeout.
        case timedOut
    }

    private struct ActivePull {
        let token: UUID
        let cancellable: Bool
        var progress: PullProgress
        var task: Task<Void, Never>?
        var cancelRequested = false
    }

    private var active: [String: ActivePull] = [:]
    private var errors: [String: String] = [:]
    private var waiters: [UUID: [UUID: CheckedContinuation<Bool, Never>]] = [:]

    init() {}

    /// Starts tracking a pull for `name` and returns its token. A cancellable
    /// pull is one whose task is handed over with `attach`.
    func begin(name: String, cancellable: Bool) -> UUID {
        let token = UUID()
        active[name] = ActivePull(token: token, cancellable: cancellable, progress: .zero)
        errors.removeValue(forKey: name)
        return token
    }

    /// The token of the cancellable pull running for `name`, if any.
    func activeCancellableToken(for name: String) -> UUID? {
        guard let entry = active[name], entry.cancellable else { return nil }
        return entry.token
    }

    /// Hands over the task running the pull `token`. If a cancel already
    /// arrived, the task is cancelled right away.
    func attach(_ task: Task<Void, Never>, name: String, token: UUID) {
        guard var entry = active[name], entry.token == token else { return }
        entry.task = task
        active[name] = entry
        if entry.cancelRequested { task.cancel() }
    }

    func setProgress(_ value: PullProgress, for name: String, token: UUID) {
        guard var entry = active[name], entry.token == token, !entry.cancelRequested else { return }
        entry.progress = value
        active[name] = entry
    }

    /// Records how the pull `token` ended and wakes up anyone waiting on it.
    /// A pull that was asked to cancel leaves no entry and no error behind.
    func finish(name: String, token: UUID, outcome: Outcome) {
        if let entry = active[name], entry.token == token {
            active.removeValue(forKey: name)
            if case .failed(let message) = outcome, !entry.cancelRequested {
                errors[name] = message
            } else {
                errors.removeValue(forKey: name)
            }
        }
        if let pending = waiters.removeValue(forKey: token) {
            for continuation in pending.values { continuation.resume(returning: true) }
        }
    }

    /// Cancels the async pull running for `name` and waits up to `timeout`
    /// seconds for its task to end (the task cleans up before it ends).
    func cancel(name: String, timeout: TimeInterval = 30) async -> CancelOutcome {
        guard var entry = active[name], entry.cancellable else { return .notFound }
        let token = entry.token
        entry.cancelRequested = true
        active[name] = entry
        entry.task?.cancel()

        let waiterId = UUID()
        let timer = Task { [weak self] in
            try? await Task.sleep(nanoseconds: UInt64(max(0, timeout) * 1_000_000_000))
            await self?.expireWaiter(token: token, waiterId: waiterId)
        }
        let ended = await withCheckedContinuation { continuation in
            waiters[token, default: [:]][waiterId] = continuation
        }
        timer.cancel()
        return ended ? .cancelled : .timedOut
    }

    private func expireWaiter(token: UUID, waiterId: UUID) {
        if let continuation = waiters[token]?.removeValue(forKey: waiterId) {
            continuation.resume(returning: false)
        }
    }

    func getPullProgress(for name: String) -> PullProgress? {
        guard let entry = active[name], !entry.cancelRequested else { return nil }
        return entry.progress
    }

    func getProgress(for name: String) -> Double? {
        getPullProgress(for: name)?.percent
    }

    func getError(for name: String) -> String? {
        return errors[name]
    }

    func isPulling(_ name: String) -> Bool {
        return active[name] != nil
    }
}

/// Entrypoint for Commands and API server
final class LumeController {
    // MARK: - Properties

    let home: Home
    private let imageLoaderFactory: ImageLoaderFactory
    private let vmFactory: VMFactory
    private let runLockProbe: RunLockProbe
    private let hostVolumeSpaceProbe: HostVolumeSpaceProbe

    // MARK: - Initialization

    init(
        home: Home = Home(),
        imageLoaderFactory: ImageLoaderFactory = DefaultImageLoaderFactory(),
        vmFactory: VMFactory = DefaultVMFactory(),
        runLockProbe: RunLockProbe = LsofRunLockProbe(),
        hostVolumeSpaceProbe: HostVolumeSpaceProbe = FoundationHostVolumeSpaceProbe()
    ) {
        self.home = home
        self.imageLoaderFactory = imageLoaderFactory
        self.vmFactory = vmFactory
        self.runLockProbe = runLockProbe
        self.hostVolumeSpaceProbe = hostVolumeSpaceProbe
    }

    // MARK: - Public VM Management Methods

    /// The VMs whose guests are running, across all storage locations unless
    /// `storage` names one. Cache entries for guests that already stopped are
    /// dropped first, so a guest that shut itself down is not counted as running.
    @MainActor
    public func runningVMs(storage: String? = nil) throws -> [VMDetails] {
        SharedVM.shared.removeStoppedVMs()
        return try list(storage: storage).filter { $0.status == "running" }
    }

    /// Lists all virtual machines in the system
    /// Uses a lightweight path that reads config directly without instantiating full VM objects
    @MainActor
    public func list(storage: String? = nil) throws -> [VMDetails] {
        do {
            if let storage = storage {
                // If storage is specified, only return VMs from that location
                if storage.contains("/") || storage.contains("\\") {
                    // Direct path - check if it exists
                    if !FileManager.default.fileExists(atPath: storage) {
                        // Return empty array if the path doesn't exist
                        return []
                    }

                    // Try to get all VMs from the specified path
                    let directoryURL = URL(fileURLWithPath: storage)
                    let contents = try FileManager.default.contentsOfDirectory(
                        at: directoryURL,
                        includingPropertiesForKeys: [.isDirectoryKey],
                        options: .skipsHiddenFiles
                    )

                    let statuses = contents.compactMap { subdir -> VMDetails? in
                        guard let isDirectory = try? subdir.resourceValues(forKeys: [.isDirectoryKey]).isDirectory,
                              isDirectory else {
                            return nil
                        }

                        let vmName = subdir.lastPathComponent
                        guard let vmDir = try? home.getVMDirectoryFromPath(vmName, storagePath: storage),
                              vmDir.initialized() else {
                            return nil
                        }

                        return getVMDetailsLightweight(vmDir: vmDir, locationName: storage)
                    }
                    return statuses.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
                } else {
                    // Named storage
                    let vmsWithLoc = try home.getAllVMDirectories()
                    let statuses = vmsWithLoc.compactMap { vmWithLoc -> VMDetails? in
                        // Only include VMs from the specified location
                        if vmWithLoc.locationName != storage {
                            return nil
                        }
                        return getVMDetailsLightweight(
                            vmDir: vmWithLoc.directory,
                            locationName: vmWithLoc.locationName
                        )
                    }
                    return statuses.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
                }
            } else {
                // No storage filter - get all VMs
                let vmsWithLoc = try home.getAllVMDirectories()
                let statuses = vmsWithLoc.compactMap { vmWithLoc -> VMDetails? in
                    return getVMDetailsLightweight(
                        vmDir: vmWithLoc.directory,
                        locationName: vmWithLoc.locationName
                    )
                }
                return statuses.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
            }
        } catch {
            Logger.error("Failed to list VMs", metadata: ["error": error.localizedDescription])
            throw error
        }
    }

    /// Parses the VNC port from a VNC URL
    /// - Parameter url: VNC URL like "vnc://:password@127.0.0.1:62295"
    /// - Returns: The port number if successfully parsed, nil otherwise
    private func parseVNCPort(from url: String) -> UInt16? {
        // URL format: vnc://:password@host:port
        guard let urlComponents = URLComponents(string: url.replacingOccurrences(of: "vnc://", with: "http://")),
              let port = urlComponents.port else {
            return nil
        }
        return UInt16(port)
    }

    /// Get VM details using lightweight path (no VM object instantiation)
    /// Checks provisioning marker first, then SharedVM cache for running status
    @MainActor
    private func getVMDetailsLightweight(vmDir: VMDirectory, locationName: String) -> VMDetails? {
        let vmName = vmDir.name

        // Check provisioning marker FIRST - if present, VM may be in creation
        if let marker = vmDir.loadProvisioningMarker() {
            // Check if VM is actually complete (has all required files)
            // If complete, the marker is stale and should be auto-cleaned
            let hasRequiredFiles = vmDir.diskPath.exists() && vmDir.nvramPath.exists()
            
            if hasRequiredFiles {
                // VM is complete but marker wasn't cleaned up (e.g., after unattended setup)
                // Auto-cleanup the stale marker
                vmDir.clearProvisioningMarker()
                Logger.info("Auto-cleaned stale provisioning marker for complete VM", metadata: ["name": vmName])
                // Fall through to normal status check below
            } else {
                // VM is still being provisioned
                let status = marker.isStale() ? "provisioning (stale)" : "provisioning"
                if marker.isStale() {
                    Logger.info("VM provisioning may be stuck", metadata: [
                        "name": vmName,
                        "operation": marker.operation,
                        "hint": "If creation was interrupted, delete with: lume delete \(vmName)"
                    ])
                }
                return vmDir.getDetails(
                    locationName: locationName,
                    status: status,
                    provisioningOperation: marker.operation,
                    vncUrl: nil,
                    ipAddress: nil,
                    sshAvailable: nil
                )
            }
        }

        // Check if VM is running via SharedVM cache (same-process fast path)
        let runningVM = SharedVM.shared.liveVM(name: vmName)
        var isRunning = runningVM != nil

        // Get VNC URL and IP address only if running
        var vncUrl: String? = nil
        var ipAddress: String? = nil
        var sshAvailable: Bool? = nil

        // If not in cache, check if session file exists (cross-process fallback)
        // Session files are created when VM starts and deleted when VM stops.
        // Each marker kind carries its own liveness proof, and a marker that
        // cannot prove liveness is stale and gets cleaned up.
        var sessionSuppressesVNCUrl = false
        if !isRunning {
            if let session = try? vmDir.loadSession() {
                if !session.isVNCEnabled {
                    sessionSuppressesVNCUrl = true
                    // No port to probe: the VM is running only while the PID it
                    // recorded is still the live holder of the run lock. The PID
                    // alone proves nothing — it can be recycled.
                    let live: Bool?
                    if let pid = session.pid {
                        live = runLockProbe.isLiveLockHolder(
                            pid: pid, ofFileAt: vmDir.configPath.path)
                    } else {
                        live = false
                    }
                    if live == true {
                        isRunning = true
                    } else if hasActiveRunLock(vmDir: vmDir) {
                        isRunning = true
                        Logger.info(
                            "VM run lock is held despite unverified VNC-disabled session marker; preserving it",
                            metadata: ["name": vmName])
                    } else if live == false {
                        vmDir.clearSession()
                        Logger.info(
                            "Cleaned up stale VNC-disabled session marker",
                            metadata: ["name": vmName])
                    } else {
                        Logger.info(
                            "Could not verify VNC-disabled session marker; preserving it",
                            metadata: ["name": vmName])
                    }
                } else if let url = session.url,
                          let port = parseVNCPort(from: url),
                          NetworkUtils.isLocalPortInUse(port: port) {
                    // Parse VNC port from URL like "vnc://:password@127.0.0.1:62295"
                    isRunning = true
                    vncUrl = url
                } else if hasActiveRunLock(vmDir: vmDir) {
                    // The exclusive run lock is still held (for example, while
                    // restoring saved state or if the VNC port probe timed out).
                    // Preserve the marker without surfacing its unverified URL.
                    isRunning = true
                    sessionSuppressesVNCUrl = true
                    Logger.info(
                        "VM run lock is held despite unverified VNC session marker; preserving it",
                        metadata: ["name": vmName])
                } else {
                    // Stale session file - VNC port not in use, clean it up
                    vmDir.clearSession()
                    Logger.info("Cleaned up stale session file", metadata: ["name": vmName])
                }
            } else if hasActiveRunLock(vmDir: vmDir) {
                // `sessions.json` is missing or unreadable (for example, removed
                // while another process runs the VM, or before startup writes
                // it). The exclusive lock on `config.json` still proves an
                // active run without spawning `lsof` or contacting the daemon.
                isRunning = true
                sessionSuppressesVNCUrl = true
            }
        }

        if isRunning {
            // Try to get VNC URL from session file (if not already loaded)
            if vncUrl == nil && !sessionSuppressesVNCUrl {
                let session = try? vmDir.loadSession()
                if session?.isVNCEnabled == true {
                    vncUrl = session?.url
                }
            }

            // Try to get IP address from DHCP lease if we have MAC address
            if let config = try? vmDir.loadConfig(),
               let macAddress = config.macAddress {
                ipAddress = VM.ipAddress(
                    forMAC: macAddress, networkMode: runningVM?.activeNetworkMode)

                // Check if SSH is available
                if let ip = ipAddress {
                    sshAvailable = NetworkUtils.isSSHAvailable(ipAddress: ip)
                }
            }
        }

        return vmDir.getDetails(
            locationName: locationName,
            status: isRunning ? "running" : "stopped",
            provisioningOperation: nil,
            vncUrl: vncUrl,
            ipAddress: ipAddress,
            sshAvailable: sshAvailable
        )
    }

    /// Returns true when a VM run holds the exclusive `flock` on `config.json`.
    ///
    /// Both `VM.run` and `MacDiskResizer` take an exclusive lock on
    /// `config.json`, while only an offline resize also holds the sibling
    /// resize guard exclusively (`VM.run` takes it shared) or arms
    /// `resize.lock.json`. Probing is read-only so `list` and `get` never
    /// contend with each other or a starting VM.
    private func hasActiveRunLock(vmDir: VMDirectory) -> Bool {
        guard RunOwner.lockHeld(vmDir.configPath.url) == true else {
            return false
        }
        guard !vmDir.hasResizeMarker(),
              RunOwner.lockHeld(vmDir.resizeGuardPath.url) != true else {
            return false
        }
        // Re-check `config.json` after confirming the resize guard is not held
        // exclusively so a resize that released `config.json` and then its
        // guard between the two checks cannot be misread as a running VM.
        return RunOwner.lockHeld(vmDir.configPath.url) == true
    }


    /// Validates that a VM is not currently being provisioned
    /// - Parameters:
    ///   - vmDir: The VM directory to check
    ///   - name: The VM name (for error message)
    /// - Throws: VMError.stillProvisioning if the VM has a provisioning marker
    private func validateNotProvisioning(_ vmDir: VMDirectory, name: String) throws {
        if vmDir.loadProvisioningMarker() != nil {
            throw VMError.stillProvisioning(name)
        }
    }

    /// Validates that no disk-resize transaction is armed for a VM. Blocks
    /// run/clone/push so an in-progress (or interrupted) resize is never raced.
    private func validateNoPendingResize(_ vmDir: VMDirectory, name: String) throws {
        if vmDir.hasResizeMarker() {
            throw DiskResizeError.resizeInProgress(name)
        }
    }

    /// Classifies resize-guard contention using the transaction marker as the
    /// authoritative signal. A running VM intentionally holds the guard for
    /// its lifetime, so lock contention without a marker is not an interrupted
    /// resize and must not suggest rollback.
    private func resizeGuardContentionError(_ vmDir: VMDirectory, name: String) -> DiskResizeError {
        vmDir.hasResizeMarker() ? .resizeInProgress(name) : .vmRunning(name)
    }

    /// Clones a stopped VM (APFS copy-on-write). The clone gets a new MAC
    /// address and machine identifier, unless `withSavedState` asks for the
    /// source's saved machine state too: a state restores only into the
    /// configuration it was saved from, so such a clone keeps both, and its
    /// first run resumes the saved guest. Two clones of one state share an
    /// address, so a run whose address a running VM already has boots
    /// instead (`runVM`).
    @MainActor
    public func clone(
        name: String, newName: String, sourceLocation: String? = nil, destLocation: String? = nil,
        withSavedState: Bool = false
    ) throws {
        let normalizedName = normalizeVMName(name: name)
        let normalizedNewName = normalizeVMName(name: newName)
        Logger.info(
            "Cloning VM",
            metadata: [
                "source": normalizedName,
                "destination": normalizedNewName,
                "sourceLocation": sourceLocation ?? "default",
                "destLocation": destLocation ?? "default",
            ])

        do {
            // Validate source VM exists
            let actualSourceLocation = try self.validateVMExists(normalizedName, storage: sourceLocation)

            // Check if source VM is still being provisioned
            let sourceVmDir = try home.getVMDirectory(normalizedName, storage: actualSourceLocation)
            guard let resizeGuard = try sourceVmDir.tryAcquireResizeGuard(exclusive: false) else {
                throw resizeGuardContentionError(sourceVmDir, name: normalizedName)
            }
            defer {
                flock(resizeGuard.fileDescriptor, LOCK_UN)
                try? resizeGuard.close()
            }
            try validateNotProvisioning(sourceVmDir, name: normalizedName)
            try validateNoPendingResize(sourceVmDir, name: normalizedName)

            let destinationVmDir = try home.getVMDirectory(normalizedNewName, storage: destLocation)
            guard let destinationGuard = try destinationVmDir.tryAcquireResizeGuard(exclusive: true)
            else {
                throw resizeGuardContentionError(destinationVmDir, name: normalizedNewName)
            }
            defer {
                flock(destinationGuard.fileDescriptor, LOCK_UN)
                try? destinationGuard.close()
            }

            // Check the source is not running: this process runs it, or
            // its session proves another one does. Not by its MAC address:
            // a clone with a saved state shares its source's address, so a
            // stopped clone would look running while its source runs.
            if getVMDetailsLightweight(
                vmDir: sourceVmDir, locationName: actualSourceLocation ?? "home")?.status
                == "running"
            {
                Logger.error("Cannot clone a running VM", metadata: ["source": normalizedName])
                throw VMError.alreadyRunning(normalizedName)
            }

            // Check if destination already exists
            do {
                if destinationVmDir.exists() {
                    Logger.error(
                        "Destination VM already exists",
                        metadata: ["destination": normalizedNewName])
                    throw HomeError.directoryAlreadyExists(path: destinationVmDir.dir.path)
                }
            } catch VMLocationError.locationNotFound {
                // Location not found is okay, we'll create it
            } catch VMError.notFound {
                // VM not found is okay, we'll create it
            }

            // Clone the VM directory (uses APFS clonefile for disk.img)
            if withSavedState && !sourceVmDir.hasSavedState() {
                throw VMError.internalError(
                    "VM '\(normalizedName)' has no saved state to clone (suspend it first)")
            }
            try home.cloneVMDirectory(
                from: normalizedName,
                to: normalizedNewName,
                sourceLocation: sourceLocation,
                destLocation: destLocation,
                includeSavedState: withSavedState
            )
            if withSavedState {
                Logger.info(
                    "VM cloned with its saved state",
                    metadata: ["source": normalizedName, "destination": normalizedNewName])
                return
            }

            let cloned = try VMStorage.identity(of: destinationVmDir)
            do {
                // Update MAC address in the cloned VM to ensure uniqueness
                let clonedVM = try get(name: normalizedNewName, storage: destLocation)
                try clonedVM.setMacAddress(VZMACAddress.randomLocallyAdministered().string)

                // Update MAC Identifier in the cloned VM to ensure uniqueness
                try clonedVM.setMachineIdentifier(
                    DarwinVirtualizationService.generateMachineIdentifier())
            } catch {
                // A clone that kept its source's identity must not stay behind.
                if let cloned { try? VMStorage.remove(destinationVmDir, ifStill: cloned) }
                throw error
            }

            Logger.info(
                "VM cloned successfully",
                metadata: ["source": normalizedName, "destination": normalizedNewName])
        } catch {
            Logger.error("Failed to clone VM", metadata: ["error": error.localizedDescription])
            throw error
        }
    }

    @MainActor
    public func get(name: String, storage: String? = nil) throws -> VM {
        let normalizedName = normalizeVMName(name: name)
        do {
            let vm: VM
            if let storagePath = storage, storagePath.contains("/") || storagePath.contains("\\") {
                // Storage is a direct path
                let vmDir = try home.getVMDirectoryFromPath(normalizedName, storagePath: storagePath)
                guard vmDir.initialized() else {
                    // Throw a specific error if the directory exists but isn't a valid VM
                    if vmDir.exists() {
                        throw VMError.notInitialized(normalizedName)
                    } else {
                        throw VMError.notFound(normalizedName)
                    }
                }
                // Pass the path as the storage context
                vm = try self.loadVM(vmDir: vmDir, storage: storagePath)
            } else {
                // Storage is nil or a named location
                let actualLocation = try self.validateVMExists(
                    normalizedName, storage: storage)

                let vmDir = try home.getVMDirectory(normalizedName, storage: actualLocation)
                // loadVM will re-check initialized, but good practice to keep validateVMExists result.
                vm = try self.loadVM(vmDir: vmDir, storage: actualLocation)
            }
            return vm
        } catch {
            Logger.error(
                "Failed to get VM",
                metadata: [
                    "vmName": normalizedName, "storage": storage ?? "home",
                    "error": error.localizedDescription,
                ])
            // Re-throw the original error to preserve its type
            throw error
        }
    }

    /// Gets VM details using the lightweight path (includes provisioning status)
    /// Use this instead of get().details when you need accurate status including provisioning state
    @MainActor
    public func getDetails(name: String, storage: String? = nil) throws -> VMDetails {
        let normalizedName = normalizeVMName(name: name)
        do {
            let vmDir: VMDirectory
            let locationName: String

            if let storagePath = storage, storagePath.contains("/") || storagePath.contains("\\") {
                // Storage is a direct path
                vmDir = try home.getVMDirectoryFromPath(normalizedName, storagePath: storagePath)
                guard vmDir.initialized() else {
                    if vmDir.exists() {
                        throw VMError.notInitialized(normalizedName)
                    } else {
                        throw VMError.notFound(normalizedName)
                    }
                }
                locationName = storagePath
            } else {
                // Storage is nil or a named location - find the VM
                let actualLocation = try self.validateVMExists(normalizedName, storage: storage)
                vmDir = try home.getVMDirectory(normalizedName, storage: actualLocation)
                locationName = actualLocation ?? "home"
            }

            // Use the lightweight path that includes provisioning status
            guard let details = getVMDetailsLightweight(vmDir: vmDir, locationName: locationName) else {
                throw VMError.notFound(normalizedName)
            }
            return details
        } catch {
            Logger.error(
                "Failed to get VM details",
                metadata: [
                    "vmName": normalizedName, "storage": storage ?? "home",
                    "error": error.localizedDescription,
                ])
            throw error
        }
    }

    /// Whether this process runs the VM and its guest has started.
    @MainActor
    func isGuestRunning(name: String) -> Bool {
        SharedVM.shared.liveVM(name: normalizeVMName(name: name))?.isGuestRunning == true
    }

    @MainActor
    public func create(
        name: String,
        os: String,
        diskSize: UInt64,
        cpuCount: Int,
        memorySize: UInt64,
        display: String,
        ipsw: String?,
        storage: String? = nil,
        unattendedConfig: UnattendedConfig? = nil,
        debug: Bool = false,
        debugDir: String? = nil,
        noDisplay: Bool = true,
        vncPort: Int = 0,
        networkMode: NetworkMode = .nat
    ) async throws {
        Logger.info(
            "Creating VM",
            metadata: [
                "name": name,
                "os": os,
                "location": storage ?? "home",
                "disk_size": "\(diskSize / 1024 / 1024)MB",
                "cpu_count": "\(cpuCount)",
                "memory_size": "\(memorySize / 1024 / 1024)MB",
                "display": display,
                "ipsw": ipsw ?? "none",
                "unattended": unattendedConfig != nil ? "yes" : "no",
                "debug": "\(debug)",
                "noDisplay": "\(noDisplay)",
            ])

        // Validate parameters upfront
        try validateCreateParameters(name: name, os: os, ipsw: ipsw, storage: storage)

        // Create target VM directory early with provisioning marker
        // so VM appears in list immediately with "provisioning" status
        let vmDir = try home.getVMDirectory(name, storage: storage)
        let created = try createVMDirectory(vmDir, name: name)

        do {
            // Create minimal config so VM shows up in list
            let config = try VMConfig(
                os: os,
                cpuCount: cpuCount,
                memorySize: memorySize,
                diskSize: diskSize,
                display: display,
                networkMode: networkMode
            )
            try vmDir.saveConfig(config)

            // Write provisioning marker
            try vmDir.saveProvisioningMarker(ProvisioningMarker(operation: "ipsw_install"))
            Logger.info("Provisioning marker created", metadata: ["name": name])
        } catch {
            // Clean up if we fail to set up provisioning marker
            try? created.remove()
            Logger.error("Failed to create VM", metadata: ["error": error.localizedDescription])
            throw error
        }

        let provisioningStartedAt = Date()
        TelemetryClient.shared.recordProvisioningStarted(
            transport: .cli,
            guestOS: os,
            asynchronous: false
        )

        do {
            // Use createInternal which handles all the actual work
            try await createInternal(
                name: name,
                os: os,
                diskSize: diskSize,
                cpuCount: cpuCount,
                memorySize: memorySize,
                display: display,
                ipsw: ipsw,
                storage: storage,
                unattendedConfig: unattendedConfig,
                debug: debug,
                debugDir: debugDir,
                noDisplay: noDisplay,
                vncPort: vncPort,
                created: created,
                networkMode: networkMode
            )

            // Clear provisioning marker on success
            vmDir.clearProvisioningMarker()
            Logger.info("Provisioning marker cleared", metadata: ["name": name])
            TelemetryClient.shared.recordProvisioningCompleted(
                transport: .cli,
                guestOS: os,
                asynchronous: false,
                success: true,
                errorClass: .none,
                elapsed: Date().timeIntervalSince(provisioningStartedAt)
            )

        } catch {
            // Clean up the pre-created directory on failure. If deletion fails, keep the
            // provisioning marker intact so the leftover VM remains discoverable.
            cleanupFailedCreateVMDirectory(created, context: "creation")
            Logger.error("Failed to create VM", metadata: ["error": error.localizedDescription])
            TelemetryClient.shared.recordProvisioningCompleted(
                transport: .cli,
                guestOS: os,
                asynchronous: false,
                success: false,
                errorClass: .operationError,
                elapsed: Date().timeIntervalSince(provisioningStartedAt)
            )
            throw error
        }
    }

    /// Creates a VM asynchronously, returning immediately while the VM is being provisioned.
    /// The VM will appear with status "provisioning" in `lume ls` until creation completes.
    /// Poll VM status to check progress.
    ///
    /// - Parameters:
    ///   - name: Name for the new VM
    ///   - os: Operating system type ("macos" or "linux")
    ///   - diskSize: Disk size in bytes
    ///   - cpuCount: Number of CPU cores
    ///   - memorySize: Memory size in bytes
    ///   - display: Display resolution string (e.g., "1920x1080")
    ///   - ipsw: Path to IPSW file or "latest" for macOS
    ///   - storage: Optional storage location name or path
    ///   - unattendedConfig: Optional unattended setup configuration
    @MainActor
    public func createAsync(
        name: String,
        os: String,
        diskSize: UInt64,
        cpuCount: Int,
        memorySize: UInt64,
        display: String,
        ipsw: String?,
        storage: String? = nil,
        unattendedConfig: UnattendedConfig? = nil,
        networkMode: NetworkMode = .nat,
        telemetryTransport: TelemetryTransport = .http
    ) throws {
        Logger.info(
            "Starting async VM creation",
            metadata: [
                "name": name,
                "os": os,
                "location": storage ?? "home",
                "unattended": unattendedConfig != nil ? "yes" : "no",
            ])

        // Validate parameters upfront (this checks VM doesn't already exist)
        try validateCreateParameters(name: name, os: os, ipsw: ipsw, storage: storage)

        // Create VM directory and provisioning marker BEFORE spawning background task
        // so VM appears in list immediately with "provisioning" status
        let vmDir = try home.getVMDirectory(name, storage: storage)
        let created = try createVMDirectory(vmDir, name: name)

        do {
            // Create minimal config so VM shows up in list
            let config = try VMConfig(
                os: os,
                cpuCount: cpuCount,
                memorySize: memorySize,
                diskSize: diskSize,
                display: display,
                networkMode: networkMode
            )
            try vmDir.saveConfig(config)

            // Write provisioning marker
            try vmDir.saveProvisioningMarker(ProvisioningMarker(operation: "ipsw_install"))
            Logger.info("Provisioning marker created", metadata: ["name": name])
        } catch {
            // Clean up if we fail to set up provisioning marker
            try? created.remove()
            Logger.error("Failed to create VM", metadata: ["error": error.localizedDescription])
            throw error
        }

        let provisioningStartedAt = Date()
        TelemetryClient.shared.recordProvisioningStarted(
            transport: telemetryTransport,
            guestOS: os,
            asynchronous: true
        )
        Logger.info("Spawning background task for VM creation", metadata: ["name": name])

        // All parameters passed to Task are value types (Sendable)
        // The Task will create its own LumeController instance
        Task.detached { @MainActor @Sendable in
            // Create a new controller for the background task
            let controller = LumeController()

            do {
                // Run the internal create which does all the work
                // (skips validation since we already validated)
                try await controller.createInternal(
                    name: name,
                    os: os,
                    diskSize: diskSize,
                    cpuCount: cpuCount,
                    memorySize: memorySize,
                    display: display,
                    ipsw: ipsw,
                    storage: storage,
                    unattendedConfig: unattendedConfig,
                    created: created,
                    networkMode: networkMode
                )

                // Clear marker on success
                vmDir.clearProvisioningMarker()
                Logger.info("Async VM creation completed successfully", metadata: ["name": name])
                TelemetryClient.shared.recordProvisioningCompleted(
                    transport: telemetryTransport,
                    guestOS: os,
                    asynchronous: true,
                    success: true,
                    errorClass: .none,
                    elapsed: Date().timeIntervalSince(provisioningStartedAt)
                )

            } catch {
                // Clean up the pre-created directory on failure. If deletion fails, keep the
                // provisioning marker intact so the leftover VM remains discoverable.
                controller.cleanupFailedCreateVMDirectory(created, context: "async creation")
                Logger.error("Async VM creation failed",
                            metadata: ["name": name, "error": error.localizedDescription])
                TelemetryClient.shared.recordProvisioningCompleted(
                    transport: telemetryTransport,
                    guestOS: os,
                    asynchronous: true,
                    success: false,
                    errorClass: .operationError,
                    elapsed: Date().timeIntervalSince(provisioningStartedAt)
                )
            }
        }
    }

    /// Creates the directory of a new VM. Of two creations of one name, the
    /// second fails here and leaves the first one's directory alone.
    @MainActor
    private func createVMDirectory(_ vmDir: VMDirectory, name: String) throws -> CreatedVMDirectory {
        do {
            return try CreatedVMDirectory(creating: vmDir)
        } catch HomeError.directoryAlreadyExists {
            throw VMError.alreadyExists(name)
        }
    }

    @MainActor
    private func cleanupFailedCreateVMDirectory(_ created: CreatedVMDirectory, context: String) {
        do {
            try created.remove()
        } catch let cleanupError {
            Logger.error("Failed to clean up VM directory after \(context) failure",
                       metadata: ["error": cleanupError.localizedDescription])
        }
    }

    /// Internal create method that skips validation. The caller removes
    /// `created` when this throws.
    @MainActor
    private func createInternal(
        name: String,
        os: String,
        diskSize: UInt64,
        cpuCount: Int,
        memorySize: UInt64,
        display: String,
        ipsw: String?,
        storage: String? = nil,
        unattendedConfig: UnattendedConfig? = nil,
        debug: Bool = false,
        debugDir: String? = nil,
        noDisplay: Bool = true,
        vncPort: Int = 0,
        created: CreatedVMDirectory,
        networkMode: NetworkMode = .nat
    ) async throws {
        Logger.info(
            "Creating VM (internal)",
            metadata: [
                "name": name,
                "os": os,
                "location": storage ?? "home",
            ])

        let vm = try await createTempVMConfig(
            os: os,
            cpuCount: cpuCount,
            memorySize: memorySize,
            diskSize: diskSize,
            display: display,
            networkMode: networkMode
        )

        // Track the temp directory for cleanup on failure
        let tempVMDir = vm.vmDirContext.dir

        do {
            try await vm.setup(
                ipswPath: ipsw ?? "none",
                cpuCount: cpuCount,
                memorySize: memorySize,
                diskSize: diskSize,
                display: display
            )

            // Replaces the pre-created directory (just the config and the marker)
            try vm.finalize(to: created)
        } catch {
            // Clean up the temporary VM directory on setup/finalize failure
            Logger.info("Cleaning up temporary VM directory after failed creation",
                       metadata: ["path": tempVMDir.dir.path])
            do {
                try tempVMDir.delete()
            } catch let cleanupError {
                Logger.error("Failed to clean up temporary VM directory",
                           metadata: ["error": cleanupError.localizedDescription])
            }
            throw error
        }

        Logger.info("VM created successfully", metadata: ["name": name])

        // Run unattended setup if config is provided
        if let config = unattendedConfig, os.lowercased() == "macos" {
            // Note: We don't write a provisioning marker for unattended setup.
            // The finalized VM is patched offline, then booted briefly for SSH verification.

            // Wait for the installation VZVirtualMachine to fully release auxiliary storage locks.
            Logger.info("Waiting for installation resources to be released before unattended setup")
            try await Task.sleep(nanoseconds: 3_000_000_000)  // 3 seconds
            Logger.info("Starting offline unattended setup", metadata: ["name": name])

            // Load the finalized VM
            let finalVM = try get(name: name, storage: storage)

            // Run the unattended installer
            let installer = UnattendedInstaller()
            try await installer.install(
                vm: finalVM,
                config: config,
                vncPort: vncPort,
                noDisplay: noDisplay,
                debug: debug,
                debugDir: debugDir
            )

            Logger.info("Offline unattended setup completed", metadata: ["name": name])
        }
    }


    /// Run offline unattended setup on an existing macOS VM
    @MainActor
    public func setup(
        name: String,
        config: UnattendedConfig,
        storage: String? = nil,
        vncPort: Int = 0,
        noDisplay: Bool = false,
        debug: Bool = false,
        debugDir: String? = nil
    ) async throws {
        let normalizedName = normalizeVMName(name: name)
        Logger.info(
            "Running unattended setup",
            metadata: [
                "name": normalizedName,
                "storage": storage ?? "home",
                "config_boot_wait": "\(config.bootWait)s",
                "config_boot_commands": "\(config.bootCommands.count)",
                "debug": "\(debug)",
                "debugDir": debugDir ?? "default"
            ])

        do {
            // Get the VM
            let vm = try get(name: normalizedName, storage: storage)

            // Check if it's a macOS VM
            guard vm.config.os.lowercased() == "macos" else {
                throw VMError.unsupportedOS("Unattended setup is only supported for macOS VMs, got: \(vm.config.os)")
            }

            // Run the unattended installer
            let installer = UnattendedInstaller()
            try await installer.install(vm: vm, config: config, vncPort: vncPort, noDisplay: noDisplay, debug: debug, debugDir: debugDir)

            Logger.info("Unattended setup completed", metadata: ["name": normalizedName])
        } catch {
            Logger.error("Failed to run unattended setup", metadata: ["error": error.localizedDescription])
            throw error
        }
    }

    @MainActor
    public func delete(name: String, storage: String? = nil) async throws {
        let normalizedName = normalizeVMName(name: name)
        Logger.info(
            "Deleting VM",
            metadata: [
                "name": normalizedName,
                "location": storage ?? "home",
            ])

        do {
            let vmDir: VMDirectory
            
            // Check if storage is a direct path
            if let storagePath = storage, storagePath.contains("/") || storagePath.contains("\\") {
                // Storage is a direct path
                vmDir = try home.getVMDirectoryFromPath(normalizedName, storagePath: storagePath)
                guard vmDir.initialized() else {
                    // Throw a specific error if the directory exists but isn't a valid VM
                    if vmDir.exists() {
                        throw VMError.notInitialized(normalizedName)
                    } else {
                        throw VMError.notFound(normalizedName)
                    }
                }
            } else {
                // Storage is nil or a named location
                let actualLocation = try self.validateVMExists(normalizedName, storage: storage)
                vmDir = try home.getVMDirectory(normalizedName, storage: actualLocation)
            }

            // Stop VM if it's running
            if SharedVM.shared.liveVM(name: normalizedName) != nil {
                try await stopVM(name: normalizedName)
            }

            guard let resizeGuard = try vmDir.tryAcquireResizeGuard(exclusive: true) else {
                throw resizeGuardContentionError(vmDir, name: normalizedName)
            }
            defer {
                flock(resizeGuard.fileDescriptor, LOCK_UN)
                try? resizeGuard.close()
            }
            try validateNoPendingResize(vmDir, name: normalizedName)
            // Also guard against deleting a VM whose `config.json` run lock is
            // held without the resize guard (for example, if the guard file was
            // removed or an older Lume process owns the VM). We already hold the
            // resize guard exclusively, so no offline resize can own `config.json`.
            if RunOwner.lockHeld(vmDir.configPath.url) == true {
                throw DiskResizeError.vmRunning(normalizedName)
            }

            try vmDir.delete()
            // The guard lives next to the VM directory; unlink it while
            // still holding the exclusive lock so a deleted VM leaves no
            // empty `.<name>.resize.guard` behind.
            vmDir.removeResizeGuard()
            
            Logger.info("VM deleted successfully", metadata: ["name": normalizedName])
            
        } catch {
            Logger.error("Failed to delete VM", metadata: ["error": error.localizedDescription])
            throw error
        }
    }

    // MARK: - VM Operations

    /// Resolve a `--machine-identifier` value to the raw identifier bytes.
    /// `random`/`new` generates a fresh one; anything else is taken as the
    /// base64 representation of an existing identifier (as emitted by
    /// `lume get --format json`), so a caller can pin several VMs to one
    /// machine identity. Pure, so the parsing is unit-testable.
    nonisolated static func parseMachineIdentifier(_ value: String) throws -> Data {
        let trimmed = value.trimmingCharacters(in: .whitespaces)
        if trimmed.lowercased() == "random" || trimmed.lowercased() == "new" {
            return VZMacMachineIdentifier().dataRepresentation
        }
        guard let data = Data(base64Encoded: trimmed), !data.isEmpty else {
            throw ValidationError(
                "Invalid --machine-identifier '\(value)'. Expected 'random' or a base64 machine identifier (see `lume get <vm> --format json`)."
            )
        }
        // Reject bytes Virtualization.framework won't accept, so a bad value
        // fails here rather than at the next boot.
        guard VZMacMachineIdentifier(dataRepresentation: data) != nil else {
            throw ValidationError(
                "Invalid --machine-identifier '\(value)': not a valid machine identifier."
            )
        }
        return data
    }

    /// Resolve a `--mac-address` value. `random` generates a fresh
    /// locally-administered address; anything else must be a valid MAC. Pure.
    nonisolated static func parseMacAddress(_ value: String) throws -> String {
        let trimmed = value.trimmingCharacters(in: .whitespaces)
        if trimmed.lowercased() == "random" || trimmed.lowercased() == "new" {
            return VZMACAddress.randomLocallyAdministered().string
        }
        guard VZMACAddress(string: trimmed) != nil else {
            throw ValidationError(
                "Invalid --mac-address '\(value)'. Expected 'random' or an address like aa:bb:cc:dd:ee:ff."
            )
        }
        return trimmed
    }

    @MainActor
    public func updateSettings(
        name: String,
        cpu: Int? = nil,
        memory: UInt64? = nil,
        diskSize: UInt64? = nil,
        display: String? = nil,
        machineIdentifier: String? = nil,
        macAddress: String? = nil,
        storage: String? = nil,
        noBackup: Bool = false,
        keepBackup: Bool = false,
        dryRun: Bool = false
    ) throws {
        if noBackup && keepBackup {
            throw ValidationError("--no-backup and --keep-backup cannot be used together")
        }
        if diskSize == nil && (noBackup || keepBackup || dryRun) {
            throw ValidationError("Disk-resize options require diskSize")
        }
        let normalizedName = normalizeVMName(name: name)
        Logger.info(
            "Updating VM settings",
            metadata: [
                "name": normalizedName,
                "location": storage ?? "home",
                "cpu": cpu.map { "\($0)" } ?? "unchanged",
                "memory": memory.map { "\($0 / 1024 / 1024)MB" } ?? "unchanged",
                "disk_size": diskSize.map { "\($0 / 1024 / 1024)MB" } ?? "unchanged",
                "display": display ?? "unchanged",
                "machine_identifier": machineIdentifier ?? "unchanged",
                "mac_address": macAddress ?? "unchanged",
            ])
        do {
            // Find the actual location of the VM
            let actualLocation = try self.validateVMExists(
                normalizedName, storage: storage)

            let vm = try get(name: normalizedName, storage: actualLocation)

            // Apply settings in order
            if let cpu = cpu {
                try vm.setCpuCount(cpu)
            }
            if let memory = memory {
                try vm.setMemorySize(memory)
            }
            if let diskSize = diskSize {
                try vm.resizeDiskSafely(
                    to: diskSize,
                    options: DiskResizeOptions(
                        backup: !noBackup, keepBackup: keepBackup, dryRun: dryRun))
            }
            if let display = display {
                try vm.setDisplay(display)
            }
            if let machineIdentifier = machineIdentifier {
                try vm.setMachineIdentifier(Self.parseMachineIdentifier(machineIdentifier))
            }
            if let macAddress = macAddress {
                try vm.setMacAddress(Self.parseMacAddress(macAddress))
            }

            Logger.info("VM settings updated successfully", metadata: ["name": normalizedName])
        } catch {
            Logger.error(
                "Failed to update VM settings", metadata: ["error": error.localizedDescription])
            throw error
        }
    }

    @MainActor
    public func stopVM(
        name: String,
        storage: String? = nil,
        force: Bool = false,
        timeout: TimeInterval = VM.defaultStopTimeout
    ) async throws {
        let normalizedName = normalizeVMName(name: name)
        Logger.info(
            "Stopping VM", metadata: ["name": normalizedName, "force": "\(force)"])

        do {
            // Find the actual location of the VM
            let actualLocation = try self.validateVMExists(
                normalizedName, storage: storage)

            // Check if VM is still being provisioned
            let vmDir = try home.getVMDirectory(normalizedName, storage: actualLocation)
            try validateNotProvisioning(vmDir, name: normalizedName)

            // Try to get VM from cache first
            let vm: VM
            if let cachedVM = SharedVM.shared.liveVM(name: normalizedName) {
                vm = cachedVM
            } else {
                vm = try get(name: normalizedName, storage: actualLocation)
            }

            try await vm.stop(force: force, timeout: timeout)
            // Remove VM from cache after stopping
            SharedVM.shared.removeVM(name: normalizedName)
            Logger.info("VM stopped successfully", metadata: ["name": normalizedName])
        } catch {
            // Clean up cache even if stop fails
            SharedVM.shared.removeVM(name: normalizedName)
            Logger.error("Failed to stop VM", metadata: ["error": error.localizedDescription])
            throw error
        }
    }

    /// Renames VM `name` to `newName`, running or not. A running VM must be
    /// one this process runs (the guest keeps running; only its directory
    /// moves); one another process runs (a detached `lume run`) is refused.
    @MainActor
    public func renameVM(name: String, newName: String, storage: String? = nil) throws {
        let from = normalizeVMName(name: name)
        let to = normalizeVMName(name: newName)
        guard !to.hasPrefix("."), (try? VMStorage.validateName(to)) != nil else {
            throw ValidationError("Invalid VM name: \(newName)")
        }
        let location = try validateVMExists(from, storage: storage)
        let source = try home.getVMDirectory(from, storage: location)
        try validateNotProvisioning(source, name: from)
        let destination = try home.getVMDirectory(to, storage: location)
        if destination.exists() {
            throw HomeError.directoryAlreadyExists(path: destination.dir.path)
        }
        let hosted = SharedVM.shared.getVM(name: from)
        if hosted == nil,
            getVMDetailsLightweight(vmDir: source, locationName: location ?? "home")?.status
                == "running"
        {
            throw VMError.internalError(
                "VM '\(from)' runs in another process; stop it before renaming it")
        }
        try VMStorage.install(source.dir.url, at: destination)
        if let vm = hosted {
            vm.relocate(to: destination)
            SharedVM.shared.removeVM(name: from)
            SharedVM.shared.setVM(name: to, vm: vm)
        }
        Logger.info("VM renamed", metadata: ["from": from, "to": to])
    }

    /// Saves the state of VM `name`, which this process runs, and stops it:
    /// its next run resumes where it was (`VM.suspend`).
    @MainActor
    public func suspendVM(name: String) async throws {
        let normalizedName = normalizeVMName(name: name)
        guard let vm = SharedVM.shared.getVM(name: normalizedName) else {
            throw VMError.notRunning(normalizedName)
        }
        try await vm.suspend()
        SharedVM.shared.removeVM(name: normalizedName)
    }

    @MainActor
    public func runVM(
        name: String,
        noDisplay: Bool = false,
        displayMode: DisplayMode? = nil,
        sharedDirectories: [SharedDirectory] = [],
        mount: Path? = nil,
        registry: String = "ghcr.io",
        organization: String = "trycua",
        vncPort: Int = 0,
        vncPassword: String? = nil,
        vncListen: VNCListen = .loopback,
        recoveryMode: Bool = false,
        storage: String? = nil,
        diskPath: Path? = nil,
        nvramPath: Path? = nil,
        usbMassStoragePaths: [Path]? = nil,
        additionalDiskPaths: [Path]? = nil,
        networkMode: NetworkMode? = nil,
        clipboard: Bool = false,
        vncPolicy: VNCPolicy = .enabled,
        forwards: [UInt16] = [],
        hostDevices: HostDeviceOptions = .all,
        guestTimePort: UInt32? = nil,
        vsockUnixForwards: [VsockUnixForward] = [],
        telemetryTransport: TelemetryTransport = .cli
    ) async throws {
        let normalizedName = normalizeVMName(name: name)
        let effectiveDisplayMode = displayMode ?? (noDisplay ? .none : .vnc)
        if let option = VNCPolicy.conflictingOption(
            policy: vncPolicy,
            displayMode: effectiveDisplayMode,
            vncPort: vncPort,
            vncPassword: vncPassword,
            vncListen: vncListen
        ) {
            throw VMError.vncDisabledConflict(option)
        }
        try hostDevices.validate(clipboardSync: clipboard)
        Logger.info(
            "Running VM",
            metadata: [
                "name": normalizedName,
                "display_mode": effectiveDisplayMode.rawValue,
                "vnc_policy": vncPolicy.rawValue,
                "shared_directories":
                    "\(sharedDirectories.map( { $0.string } ).joined(separator: ", "))",
                "mount": mount?.path ?? "none",
                "vnc_port": "\(vncPort)",
                "recovery_mode": "\(recoveryMode)",
                "storage_param": storage ?? "home", // Log the original param
                "disk_path_override": diskPath?.path ?? "none",
                "nvram_path_override": nvramPath?.path ?? "none",
                "usb_storage_devices": "\(usbMassStoragePaths?.count ?? 0)",
                "additional_disks": "\(additionalDiskPaths?.count ?? 0)",
                "network_override": networkMode?.description ?? "vm-config",
                "audio_device": hostDevices.audio.rawValue,
                "clipboard_device": "\(hostDevices.clipboard)",
            ])

        do {
            // Check if name is an image ref to auto-pull
            let components = normalizedName.split(separator: ":")
            if components.count == 2 { // Check if it looks like image:tag
                // Attempt to validate if VM exists first, suppressing the error
                // This avoids pulling if the VM already exists, even if name looks like an image ref
                let vmExists = (try? self.validateVMExists(normalizedName, storage: storage)) != nil
                if !vmExists {
                    Logger.info(
                        "VM not found, attempting to pull image based on name",
                        metadata: ["imageRef": normalizedName])
                    // Use the potentially new VM name derived from the image ref
                    let potentialVMName = String(components[0])
                    try await pullImage(
                        image: normalizedName, // Full image ref
                        name: potentialVMName, // Name derived from image
                        registry: registry,
                        organization: organization,
                        storage: storage
                    )
                    // Important: After pull, the effective name might have changed
                    // We proceed assuming the user wants to run the VM derived from image name
                    // normalizedName = potentialVMName // Re-assign normalizedName if pull logic creates it
                    // Note: Current pullImage doesn't return the final VM name, 
                    // so we assume it matches the name derived from the image.
                    // This might need refinement if pullImage behaviour changes.
                }
            }

            // Determine effective storage path or name AND get the VMDirectory
            let effectiveStorage: String?
            let vmDir: VMDirectory

            // When disk/nvram path overrides are provided, the VM directory only needs
            // config.json (not the full disk.img + nvram.bin). This lets external tools
            // like lumelet store disk images in their own cache and point lume at them.
            let hasPathOverrides = diskPath != nil || nvramPath != nil

            if let storagePath = storage, storagePath.contains("/") || storagePath.contains("\\") {
                // Storage is a direct path
                vmDir = try home.getVMDirectoryFromPath(normalizedName, storagePath: storagePath)
                if hasPathOverrides {
                    // With path overrides, only config.json is required
                    guard vmDir.configPath.exists() else {
                        throw VMError.notFound(normalizedName)
                    }
                } else {
                    guard vmDir.initialized() else {
                        if vmDir.exists() {
                            throw VMError.notInitialized(normalizedName)
                        } else {
                            throw VMError.notFound(normalizedName)
                        }
                    }
                }
                effectiveStorage = storagePath // Use the path string
                Logger.info("Using direct storage path", metadata: ["path": storagePath])
            } else {
                // Storage is nil or a named location - validate and get the actual name
                if hasPathOverrides {
                    // With overrides, try to find the VM but relax initialized check
                    let actualLocationName = try? validateVMExists(normalizedName, storage: storage)
                    vmDir = try home.getVMDirectory(normalizedName, storage: actualLocationName)
                    effectiveStorage = actualLocationName
                } else {
                    let actualLocationName = try validateVMExists(normalizedName, storage: storage)
                    vmDir = try home.getVMDirectory(normalizedName, storage: actualLocationName) // Get VMDir for named location
                    effectiveStorage = actualLocationName // Use the named location string
                }
                Logger.info(
                    "Using named storage location",
                    metadata: [
                        "requested": storage ?? "home",
                        "actual": effectiveStorage ?? "default",
                    ])
            }

            // Check if VM is still being provisioned
            try validateNotProvisioning(vmDir, name: normalizedName)
            try validateNoPendingResize(vmDir, name: normalizedName)

            // Validate parameters using the located VMDirectory
            try validateRunParameters(
                vmDir: vmDir, // Pass vmDir
                primaryDiskPath: diskPath ?? vmDir.diskPath,
                sharedDirectories: sharedDirectories,
                mount: mount,
                usbMassStoragePaths: usbMassStoragePaths,
                additionalDiskPaths: additionalDiskPaths
            )

            // The mount and USB images attach read-only; these disks grow on the host.
            let writableDisks = [diskPath ?? vmDir.diskPath] + (additionalDiskPaths ?? [])
            if let shortfall = HostDiskSpace.shortfall(
                writableDisks: writableDisks, probe: hostVolumeSpaceProbe)
            {
                throw VMError.insufficientHostSpace(
                    name: normalizedName,
                    volume: shortfall.volume,
                    required: shortfall.requiredBytes,
                    available: shortfall.availableBytes)
            }

            // Load the VM directly using the located VMDirectory and storage context
            let vm = try self.loadVM(vmDir: vmDir, storage: effectiveStorage, diskPath: diskPath, nvramPath: nvramPath)
            vm.telemetryTransport = telemetryTransport

            // A saved state restores with the MAC address it was saved with:
            // when a running VM already has it (another clone of the same
            // state, or the VM a checkpoint was taken from), boot this one as
            // a new machine instead of putting two guests on one address.
            if vmDir.hasSavedState(), let mac = vm.config.macAddress,
                let other = SharedVM.shared.runningName(withMAC: mac, except: normalizedName)
            {
                Logger.info(
                    "The saved state's MAC address is in use; booting with a new identity",
                    metadata: ["name": normalizedName, "running": other])
                try vm.dropSavedStateForNewIdentity()
            }
            SharedVM.shared.setVM(name: normalizedName, vm: vm)
            try await vm.run(
                displayMode: effectiveDisplayMode,
                sharedDirectories: sharedDirectories,
                mount: mount,
                vncPort: vncPort,
                vncPassword: vncPassword,
                vncListen: vncListen,
                recoveryMode: recoveryMode,
                usbMassStoragePaths: usbMassStoragePaths,
                additionalDiskPaths: additionalDiskPaths,
                networkMode: networkMode,
                clipboard: clipboard,
                vncPolicy: vncPolicy,
                forwards: forwards,
                hostDevices: hostDevices,
                guestTimePort: guestTimePort,
                vsockUnixForwards: vsockUnixForwards)
            // `run` returns once the guest has stopped, including when it shut
            // itself down, so the VM no longer runs in this process.
            SharedVM.shared.removeVM(name: normalizedName, ifSame: vm)
            Logger.info("VM run ended", metadata: ["name": normalizedName])
        } catch {
            SharedVM.shared.removeVM(name: normalizedName)
            Logger.error("Failed to run VM", metadata: ["error": error.localizedDescription])
            throw error
        }
    }

    // MARK: - Image Management

    @MainActor
    public func getLatestIPSWURL() async throws -> URL {
        Logger.info("Fetching latest supported IPSW URL")

        do {
            let imageLoader = DarwinImageLoader()
            let url = try await imageLoader.fetchLatestSupportedURL()
            Logger.info("Found latest IPSW URL", metadata: ["url": url.absoluteString])
            return url
        } catch {
            Logger.error(
                "Failed to fetch IPSW URL", metadata: ["error": error.localizedDescription])
            throw error
        }
    }

    @MainActor
    public func pullImage(
        image: String,
        name: String?,
        registry: String,
        organization: String,
        storage: String? = nil,
        username: String? = nil,
        password: String? = nil,
        force: Bool = false,
        progressHandler: PullProgressHandler? = nil
    ) async throws {
        do {
            // Split the image to get name and tag
            let components = image.split(separator: ":")
            guard components.count == 2 else {
                throw ValidationError("Invalid image format. Expected format: name:tag")
            }

            let imageName = String(components[0])
            let tag = String(components[1])

            // Set default VM name if not provided
            let vmName =
                name ?? "\(imageName.replacingOccurrences(of: "/", with: "_"))_\(tag)"

            Logger.info("Pulling \(image)")
            Logger.debug(
                "Pulling image",
                metadata: [
                    "image": image,
                    "name": vmName,
                    "registry": registry,
                    "organization": organization,
                    "location": storage ?? "home",
                ])

            try self.validatePullParameters(
                image: image,
                name: vmName,
                registry: registry,
                organization: organization,
                storage: storage,
                force: force
            )

            let targetDir = try pullTargetDirectory(name: vmName, storage: storage)
            try await Self.removingNewVMDirectoryOnCancel(targetDir) { pulled in
                let imageRegistry = try RegistryFactory.createRegistry(
                    registry: registry, organization: organization,
                    username: username, password: password)
                let pulledDir = try await imageRegistry.pull(
                    image: image,
                    name: vmName,
                    locationName: storage,
                    force: force,
                    progressHandler: progressHandler)
                try pulled(pulledDir)

                Logger.debug(
                    "Setting new VM mac address",
                    metadata: [
                        "vm_name": vmName,
                        "location": storage ?? "home",
                    ])

                // Update MAC address in the cloned VM to ensure uniqueness
                let vm = try self.get(name: vmName, storage: storage)
                try vm.setMacAddress(VZMACAddress.randomLocallyAdministered().string)
            }

            Logger.info("Pulled \(image) as VM \(vmName)")
            Logger.debug(
                "Image pulled successfully",
                metadata: [
                    "image": image,
                    "name": vmName,
                    "registry": registry,
                    "organization": organization,
                    "location": storage ?? "home",
                ])
        } catch {
            Logger.error("Failed to pull image", metadata: ["error": error.localizedDescription])
            throw error
        }
    }

    @MainActor
    public func pushImage(
        name: String,
        imageName: String,
        tags: [String],
        registry: String,
        organization: String,
        storage: String? = nil,
        chunkSizeMb: Int = 512,
        verbose: Bool = false,
        dryRun: Bool = false,
        reassemble: Bool = false,
        singleLayer: Bool = false,
        legacy: Bool = false
    ) async throws {
        do {
            Logger.debug(
                "Pushing VM to registry",
                metadata: [
                    "name": name,
                    "imageName": imageName,
                    "tags": "\(tags.joined(separator: ", "))",
                    "registry": registry,
                    "organization": organization,
                    "location": storage ?? "home",
                    "chunk_size": "\(chunkSizeMb)MB",
                    "dry_run": "\(dryRun)",
                    "reassemble": "\(reassemble)",
                ])

            try validatePushParameters(
                name: name,
                imageName: imageName,
                tags: tags,
                registry: registry,
                organization: organization
            )

            // Find the actual location of the VM
            let actualLocation = try self.validateVMExists(name, storage: storage)

            // Get the VM directory
            let vmDir = try home.getVMDirectory(name, storage: actualLocation)
            guard let resizeGuard = try vmDir.tryAcquireResizeGuard(exclusive: false) else {
                throw resizeGuardContentionError(vmDir, name: name)
            }
            defer {
                flock(resizeGuard.fileDescriptor, LOCK_UN)
                try? resizeGuard.close()
            }
            try validateNoPendingResize(vmDir, name: name)

            // Use configured registry to push the VM
            let imageRegistry = try RegistryFactory.createRegistry(
                registry: registry, organization: organization)

            try await imageRegistry.push(
                vmDirPath: vmDir.dir.path,
                imageName: imageName,
                tags: tags,
                chunkSizeMb: chunkSizeMb,
                verbose: verbose,
                dryRun: dryRun,
                reassemble: reassemble,
                singleLayer: singleLayer,
                legacy: legacy
            )

            Logger.info(
                "VM pushed successfully",
                metadata: [
                    "name": name,
                    "imageName": imageName,
                    "tags": "\(tags.joined(separator: ", "))",
                    "registry": registry,
                    "organization": organization,
                ])
        } catch {
            Logger.error("Failed to push VM", metadata: ["error": error.localizedDescription])
            throw error
        }
    }

    @MainActor
    public func pruneImages() async throws {
        Logger.info("Pruning cached images")

        do {
            // Use configured cache directory
            let cacheDir = (SettingsManager.shared.getCacheDirectory() as NSString)
                .expandingTildeInPath
            let ghcrDir = URL(fileURLWithPath: cacheDir).appendingPathComponent("ghcr")

            if FileManager.default.fileExists(atPath: ghcrDir.path) {
                let kept = try pruneImageCache(at: ghcrDir)
                if kept > 0 {
                    Logger.info("Kept \(kept) cached image(s) that a pull is using")
                }
                Logger.info("Successfully removed cached images")
            } else {
                Logger.info("No cached images found")
            }
        } catch {
            Logger.error("Failed to prune images", metadata: ["error": error.localizedDescription])
            throw error
        }
    }

    public struct ImageInfo: Codable {
        public let repository: String
        public let imageId: String  // This will be the shortened manifest ID
    }

    public struct ImageList: Codable {
        public let local: [ImageInfo]
        public let remote: [String]  // Keep this for future remote registry support
    }

    @MainActor
    public func getImages(organization: String = "trycua") async throws -> ImageList {
        Logger.info("Listing local images", metadata: ["organization": organization])

        let imageRegistry = try RegistryFactory.createRegistry(organization: organization)
        let cachedImages = try await imageRegistry.getImages()

        let imageInfos = cachedImages.map { image in
            ImageInfo(
                repository: image.repository,
                imageId: String(image.manifestId.prefix(12))
            )
        }

        ImagesPrinter.print(images: imageInfos.map { "\($0.repository):\($0.imageId)" })
        return ImageList(local: imageInfos, remote: [])
    }

    // MARK: - Settings Management

    public func getSettings() -> LumeSettings {
        return SettingsManager.shared.getSettings()
    }

    public func setHomeDirectory(_ path: String) throws {
        // Try to set the home directory in settings
        try SettingsManager.shared.setHomeDirectory(path: path)

        // Force recreate home instance to use the new path
        try home.validateHomeDirectory()

        Logger.info("Home directory updated", metadata: ["path": path])
    }

    // MARK: - VM Location Management

    public func addLocation(name: String, path: String) throws {
        Logger.info("Adding VM location", metadata: ["name": name, "path": path])

        try home.addLocation(name: name, path: path)

        Logger.info("VM location added successfully", metadata: ["name": name])
    }

    public func removeLocation(name: String) throws {
        Logger.info("Removing VM location", metadata: ["name": name])

        try home.removeLocation(name: name)

        Logger.info("VM location removed successfully", metadata: ["name": name])
    }

    public func setDefaultLocation(name: String) throws {
        Logger.info("Setting default VM location", metadata: ["name": name])

        try home.setDefaultLocation(name: name)

        Logger.info("Default VM location set successfully", metadata: ["name": name])
    }

    public func getLocations() -> [VMLocation] {
        return home.getLocations()
    }

    // MARK: - Cache Directory Management

    public func setCacheDirectory(path: String) throws {
        Logger.info("Setting cache directory", metadata: ["path": path])

        try SettingsManager.shared.setCacheDirectory(path: path)

        Logger.info("Cache directory updated", metadata: ["path": path])
    }

    public func getCacheDirectory() -> String {
        return SettingsManager.shared.getCacheDirectory()
    }

    public func isCachingEnabled() -> Bool {
        return SettingsManager.shared.isCachingEnabled()
    }

    public func setCachingEnabled(_ enabled: Bool) throws {
        Logger.info("Setting caching enabled", metadata: ["enabled": "\(enabled)"])

        try SettingsManager.shared.setCachingEnabled(enabled)

        Logger.info("Caching setting updated", metadata: ["enabled": "\(enabled)"])
    }

    // MARK: - Telemetry Management

    public func isTelemetryEnabled() -> Bool {
        return SettingsManager.shared.isTelemetryEnabled()
    }

    public func setTelemetryEnabled(_ enabled: Bool) throws {
        Logger.info("Setting telemetry enabled", metadata: ["enabled": "\(enabled)"])

        try SettingsManager.shared.setTelemetryEnabled(enabled)

        Logger.info("Telemetry setting updated", metadata: ["enabled": "\(enabled)"])
    }

    // MARK: - Private Helper Methods

    /// Normalizes a VM name by replacing colons with underscores
    private func normalizeVMName(name: String) -> String {
        let components = name.split(separator: ":")
        return components.count == 2 ? "\(components[0])_\(components[1])" : name
    }

    @MainActor
    private func createTempVMConfig(
        os: String,
        cpuCount: Int,
        memorySize: UInt64,
        diskSize: UInt64,
        display: String,
        networkMode: NetworkMode = .nat
    ) async throws -> VM {
        let config = try VMConfig(
            os: os,
            cpuCount: cpuCount,
            memorySize: memorySize,
            diskSize: diskSize,
            macAddress: VZMACAddress.randomLocallyAdministered().string,
            display: display,
            networkMode: networkMode
        )

        let vmDirContext = VMDirContext(
            dir: try home.createTempVMDirectory(),
            config: config,
            home: home,
            storage: nil
        )

        let imageLoader = os.lowercased() == "macos" ? imageLoaderFactory.createImageLoader() : nil
        return try vmFactory.createVM(vmDirContext: vmDirContext, imageLoader: imageLoader)
    }

    @MainActor
    private func loadVM(vmDir: VMDirectory, storage: String?, diskPath: Path? = nil, nvramPath: Path? = nil) throws -> VM {
        // With path overrides, only config.json is required (not full initialized check)
        let hasPathOverrides = diskPath != nil || nvramPath != nil
        if !hasPathOverrides {
            guard vmDir.initialized() else {
                throw VMError.notInitialized(vmDir.name)
            }
        }

        let config: VMConfig = try vmDir.loadConfig()
        var vmDirContext = VMDirContext(
            dir: vmDir, config: config, home: home, storage: storage
        )
        vmDirContext.diskPathOverride = diskPath
        vmDirContext.nvramPathOverride = nvramPath

        let imageLoader =
            config.os.lowercased() == "macos" ? imageLoaderFactory.createImageLoader() : nil
        return try vmFactory.createVM(vmDirContext: vmDirContext, imageLoader: imageLoader)
    }

    // MARK: - Validation Methods

    private func validateCreateParameters(
        name: String, os: String, ipsw: String?, storage: String?
    ) throws {
        if os.lowercased() == "macos" {
            guard let ipsw = ipsw else {
                throw ValidationError("IPSW path required for macOS VM")
            }
            if ipsw != "latest" && !FileManager.default.fileExists(atPath: ipsw) {
                throw ValidationError("IPSW file not found")
            }
        } else if os.lowercased() == "linux" {
            if ipsw != nil {
                throw ValidationError("IPSW path not supported for Linux VM")
            }
        } else {
            throw ValidationError("Unsupported OS type: \(os)")
        }

        let vmDir: VMDirectory = try home.getVMDirectory(name, storage: storage)
        if vmDir.exists() {
            throw VMError.alreadyExists(name)
        }
    }

    private func validateSharedDirectories(_ directories: [SharedDirectory]) throws {
        for dir in directories {
            var isDirectory: ObjCBool = false
            guard FileManager.default.fileExists(atPath: dir.hostPath, isDirectory: &isDirectory),
                isDirectory.boolValue
            else {
                throw ValidationError(
                    "Host path does not exist or is not a directory: \(dir.hostPath)")
            }
        }
    }

    public func validateVMExists(_ name: String, storage: String? = nil) throws -> String? {
        // If location is specified, only check that location
        if let storage = storage {
            // Check if storage is a path by looking for directory separator
            if storage.contains("/") || storage.contains("\\") {
                // Treat as direct path
                let vmDir = try home.getVMDirectoryFromPath(name, storagePath: storage)
                guard vmDir.initialized() else {
                    throw VMError.notFound(name)
                }
                return storage  // Return the path as the location identifier
            } else {
                // Treat as named storage
                let vmDir = try home.getVMDirectory(name, storage: storage)
                guard vmDir.initialized() else {
                    throw VMError.notFound(name)
                }
                return storage
            }
        }

        // If no location specified, try to find the VM in any location
        let allVMs = try home.getAllVMDirectories()
        if let foundVM = allVMs.first(where: { $0.directory.name == name }) {
            // VM found, return its location
            return foundVM.locationName
        }

        // A name that cannot be a VM, or a symbolic link in its place, says so.
        _ = try home.getVMDirectory(name)

        // VM not found in any location
        throw VMError.notFound(name)
    }

    private func validateRunParameters(
        vmDir: VMDirectory, // Changed signature: accept VMDirectory
        primaryDiskPath: Path,
        sharedDirectories: [SharedDirectory]?,
        mount: Path?,
        usbMassStoragePaths: [Path]? = nil,
        additionalDiskPaths: [Path]? = nil
    ) throws {
        // VM existence is confirmed by having vmDir, no need for validateVMExists
        if let dirs = sharedDirectories {
            try self.validateSharedDirectories(dirs)
        }

        // Validate additional disk paths
        if let extraDisks = additionalDiskPaths {
            let canonicalPrimaryDiskPath =
                primaryDiskPath.url.resolvingSymlinksInPath().standardizedFileURL.path(
                    percentEncoded: false)
            var canonicalAdditionalDiskPaths = Swift.Set<String>()

            for path in extraDisks {
                if !FileManager.default.fileExists(atPath: path.path) {
                    throw ValidationError("Additional disk image not found: \(path.path)")
                }

                let canonicalPath =
                    path.url.resolvingSymlinksInPath().standardizedFileURL.path(
                        percentEncoded: false)
                if canonicalPath == canonicalPrimaryDiskPath {
                    throw ValidationError(
                        "Additional disk image must differ from the primary boot disk: \(path.path)")
                }
                guard canonicalAdditionalDiskPaths.insert(canonicalPath).inserted else {
                    throw ValidationError("Duplicate additional disk image: \(path.path)")
                }
            }
        }

        // Validate USB mass storage paths
        if let usbPaths = usbMassStoragePaths {
            for path in usbPaths {
                if !FileManager.default.fileExists(atPath: path.path) {
                    throw ValidationError("USB mass storage image not found: \(path.path)")
                }
            }

            if #available(macOS 15.0, *) {
                // USB mass storage is supported
            } else {
                Logger.info(
                    "USB mass storage devices require macOS 15.0 or later. They will be ignored.")
            }
        }

        // Load config directly from vmDir
        let vmConfig = try vmDir.loadConfig()
        switch vmConfig.os.lowercased() {
        case "macos":
            if mount != nil {
                throw ValidationError(
                    "Mounting disk images is not supported for macOS VMs. If you are looking to mount a IPSW, please use the --ipsw option in the create command."
                )
            }
        case "linux":
            if let mount = mount, !FileManager.default.fileExists(atPath: mount.path) {
                throw ValidationError("Mount file not found: \(mount.path)")
            }
        default:
            break
        }
    }

    /// The directory a pull of `name` into `storage` ends up in.
    private func pullTargetDirectory(name: String, storage: String?) throws -> VMDirectory {
        if let storage, storage.contains("/") || storage.contains("\\") {
            return try home.getVMDirectoryFromPath(name, storagePath: storage)
        }
        return try home.getVMDirectory(name, storage: storage)
    }

    /// Runs a pull and, if the task is cancelled, removes the VM directory the
    /// pull created. `body` reports that directory once it is in place, so one
    /// that existed before the pull, or that something else created meanwhile,
    /// is never removed. A cancel that arrives after the pull finished still
    /// removes what it made, so a cancelled pull never leaves a VM behind.
    @MainActor
    static func removingNewVMDirectoryOnCancel(
        _ vmDir: VMDirectory,
        _ body: @MainActor (_ pulled: @MainActor (VMDirectory) throws -> Void) async throws -> Void
    ) async throws {
        let existedBefore = try VMStorage.identity(of: vmDir) != nil
        var pulled: (directory: VMDirectory, identity: DirectoryIdentity)?
        func removeIfNew() {
            guard !existedBefore, let pulled else { return }
            Logger.info(
                "Removing the VM directory of a cancelled pull",
                metadata: ["path": pulled.directory.dir.path])
            try? VMStorage.remove(pulled.directory, ifStill: pulled.identity)
        }
        do {
            try await body { directory in
                if let identity = try VMStorage.identity(of: directory) {
                    pulled = (directory, identity)
                }
            }
        } catch {
            if Task.isCancelled || error is CancellationError {
                removeIfNew()
                throw CancellationError()
            }
            throw error
        }
        if Task.isCancelled {
            removeIfNew()
            throw CancellationError()
        }
    }

    private func validatePullParameters(
        image: String,
        name: String,
        registry: String,
        organization: String,
        storage: String? = nil,
        force: Bool = false
    ) throws {
        guard !image.isEmpty else {
            throw ValidationError("Image name cannot be empty")
        }
        guard !name.isEmpty else {
            throw ValidationError("VM name cannot be empty")
        }
        guard !registry.isEmpty else {
            throw ValidationError("Registry cannot be empty")
        }
        guard !organization.isEmpty else {
            throw ValidationError("Organization cannot be empty")
        }

        // Determine if storage is a path or a named storage location
        let vmDir: VMDirectory
        if let storage = storage, storage.contains("/") || storage.contains("\\") {
            // Create the base directory if it doesn't exist
            if !FileManager.default.fileExists(atPath: storage) {
                Logger.info("Creating VM storage directory", metadata: ["path": storage])
                do {
                    try FileManager.default.createDirectory(
                        atPath: storage,
                        withIntermediateDirectories: true
                    )
                } catch {
                    throw HomeError.directoryCreationFailed(path: storage)
                }
            }

            // Use getVMDirectoryFromPath for direct paths
            vmDir = try home.getVMDirectoryFromPath(name, storagePath: storage)
        } else {
            // Use getVMDirectory for named storage locations
            vmDir = try home.getVMDirectory(name, storage: storage)
        }

        if vmDir.exists() {
            guard force else { throw VMError.alreadyExists(name) }
            // Refused before the download; the replacement checks it again.
            try vmDir.requireUnused()
        }
    }

    private func validatePushParameters(
        name: String,
        imageName: String,
        tags: [String],
        registry: String,
        organization: String
    ) throws {
        guard !name.isEmpty else {
            throw ValidationError("VM name cannot be empty")
        }
        guard !imageName.isEmpty else {
            throw ValidationError("Image name cannot be empty")
        }
        guard !tags.isEmpty else {
            throw ValidationError("At least one tag must be provided.")
        }
        guard !registry.isEmpty else {
            throw ValidationError("Registry cannot be empty")
        }
        guard !organization.isEmpty else {
            throw ValidationError("Organization cannot be empty")
        }

        // Verify VM exists (this will throw if not found)
        _ = try self.validateVMExists(name)
    }
}
