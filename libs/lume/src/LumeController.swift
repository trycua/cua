import ArgumentParser
import Foundation
import Virtualization

// MARK: - Shared VM Manager

/// The VMs this process runs, each known by its directory: VMs in different
/// storage locations can share a name.
@MainActor
final class SharedVM {
    static let shared: SharedVM = SharedVM()

    /// One run, from the moment it is requested until `end`.
    final class RunEntry {
        fileprivate var key: String
        /// Set once the run holds the VM's run lock; nil while it starts.
        fileprivate(set) var vm: VM?

        fileprivate init(key: String) { self.key = key }
    }

    private var entries: [String: RunEntry] = [:]

    private init() {}

    /// Reserves `directory` for a run. Throws `VMError.alreadyRunning` while
    /// this process runs or starts that VM, and leaves that run's entry alone.
    func beginRun(of directory: VMDirectory) throws -> RunEntry {
        let key = directory.canonicalPath
        if let current = entries[key], current.vm?.isRunActive ?? true {
            throw VMError.alreadyRunning(directory.name)
        }
        let entry = RunEntry(key: key)
        entries[key] = entry
        return entry
    }

    /// Records the VM of a run that now holds the run lock.
    func attach(_ vm: VM, to entry: RunEntry) {
        entry.vm = vm
    }

    /// Ends the run. A later run of the same VM keeps its own entry.
    func endRun(_ entry: RunEntry) {
        if entries[entry.key] === entry { entries.removeValue(forKey: entry.key) }
    }

    /// Follows a running VM to its new directory after a rename.
    func move(_ vm: VM, to directory: VMDirectory) {
        guard let entry = entries.values.first(where: { $0.vm === vm }) else { return }
        endRun(entry)
        entry.key = directory.canonicalPath
        entries[entry.key] = entry
    }

    /// The VM in `directory` while its guest runs in this process.
    func liveVM(in directory: VMDirectory) -> VM? {
        guard let vm = entries[directory.canonicalPath]?.vm, vm.isRunActive else { return nil }
        return vm
    }

    /// Every VM that runs in this process.
    var liveVMs: [VM] { entries.values.compactMap(\.vm).filter(\.isRunActive) }

    /// Every VM named `name` that runs in this process.
    func liveVMs(named name: String) -> [VM] { liveVMs.filter { $0.name == name } }

    /// The name of a VM other than the one in `directory` that this process
    /// runs with MAC address `mac`.
    func runningName(withMAC mac: String, except directory: VMDirectory) -> String? {
        let key = directory.canonicalPath
        return entries.first {
            $0.key != key && $0.value.vm?.isRunActive == true
                && $0.value.vm?.config.macAddress?.lowercased() == mac.lowercased()
        }?.value.vm?.name
    }
}

// MARK: - Pull Progress Tracker

/// Tracks pulls: their byte progress (read by `GET /lume/vms/:name`), their
/// errors, and the task running each async pull so `POST /lume/pull/cancel`
/// can stop it.
///
/// Every pull is known by the token `begin` returns, so overlapping pulls keep
/// their own progress, outcome and cancel handle. A caller asks by VM name and,
/// to tell apart VMs that share one, by `target`: the VM directory the pull
/// ends up in (`LumeController.pullTarget`). Without a target on either side
/// the name alone decides, and the newest pull of the name answers.
///
/// A VM that is there and can be read is never hidden: neither a pull that
/// failed nor one that began when the VM already existed answers for its name.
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

    /// What a pull is for. `target` is nil when the caller did not say.
    private struct Subject: Hashable {
        let name: String
        let target: String?

        func matches(_ name: String, _ target: String?) -> Bool {
            self.name == name
                && (target == nil || self.target == nil || self.target == target)
        }
    }

    private struct ActivePull {
        let subject: Subject
        let order: Int
        let cancellable: Bool
        /// The VM existed before this pull began.
        let hasExistingVM: Bool
        var progress: PullProgress
        var task: Task<Void, Never>?
        var cancelRequested = false
    }

    private struct Failure {
        let message: String
        let order: Int
    }

    private var active: [UUID: ActivePull] = [:]
    private var failures: [Subject: Failure] = [:]
    private var waiters: [UUID: [UUID: CheckedContinuation<Bool, Never>]] = [:]
    private var lastOrder = 0
    private let isReadable: @Sendable (_ name: String, _ target: String?) -> Bool

    /// `isReadable` says whether a VM is there and can be read.
    init(
        isReadable: @escaping @Sendable (_ name: String, _ target: String?) -> Bool = { name, target in
            if let target { return VMDirectory(Path(target)).isReadable() }
            let all = (try? Home().getAllVMDirectories()) ?? []
            return all.contains { $0.directory.name == name && $0.directory.isReadable() }
        }
    ) {
        self.isReadable = isReadable
    }

    /// Starts tracking a pull for `name` and returns its token. A cancellable
    /// pull is one whose task is handed over with `attach`.
    func begin(name: String, target: VMDirectory? = nil, cancellable: Bool) -> UUID {
        let token = UUID()
        let subject = Subject(name: name, target: target?.canonicalPath)
        lastOrder += 1
        active[token] = ActivePull(
            subject: subject, order: lastOrder, cancellable: cancellable,
            hasExistingVM: isReadable(name, subject.target), progress: .zero)
        failures.removeValue(forKey: subject)
        return token
    }

    /// Starts tracking a cancellable pull, or returns nil when one for the same
    /// VM already runs. One step, so of two starts at the same time only one pulls.
    func beginUnlessPulling(name: String, target: VMDirectory) -> UUID? {
        guard activeCancellableToken(for: name, target: target) == nil else { return nil }
        return begin(name: name, target: target, cancellable: true)
    }

    /// The newest pull that `condition` holds for.
    private func newestPull(
        for name: String, target: VMDirectory?, where condition: (ActivePull) -> Bool
    ) -> UUID? {
        let path = target?.canonicalPath
        return active.filter { $0.value.subject.matches(name, path) && condition($0.value) }
            .max { $0.value.order < $1.value.order }?.key
    }

    /// The token of the cancellable pull running for `name`, if any.
    func activeCancellableToken(for name: String, target: VMDirectory? = nil) -> UUID? {
        newestPull(for: name, target: target) { $0.cancellable }
    }

    /// Hands over the task running the pull `token`. If a cancel already
    /// arrived, the task is cancelled right away.
    func attach(_ task: Task<Void, Never>, name: String, token: UUID) {
        guard active[token] != nil else { return }
        active[token]?.task = task
        if active[token]?.cancelRequested == true { task.cancel() }
    }

    func setProgress(_ value: PullProgress, for name: String, token: UUID) {
        guard active[token]?.cancelRequested == false else { return }
        active[token]?.progress = value
    }

    /// Records how the pull `token` ended and wakes up anyone waiting on it.
    /// A pull that was asked to cancel leaves no entry and no error behind.
    func finish(name: String, token: UUID, outcome: Outcome) {
        if let pull = active.removeValue(forKey: token) {
            if case .failed(let message) = outcome, !pull.cancelRequested {
                failures[pull.subject] = Failure(message: message, order: pull.order)
            } else {
                failures.removeValue(forKey: pull.subject)
            }
        }
        if let pending = waiters.removeValue(forKey: token) {
            for continuation in pending.values { continuation.resume(returning: true) }
        }
    }

    /// Cancels the newest async pull running for `name` and waits up to
    /// `timeout` seconds for its task to end (the task cleans up before it
    /// ends). Other pulls of the name keep running and can be cancelled next.
    func cancel(
        name: String, target: VMDirectory? = nil, timeout: TimeInterval = 30
    ) async -> CancelOutcome {
        guard let token = newestPull(for: name, target: target, where: {
            $0.cancellable && !$0.cancelRequested
        }) ?? activeCancellableToken(for: name, target: target) else { return .notFound }
        active[token]?.cancelRequested = true
        active[token]?.task?.cancel()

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

    /// The progress of the pull that is making the VM `name`.
    func getPullProgress(for name: String, target: VMDirectory? = nil) -> PullProgress? {
        newestPull(for: name, target: target) { !$0.cancelRequested && !$0.hasExistingVM }
            .flatMap { active[$0]?.progress }
    }

    func getProgress(for name: String, target: VMDirectory? = nil) -> Double? {
        getPullProgress(for: name, target: target)?.percent
    }

    /// Why the last pull for `name` failed, while that left no VM to read.
    func getError(for name: String, target: VMDirectory? = nil) -> String? {
        let path = target?.canonicalPath
        let failure = failures.filter { $0.key.matches(name, path) }
            .max { $0.value.order < $1.value.order }
        guard let failure, !isReadable(name, failure.key.target ?? path) else { return nil }
        return failure.value.message
    }

    func isPulling(_ name: String, target: VMDirectory? = nil) -> Bool {
        newestPull(for: name, target: target) { _ in true } != nil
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
    private let registryFactory: ImageRegistryFactory

    /// Makes the registry for (registry, organization, username, password).
    typealias ImageRegistryFactory =
        (String?, String?, String?, String?) throws -> any ImageRegistry

    // MARK: - Initialization

    init(
        home: Home = Home(),
        imageLoaderFactory: ImageLoaderFactory = DefaultImageLoaderFactory(),
        vmFactory: VMFactory = DefaultVMFactory(),
        runLockProbe: RunLockProbe = LsofRunLockProbe(),
        hostVolumeSpaceProbe: HostVolumeSpaceProbe = FoundationHostVolumeSpaceProbe(),
        registryFactory: @escaping ImageRegistryFactory = RegistryFactory.createRegistry
    ) {
        self.home = home
        self.imageLoaderFactory = imageLoaderFactory
        self.vmFactory = vmFactory
        self.runLockProbe = runLockProbe
        self.hostVolumeSpaceProbe = hostVolumeSpaceProbe
        self.registryFactory = registryFactory
    }

    // MARK: - Public VM Management Methods

    /// The VMs whose guests are running, across all storage locations unless
    /// `storage` names one. A guest that shut itself down is not counted as running.
    ///
    /// Without `storage`, that includes the VMs this process runs that `list`
    /// does not discover: those in ephemeral storage or a storage path, and
    /// those whose disk is kept elsewhere. They use the host like any other.
    @MainActor
    public func runningVMs(storage: String? = nil) throws -> [VMDetails] {
        let listed = try list(storage: storage).filter { $0.status == "running" }
        guard storage == nil else { return listed }
        let discovered = Swift.Set(try home.getAllVMDirectories().map(\.directory.canonicalPath))
        let others = SharedVM.shared.liveVMs
            .filter { !discovered.contains($0.vmDirContext.dir.canonicalPath) }
            .compactMap {
                getVMDetailsLightweight(
                    vmDir: $0.vmDirContext.dir, locationName: $0.vmDirContext.storage ?? "home")
            }
        return listed + others
    }

    /// Lists all virtual machines in the system
    /// Uses a lightweight path that reads config directly without instantiating full VM objects
    @MainActor
    public func list(storage: String? = nil) throws -> [VMDetails] {
        do {
            if let storage = storage {
                // If storage is specified, only return VMs from that location
                if storage == Home.ephemeralStorage || Self.isPath(storage) {
                    // A directory that is no configured location - check if it exists
                    let directory =
                        storage == Home.ephemeralStorage ? Home.ephemeralDirectory : Path(storage)
                    if !directory.exists() {
                        // Return empty array if the path doesn't exist
                        return []
                    }

                    // Try to get all VMs from the specified path
                    let contents = try FileManager.default.contentsOfDirectory(
                        at: directory.url,
                        includingPropertiesForKeys: [.isDirectoryKey],
                        options: .skipsHiddenFiles
                    )

                    let statuses = contents.compactMap { subdir -> VMDetails? in
                        guard let isDirectory = try? subdir.resourceValues(forKeys: [.isDirectoryKey]).isDirectory,
                              isDirectory else {
                            return nil
                        }

                        let vmName = subdir.lastPathComponent
                        guard let vmDir = try? home.getVMDirectoryFromPath(
                            vmName, storagePath: directory.path),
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
        let runningVM = SharedVM.shared.liveVM(in: vmDir)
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
                            pid: pid,
                            ofFileAt: (vmDir.heldRunLock() ?? vmDir.configPath).path)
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
                } else if hasActiveRunLock(vmDir: vmDir) {
                    // Only the run lock proves the run: anything may listen on
                    // the port of a run that was killed.
                    isRunning = true
                    // Parse VNC port from URL like "vnc://:password@127.0.0.1:62295"
                    if let url = session.url,
                       let port = parseVNCPort(from: url),
                       NetworkUtils.isLocalPortInUse(port: port) {
                        vncUrl = url
                    } else {
                        // Nothing listens there (for example, while restoring saved
                        // state) or the port probe timed out. Preserve the marker
                        // without surfacing its unverified URL.
                        sessionSuppressesVNCUrl = true
                        Logger.info(
                            "VM run lock is held despite unverified VNC session marker; preserving it",
                            metadata: ["name": vmName])
                    }
                } else {
                    // Stale session file - nothing runs the VM, clean it up
                    vmDir.clearSession()
                    Logger.info("Cleaned up stale session file", metadata: ["name": vmName])
                }
            } else if hasActiveRunLock(vmDir: vmDir) {
                // `sessions.json` is missing or unreadable (for example, removed
                // while another process runs the VM, or before startup writes
                // it). The run lock still proves an active run without spawning `lsof` or contacting the daemon.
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

    /// Returns true when a VM run holds its exclusive lock.
    ///
    /// Only a run locks `.run.lock`. A run of a Lume without that file locks
    /// `config.json`, and so does `MacDiskResizer`, while only an offline resize also holds the sibling
    /// resize guard exclusively (`VM.run` takes it shared) or arms
    /// `resize.lock.json`. Probing is read-only so `list` and `get` never
    /// contend with each other or a starting VM.
    private func hasActiveRunLock(vmDir: VMDirectory) -> Bool {
        if RunOwner.lockHeld(vmDir.runLockPath.url) == true { return true }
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

    /// Whether `storage` is a directory rather than the name of a location.
    private static func isPath(_ storage: String) -> Bool {
        storage.contains("/") || storage.contains("\\")
    }

    /// Finds VM `name`, in any location unless `storage` names one. Everything
    /// that acts on an existing VM resolves it here, once, and then uses that
    /// directory: the name alone can mean several VMs.
    private func locateVM(
        _ name: String, storage: String?
    ) throws -> (directory: VMDirectory, location: String?) {
        guard let storage, Self.isPath(storage) else {
            let location = try validateVMExists(name, storage: storage)
            return (try home.getVMDirectory(name, storage: location), location)
        }
        let vmDir = try home.getVMDirectoryFromPath(name, storagePath: storage)
        guard vmDir.initialized() else {
            throw vmDir.exists() ? VMError.notInitialized(name) : VMError.notFound(name)
        }
        return (vmDir, storage)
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
            let (sourceVmDir, actualSourceLocation) = try locateVM(
                normalizedName, storage: sourceLocation)
            let destinationVmDir = try home.getVMDirectory(normalizedNewName, storage: destLocation)
            if destinationVmDir.exists() {
                Logger.error(
                    "Destination VM already exists",
                    metadata: ["destination": normalizedNewName])
                throw HomeError.directoryAlreadyExists(path: destinationVmDir.dir.path)
            }

            // Held until the copy is complete, so the source cannot start,
            // resize or change meanwhile.
            let sourceUse = try sourceVmDir.acquireExclusiveUse(
                running: VMError.alreadyRunning(normalizedName))
            defer { LockFile.release(sourceUse) }
            try validateNotProvisioning(sourceVmDir, name: normalizedName)
            let destinationUse = try destinationVmDir.acquireExclusiveUse()
            defer { LockFile.release(destinationUse) }

            if withSavedState && !sourceVmDir.hasSavedState() {
                throw VMError.internalError(
                    "VM '\(normalizedName)' has no saved state to clone (suspend it first)")
            }
            try home.cloneVMDirectory(
                from: normalizedName,
                to: normalizedNewName,
                sourceLocation: actualSourceLocation,
                destLocation: destLocation,
                includeSavedState: withSavedState
            ) { copy in
                if withSavedState { return }
                // The copy gets its own identity before it becomes a VM.
                var config = try copy.loadConfig()
                config.setMacAddress(VZMACAddress.randomLocallyAdministered().string)
                config.setMachineIdentifier(
                    DarwinVirtualizationService.generateMachineIdentifier())
                try copy.saveConfig(config)
            }

            Logger.info(
                "VM cloned successfully",
                metadata: [
                    "source": normalizedName, "destination": normalizedNewName,
                    "savedState": "\(withSavedState)",
                ])
        } catch {
            Logger.error("Failed to clone VM", metadata: ["error": error.localizedDescription])
            throw error
        }
    }

    @MainActor
    public func get(name: String, storage: String? = nil) throws -> VM {
        let normalizedName = normalizeVMName(name: name)
        do {
            let (vmDir, location) = try locateVM(normalizedName, storage: storage)
            return try self.loadVM(vmDir: vmDir, storage: location)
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
            let (vmDir, location) = try locateVM(normalizedName, storage: storage)

            // Use the lightweight path that includes provisioning status
            guard let details = getVMDetailsLightweight(
                vmDir: vmDir, locationName: location ?? "home")
            else {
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

    /// Whether this process runs the VM and its guest has started. Without
    /// `storage`, any running VM of that name counts.
    @MainActor
    func isGuestRunning(name: String, storage: String? = nil) -> Bool {
        let normalizedName = normalizeVMName(name: name)
        guard let storage else {
            return SharedVM.shared.liveVMs(named: normalizedName).contains { $0.isGuestRunning }
        }
        guard let vmDir = try? locateVM(normalizedName, storage: storage).directory else {
            return false
        }
        return SharedVM.shared.liveVM(in: vmDir)?.isGuestRunning == true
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
        // Every later lookup normalizes the name too.
        let name = normalizeVMName(name: name)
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
        try validateCreateParameters(
            name: name, os: os, cpuCount: cpuCount, memorySize: memorySize, diskSize: diskSize,
            display: display, ipsw: ipsw, storage: storage)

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
        // Every later lookup normalizes the name too.
        let name = normalizeVMName(name: name)
        Logger.info(
            "Starting async VM creation",
            metadata: [
                "name": name,
                "os": os,
                "location": storage ?? "home",
                "unattended": unattendedConfig != nil ? "yes" : "no",
            ])

        // Validate parameters upfront (this checks VM doesn't already exist)
        try validateCreateParameters(
            name: name, os: os, cpuCount: cpuCount, memorySize: memorySize, diskSize: diskSize,
            display: display, ipsw: ipsw, storage: storage)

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
        // Its lock lies next to it and would outlast it.
        defer { tempVMDir.removeResizeGuard() }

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
            let (vmDir, location) = try locateVM(normalizedName, storage: storage)

            // Stop VM if it's running
            if SharedVM.shared.liveVM(in: vmDir) != nil {
                try await stop(vmDir, location: location)
            }

            let exclusiveUse = try vmDir.acquireExclusiveUse()
            defer { LockFile.release(exclusiveUse) }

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
            // Every value is checked before anything changes.
            try Self.validateResources(cpu: cpu, memory: memory)
            let newDisplay = try display.map { value in
                guard let resolution = VMDisplayResolution(string: value) else {
                    throw VMError.invalidDisplayResolution(value)
                }
                return resolution
            }
            let newIdentifier = try machineIdentifier.map(Self.parseMachineIdentifier)
            let newMacAddress = try macAddress.map(Self.parseMacAddress)

            let vm = try get(name: normalizedName, storage: storage)
            if let diskSize = diskSize {
                try vm.resizeDiskSafely(
                    to: diskSize,
                    options: DiskResizeOptions(
                        backup: !noBackup, keepBackup: keepBackup, dryRun: dryRun))
            }
            // A dry run changes nothing, whatever else was asked for.
            if dryRun { return }
            if cpu != nil || memory != nil || newDisplay != nil || newIdentifier != nil
                || newMacAddress != nil
            {
                try vm.updateConfig { config in
                    if let cpu { config.setCpuCount(cpu) }
                    if let memory { config.setMemorySize(memory) }
                    if let newDisplay { config.setDisplay(newDisplay) }
                    if let newIdentifier { config.setMachineIdentifier(newIdentifier) }
                    if let newMacAddress { config.setMacAddress(newMacAddress) }
                }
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
            let (vmDir, location) = try locateVM(normalizedName, storage: storage)
            try await stop(vmDir, location: location, force: force, timeout: timeout)
            Logger.info("VM stopped successfully", metadata: ["name": normalizedName])
        } catch {
            Logger.error("Failed to stop VM", metadata: ["error": error.localizedDescription])
            throw error
        }
    }

    /// Stops the VM in `vmDir`. The run that `SharedVM` tracks ends its own
    /// entry, so a stop that fails leaves a running VM stoppable.
    @MainActor
    private func stop(
        _ vmDir: VMDirectory, location: String?, force: Bool = false,
        timeout: TimeInterval = VM.defaultStopTimeout
    ) async throws {
        try validateNotProvisioning(vmDir, name: vmDir.name)
        let vm = try SharedVM.shared.liveVM(in: vmDir) ?? loadVM(vmDir: vmDir, storage: location)
        try await vm.stop(force: force, timeout: timeout)
        await vm.waitForRunToEnd()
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
        let (source, location) = try locateVM(from, storage: storage)
        try validateNotProvisioning(source, name: from)
        let destination = try home.getVMDirectory(to, storage: location)
        if destination.exists() {
            throw HomeError.directoryAlreadyExists(path: destination.dir.path)
        }
        let destinationGuard = try destination.acquireExclusiveUse()
        do {
            if let vm = SharedVM.shared.liveVM(in: source) {
                // Its run holds the guard shared, which keeps a resize out.
                try validateNoPendingResize(source, name: from)
                try VMStorage.install(source.dir.url, at: destination)
                flock(destinationGuard.fileDescriptor, LOCK_SH | LOCK_NB)
                vm.relocate(to: destination, guardHandle: destinationGuard)
                SharedVM.shared.move(vm, to: destination)
            } else {
                try source.withExclusiveUse(
                    running: VMError.internalError(
                        "VM '\(from)' runs in another process; stop it before renaming it")
                ) {
                    try VMStorage.install(source.dir.url, at: destination)
                    source.removeResizeGuard()
                }
                LockFile.release(destinationGuard)
            }
        } catch {
            if !destination.exists() { destination.removeResizeGuard() }
            LockFile.release(destinationGuard)
            throw error
        }
        Logger.info("VM renamed", metadata: ["from": from, "to": to])
    }

    /// Saves the state of VM `name`, which this process runs, and stops it:
    /// its next run resumes where it was (`VM.suspend`). Without `storage`, it
    /// is the one running VM of that name, wherever it is stored.
    @MainActor
    public func suspendVM(name: String, storage: String? = nil) async throws {
        let normalizedName = normalizeVMName(name: name)
        let vm: VM
        if storage == nil {
            let running = SharedVM.shared.liveVMs(named: normalizedName)
            guard let first = running.first else { throw VMError.notRunning(normalizedName) }
            guard running.count == 1 else { throw VMBusyError.ambiguousName(normalizedName) }
            vm = first
        } else {
            let vmDir = try locateVM(normalizedName, storage: storage).directory
            guard let live = SharedVM.shared.liveVM(in: vmDir) else {
                throw VMError.notRunning(normalizedName)
            }
            vm = live
        }
        try await vm.suspend()
        await vm.waitForRunToEnd()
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
        // `name:tag` is an image, or the VM a pull of it made.
        let image = name.split(separator: ":").count == 2 ? name : nil
        let normalizedName = try image.map(Self.defaultVMName(forImage:)) ?? name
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
            // An image nobody pulled yet is pulled first. With a disk or NVRAM
            // of its own, the VM needs no image.
            if let image, diskPath == nil, nvramPath == nil,
                (try? validateVMExists(normalizedName, storage: storage)) == nil,
                try !pullTarget(image: image, name: normalizedName, storage: storage).exists()
            {
                Logger.info(
                    "VM not found, attempting to pull image based on name",
                    metadata: ["imageRef": image])
                try await pullImage(
                    image: image,
                    name: normalizedName,
                    registry: registry,
                    organization: organization,
                    storage: storage
                )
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
                    // Only config.json is required. A requested location is
                    // used as it is; another one can have a VM of the same name.
                    let actualLocationName =
                        storage ?? (try? validateVMExists(normalizedName))
                    vmDir = try home.getVMDirectory(normalizedName, storage: actualLocationName)
                    guard vmDir.configPath.exists() else {
                        throw VMError.notFound(normalizedName)
                    }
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

            // A VM that already runs, or starts, keeps its entry and this run
            // is refused.
            let entry = try SharedVM.shared.beginRun(of: vmDir)
            defer { SharedVM.shared.endRun(entry) }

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
            // `VM.run` takes one for granted.
            guard vm.config.macAddress != nil else {
                throw ValidationError(
                    "VM '\(normalizedName)' has no MAC address. Set one with 'lume set \(normalizedName) --mac-address random'.")
            }

            // A saved state restores with the MAC address it was saved with:
            // when a running VM already has it (another clone of the same
            // state, or the VM a checkpoint was taken from), boot this one as
            // a new machine instead of putting two guests on one address.
            if vmDir.hasSavedState(), let mac = vm.config.macAddress,
                let other = SharedVM.shared.runningName(withMAC: mac, except: vmDir)
            {
                Logger.info(
                    "The saved state's MAC address is in use; booting with a new identity",
                    metadata: ["name": normalizedName, "running": other])
                try vm.dropSavedStateForNewIdentity()
            }
            vm.runDidAcquireLock = { [weak vm] in
                if let vm { SharedVM.shared.attach(vm, to: entry) }
            }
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
            Logger.info("VM run ended", metadata: ["name": normalizedName])
        } catch {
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
            let vmName = try normalizeVMName(name: name ?? Self.defaultVMName(forImage: image))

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

            // One pull at a time into a directory: a second one is refused
            // before it downloads anything.
            let targetDir = try pullTarget(image: image, name: vmName, storage: storage)
            guard let reservation = try targetDir.tryAcquirePullLock() else {
                throw VMBusyError.pulling(vmName)
            }
            defer { targetDir.releasePullLock(reservation) }
            // Another pull may have finished since the check above.
            guard force || !targetDir.exists() else { throw VMError.alreadyExists(vmName) }

            try await Self.removingNewVMDirectoryOnFailure(targetDir) { pulled in
                let imageRegistry = try makeRegistry(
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

                // Update MAC address in the pulled VM to ensure uniqueness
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
        let name = normalizeVMName(name: name)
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

            let vmDir = try locateVM(name, storage: storage).directory
            // Held until the push ends, so the VM cannot start and write to
            // the disk while it is read.
            let exclusiveUse = try vmDir.acquireExclusiveUse(running: VMError.alreadyRunning(name))
            defer { LockFile.release(exclusiveUse) }
            try validateNotProvisioning(vmDir, name: name)

            // Use configured registry to push the VM
            let imageRegistry = try makeRegistry(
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

        let imageRegistry = try makeRegistry(organization: organization)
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
        // Checks the path before it saves it. The other locations do not
        // matter here: one can be on a volume that is not mounted.
        try home.setHomeDirectory(path: path)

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
    func normalizeVMName(name: String) -> String {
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
        name: String, os: String, cpuCount: Int, memorySize: UInt64, diskSize: UInt64,
        display: String, ipsw: String?, storage: String?
    ) throws {
        try Self.validateResources(cpu: cpuCount, memory: memorySize)
        guard diskSize > 0 else {
            throw ValidationError("The disk size must be greater than zero")
        }
        // `VMConfig` would quietly use its default instead.
        guard VMDisplayResolution(string: display) != nil else {
            throw VMError.invalidDisplayResolution(display)
        }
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

    /// Without a CPU or without memory, a VM cannot start.
    private static func validateResources(cpu: Int?, memory: UInt64?) throws {
        if let cpu, cpu < 1 {
            throw ValidationError("The CPU count must be at least 1, got \(cpu)")
        }
        if let memory, memory == 0 {
            throw ValidationError("The memory size must be greater than zero")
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
        let locations = allVMs.filter { $0.directory.name == name }.map(\.locationName)
        if !locations.isEmpty {
            // The default location goes first, wherever the settings list it.
            let defaultLocation = try? home.getDefaultLocation().name
            return locations.first { $0 == defaultLocation } ?? locations[0]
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

    /// The configured image registry. One that would send its API key to
    /// another host without HTTPS is refused.
    private func makeRegistry(
        registry: String? = nil, organization: String?, username: String? = nil,
        password: String? = nil
    ) throws -> any ImageRegistry {
        let imageRegistry = try registryFactory(registry, organization, username, password)
        if imageRegistry is GCSImageRegistry {
            try getSettings().registry?.gcs?.requireSecureEndpoint()
        }
        return imageRegistry
    }

    /// The name of the VM a pull of `image` (`name:tag`) makes unless told otherwise.
    static func defaultVMName(forImage image: String) throws -> String {
        let components = image.split(separator: ":")
        guard components.count == 2 else {
            throw ValidationError("Invalid image format. Expected format: name:tag")
        }
        return "\(components[0].replacingOccurrences(of: "/", with: "_"))_\(components[1])"
    }

    /// The VM directory a pull of `image` ends up in: what `PullProgressTracker`
    /// takes to tell apart pulls into VMs that share a name.
    func pullTarget(image: String, name: String?, storage: String?) throws -> VMDirectory {
        let vmName = try normalizeVMName(name: name ?? Self.defaultVMName(forImage: image))
        if let storage, Self.isPath(storage) {
            return try home.getVMDirectoryFromPath(vmName, storagePath: storage)
        }
        return try home.getVMDirectory(vmName, storage: storage)
    }

    /// Runs a pull and, if it fails or is cancelled, removes the VM directory
    /// the pull created: one that kept its image's MAC address must not stay
    /// behind. `body` reports that directory once it is in place, so one
    /// that existed before the pull, or that something else created meanwhile,
    /// is never removed. A cancel that arrives after the pull finished still
    /// removes what it made, so a cancelled pull never leaves a VM behind.
    @MainActor
    static func removingNewVMDirectoryOnFailure(
        _ vmDir: VMDirectory,
        _ body: @MainActor (_ pulled: @MainActor (VMDirectory) throws -> Void) async throws -> Void
    ) async throws {
        let existedBefore = try VMStorage.identity(of: vmDir) != nil
        var pulled: (directory: VMDirectory, identity: DirectoryIdentity)?
        func removeIfNew() {
            guard !existedBefore, let pulled else { return }
            // Someone may already run or copy it; then it is theirs.
            guard let use = try? pulled.directory.acquireExclusiveUse() else { return }
            defer { LockFile.release(use) }
            Logger.info(
                "Removing the VM directory of an unfinished pull",
                metadata: ["path": pulled.directory.dir.path])
            try? VMStorage.remove(pulled.directory, ifStill: pulled.identity)
            if !pulled.directory.exists() { pulled.directory.removeResizeGuard() }
        }
        do {
            try await body { directory in
                if let identity = try VMStorage.identity(of: directory) {
                    pulled = (directory, identity)
                }
            }
        } catch {
            removeIfNew()
            if Task.isCancelled || error is CancellationError {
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
    }
}
