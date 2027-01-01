import Darwin
import Foundation

// MARK: - VMDirectory

/// Manages a virtual machine's directory structure and files
/// Responsible for:
/// - Managing VM configuration files
/// - Handling disk operations
/// - Managing VM state and locking
/// - Providing access to VM-related paths
struct VMDirectory: Sendable {
    // MARK: - Constants
    
    private enum FileNames {
        static let nvram = "nvram.bin"
        static let disk = "disk.img"
        static let config = "config.json"
        static let sessions = "sessions.json"
        static let provisioning = ".provisioning"
        static let resizeMarker = "resize.lock.json"
        static let diskBackup = "disk.img.pre-resize"
        static let configBackup = "config.json.pre-resize"
        static let savedState = "state.vzvmsave"
        static let savedStateVsock = "state.vsock"
        static let vsockSession = "vsock.json"
        static let runLock = ".run.lock"
        static let manifestDigest = ".manifest-digest"
    }

    // MARK: - Properties

    let dir: Path
    let nvramPath: Path
    let diskPath: Path
    var runOwnerURL: URL { configPath.url.deletingLastPathComponent().appendingPathComponent(".run-owner.json") }
    let configPath: Path
    let sessionsPath: Path
    let provisioningPath: Path
    let resizeMarkerPath: Path
    let diskBackupPath: Path
    let configBackupPath: Path
    let resizeGuardPath: Path
    /// Locked exclusively for as long as the VM runs. Nothing ever writes,
    /// replaces or removes this file, unlike `config.json`.
    let runLockPath: Path
    /// Held by the pull that downloads into this directory.
    private let pullLockPath: Path
    /// The digest of the image the VM was pulled from.
    let manifestDigestPath: Path
    /// The VM's saved machine state (`lume suspend`), restored by the next run.
    let statePath: Path
    /// Present when the saved state was saved with a virtio socket device
    /// (a run with host port forwards): a state restores only into the
    /// devices it was saved with.
    let stateVsockPath: Path
    /// The running VM's host port forwards over vsock ([`VsockSession`]).
    let vsockSessionPath: Path

    /// The name of the VM directory
    var name: String { dir.name }

    // MARK: - Initialization

    /// Creates a new VMDirectory instance
    /// - Parameters:
    ///   - dir: The base directory path for the VM
    init(_ dir: Path) {
        self.dir = dir
        self.nvramPath = dir.file(FileNames.nvram)
        self.diskPath = dir.file(FileNames.disk)
        self.configPath = dir.file(FileNames.config)
        self.sessionsPath = dir.file(FileNames.sessions)
        self.provisioningPath = dir.file(FileNames.provisioning)
        self.resizeMarkerPath = dir.file(FileNames.resizeMarker)
        self.diskBackupPath = dir.file(FileNames.diskBackup)
        self.configBackupPath = dir.file(FileNames.configBackup)
        self.statePath = dir.file(FileNames.savedState)
        self.stateVsockPath = dir.file(FileNames.savedStateVsock)
        self.vsockSessionPath = dir.file(FileNames.vsockSession)
        self.resizeGuardPath = Path(
            dir.url.deletingLastPathComponent()
                .appendingPathComponent(".\(dir.name).resize.guard", isDirectory: false))
        self.runLockPath = dir.file(FileNames.runLock)
        self.pullLockPath = Path(
            dir.url.deletingLastPathComponent()
                .appendingPathComponent(".\(dir.name).pull.lock", isDirectory: false))
        self.manifestDigestPath = dir.file(FileNames.manifestDigest)
    }

    /// The one path that names this VM, whichever storage name, symbolic link
    /// or letter case led here. Two VMs that share a name differ in it. It stays
    /// the same when the directory, or the storage it is in, is created later.
    var canonicalPath: String {
        var existing = dir.url
        var missing: [String] = []
        while true {
            if let path = realpath(existing.path(percentEncoded: false), nil) {
                defer { free(path) }
                let base = String(cString: path)
                return ([base == "/" ? "" : base] + missing.reversed()).joined(separator: "/")
            }
            let parent = existing.deletingLastPathComponent()
            guard parent.path != existing.path, existing.path != "/" else { return dir.path }
            missing.append(existing.lastPathComponent)
            existing = parent
        }
    }
}

// MARK: - VM State Management

extension VMDirectory {
    /// Checks if the VM directory is initialized (either fully ready or provisioning)
    /// A VM is considered initialized if it has:
    /// - All required files (config + disk + nvram), OR
    /// - Config + provisioning marker (VM is being created), OR
    /// - Config + held run lock (VM runs with a disk or NVRAM kept elsewhere)
    func initialized() -> Bool {
        let configExists = configPath.exists()
        let diskExists = diskPath.exists()
        let nvramExists = nvramPath.exists()
        let provisioningExists = provisioningPath.exists()

        // Fully initialized VM
        if configExists && diskExists && nvramExists {
            return true
        }

        // VM being provisioned (has config and provisioning marker)
        if configExists && provisioningExists {
            return true
        }

        return configExists && heldRunLock() != nil
    }

    /// Checks if the VM directory exists
    func exists() -> Bool {
        dir.exists()
    }

    /// Whether the VM has a saved machine state its next run restores.
    func hasSavedState() -> Bool {
        statePath.exists()
    }

    /// Refuses a disk resize while a saved state exists: the resumed guest would
    /// write its old file system and partition map over the resized disk.
    func requireNoSavedState(vmName: String) throws {
        guard !hasSavedState() else { throw DiskResizeError.savedState(vmName) }
    }

    /// Drops the saved machine state. Call it before the guest runs: from
    /// then on its disk no longer matches the memory the state holds, and a
    /// later run that restored it would corrupt the guest's file system.
    /// Throws when the state is still there afterwards.
    func discardSavedState() throws {
        do {
            try FileManager.default.removeItem(atPath: statePath.path)
        } catch CocoaError.fileNoSuchFile {
            // Nothing was saved.
        } catch {
            throw VMDirectoryError.savedStateNotRemoved(
                statePath.path, error.localizedDescription)
        }
        // Counts only next to a state (`savedStateHasVsock`).
        try? FileManager.default.removeItem(atPath: stateVsockPath.path)
    }

    /// Whether the saved state was saved with a virtio socket device.
    func savedStateHasVsock() -> Bool {
        hasSavedState() && stateVsockPath.exists()
    }

    /// Records whether the state just saved has a virtio socket device.
    func markSavedStateVsock(_ present: Bool) {
        if present {
            FileManager.default.createFile(atPath: stateVsockPath.path, contents: Data())
        } else {
            try? FileManager.default.removeItem(atPath: stateVsockPath.path)
        }
    }

    /// The running VM's vsock forwards, when it was started with some.
    func loadVsockSession() -> VsockSession? {
        guard let data = try? Data(contentsOf: vsockSessionPath.url) else { return nil }
        return try? JSONDecoder().decode(VsockSession.self, from: data)
    }

    func saveVsockSession(_ session: VsockSession) {
        guard let data = try? JSONEncoder().encode(session) else { return }
        try? data.write(to: vsockSessionPath.url, options: .atomic)
    }

    func clearVsockSession() {
        try? FileManager.default.removeItem(atPath: vsockSessionPath.path)
    }
}

// MARK: - Disk Management

extension VMDirectory {
    /// Throws unless the disk can be resized to `size`: it only ever grows.
    func requireDiskGrowth(to size: UInt64) throws {
        let currentSize =
            ((try? FileManager.default.attributesOfItem(atPath: diskPath.path))?[.size]
            as? NSNumber)?.uint64Value ?? 0
        guard size >= currentSize else {
            throw VMDirectoryError.diskOperationFailed(
                "refusing to shrink disk from \(currentSize) to \(size) bytes")
        }
    }

    /// Resizes the VM's disk to the specified size (grow-only).
    /// - Parameter size: The new size in bytes
    /// - Throws: VMDirectoryError if the disk operation fails or would shrink
    ///   the image (which silently truncates and corrupts the APFS tail).
    func setDisk(_ size: UInt64) throws {
        if !diskPath.exists() {
            guard FileManager.default.createFile(atPath: diskPath.path, contents: nil) else {
                throw VMDirectoryError.fileCreationFailed(diskPath.path)
            }
        }

        try requireDiskGrowth(to: size)

        let handle: FileHandle
        do {
            handle = try FileHandle(forWritingTo: diskPath.url)
        } catch {
            throw VMDirectoryError.diskOperationFailed(
                "could not open \(diskPath.path): \(error.localizedDescription)")
        }
        defer { try? handle.close() }

        do {
            try handle.truncate(atOffset: size)
        } catch {
            throw VMDirectoryError.diskOperationFailed(
                "truncate to \(size) bytes failed: \(error.localizedDescription)")
        }
    }
}

// MARK: - Resize Transaction Marker

extension VMDirectory {
    func tryAcquireResizeGuard(exclusive: Bool) throws -> FileHandle? {
        try LockFile.tryAcquire(resizeGuardPath.url, exclusive: exclusive)
    }

    /// Removes the resize guard file. Call it only after the VM directory
    /// is gone, while holding the guard exclusively.
    func removeResizeGuard() {
        try? FileManager.default.removeItem(atPath: resizeGuardPath.path)
    }

    /// Loads the resize transaction marker if a resize is in progress.
    func loadResizeMarker() throws -> ResizeMarker? {
        guard resizeMarkerPath.exists() else {
            return nil
        }
        do {
            let data = try Data(contentsOf: resizeMarkerPath.url)
            let marker = try JSONDecoder().decode(ResizeMarker.self, from: data)
            guard marker.version == ResizeMarker.currentVersion else {
                throw DiskResizeError.invalidResizeMarker("unsupported version \(marker.version)")
            }
            return marker
        } catch let error as DiskResizeError {
            throw error
        } catch {
            throw DiskResizeError.invalidResizeMarker(error.localizedDescription)
        }
    }

    /// True if a disk resize transaction is currently armed.
    func hasResizeMarker() -> Bool {
        resizeMarkerPath.exists()
    }

    /// Persists (and fsyncs) the resize transaction marker.
    func saveResizeMarker(_ marker: ResizeMarker) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .prettyPrinted
        let data = try encoder.encode(marker)
        let temporary = resizeMarkerPath.path + ".tmp"
        guard FileManager.default.createFile(atPath: temporary, contents: data) else {
            throw VMDirectoryError.fileCreationFailed(temporary)
        }
        let handle = try FileHandle(forWritingTo: URL(fileURLWithPath: temporary))
        try handle.synchronize()
        try handle.close()
        guard Darwin.rename(temporary, resizeMarkerPath.path) == 0 else {
            throw VMDirectoryError.diskOperationFailed(
                "could not commit resize marker: \(String(cString: strerror(errno)))")
        }
        try syncDirectory()
    }

    /// Removes the resize transaction marker after the transaction resolves.
    func clearResizeMarker() throws {
        guard resizeMarkerPath.exists() else { return }
        try FileManager.default.removeItem(atPath: resizeMarkerPath.path)
        try syncDirectory()
    }

    private func syncDirectory() throws {
        let directoryFD = Darwin.open(dir.path, O_RDONLY)
        guard directoryFD >= 0 else {
            throw VMDirectoryError.diskOperationFailed("could not open VM directory for sync")
        }
        defer { Darwin.close(directoryFD) }
        guard Darwin.fsync(directoryFD) == 0 else {
            throw VMDirectoryError.diskOperationFailed("could not sync VM directory")
        }
    }
}

// MARK: - Run Lock and Exclusive Use

/// The locks a run holds on its VM.
struct RunLock {
    fileprivate let handles: [FileHandle]

    func release() { handles.forEach(LockFile.release) }
}

extension VMDirectory {
    /// Locks the VM for a run, or returns nil when something else runs it.
    ///
    /// The run also locks `config.json`: Lume releases without `.run.lock`,
    /// the disk resizer and the offline setup look for a run there.
    func tryAcquireRunLock() throws -> RunLock? {
        guard let own = try LockFile.tryAcquire(runLockPath.url, exclusive: true) else { return nil }
        do {
            if let config = try LockFile.tryAcquire(configPath.url, exclusive: true, create: false) {
                return RunLock(handles: [own, config])
            }
        } catch {
            LockFile.release(own)
            throw error
        }
        LockFile.release(own)
        return nil
    }

    /// The file whose lock shows a run of this VM: `.run.lock`, or
    /// `config.json` for a run of an older Lume. Nil when neither is locked.
    /// A disk resize locks `config.json` too, while it has exclusive use.
    func heldRunLock() -> Path? {
        [runLockPath, configPath].first { RunOwner.lockHeld($0.url) == true }
    }

    /// Takes the VM for an operation that must not overlap a run, a copy or
    /// another change, until the returned handle is released. A run holds the
    /// same guard shared from before it starts, so none can begin meanwhile.
    /// `running` replaces the error for a VM that runs.
    func acquireExclusiveUse(running: Error? = nil) throws -> FileHandle {
        guard let handle = try tryAcquireResizeGuard(exclusive: true) else {
            throw contentionError(running: running)
        }
        do {
            try requireUnused(running: running)
            return handle
        } catch {
            LockFile.release(handle)
            throw error
        }
    }

    func withExclusiveUse<T>(running: Error? = nil, _ body: () throws -> T) throws -> T {
        let handle = try acquireExclusiveUse(running: running)
        defer { LockFile.release(handle) }
        return try body()
    }

    /// Why the guard could not be taken. Runs share it, so an exclusive holder
    /// is another operation; an armed marker means a resize.
    func contentionError(running: Error? = nil) -> Error {
        if hasResizeMarker() { return DiskResizeError.resizeInProgress(name) }
        if RunOwner.lockHeld(resizeGuardPath.url) == true { return VMBusyError.inUse(name) }
        return running ?? DiskResizeError.vmRunning(name)
    }

    /// Reserves this directory for one pull, across processes. Nil when
    /// another pull has it. Give it back with `releasePullLock`.
    func tryAcquirePullLock() throws -> FileHandle? {
        try FileManager.default.createDirectory(
            at: dir.url.deletingLastPathComponent(), withIntermediateDirectories: true)
        return try LockFile.tryAcquire(pullLockPath.url, exclusive: true)
    }

    func releasePullLock(_ handle: FileHandle) {
        try? FileManager.default.removeItem(atPath: pullLockPath.path)
        LockFile.release(handle)
    }

    /// Whether the VM is complete and its configuration can be read.
    func isReadable() -> Bool {
        initialized() && !isProvisioning() && (try? loadConfig()) != nil
    }
}

// MARK: - Configuration Management

extension VMDirectory {
    /// Saves the VM configuration to disk
    /// - Parameter config: The configuration to save
    /// - Throws: VMDirectoryError if the save operation fails
    func saveConfig(_ config: VMConfig) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .prettyPrinted
        
        do {
            let data = try encoder.encode(config)
            guard FileManager.default.createFile(atPath: configPath.path, contents: data) else {
                throw VMDirectoryError.fileCreationFailed(configPath.path)
            }
        } catch {
            throw VMDirectoryError.invalidConfigData
        }
    }

    /// Loads the VM configuration from disk
    /// - Returns: The loaded configuration
    /// - Throws: VMDirectoryError if the load operation fails
    func loadConfig() throws -> VMConfig {
        guard let data = FileManager.default.contents(atPath: configPath.path) else {
            throw VMDirectoryError.configNotFound
        }
        
        do {
            let decoder = JSONDecoder()
            return try decoder.decode(VMConfig.self, from: data)
        } catch {
            throw VMDirectoryError.invalidConfigData
        }
    }
}

// MARK: - VNC Session Management

/// Marker written while a VM session is running.
///
/// Legacy markers carry only `url` and `sharedDirectories`; both still decode
/// unchanged, and a VNC-backed session still encodes exactly those two fields.
/// A VNC-disabled session has no URL, so it omits `url` and instead records the
/// owning `lume run` process, which `get`/`list` verify against the run lock. Older Lume binaries fail to decode that marker and therefore
/// report the VM as stopped instead of acting on stale information.
struct VNCSession: Codable {
    let url: String?
    let sharedDirectories: [SharedDirectory]?
    /// Absent on legacy markers, which always described a VNC-backed session.
    let vncEnabled: Bool?
    /// PID of the owning `lume run` process. Written only for VNC-disabled
    /// sessions, which have no listening port to probe for liveness.
    let pid: Int32?
    /// Unix timestamp of when the session started.
    let startedAt: Double?

    /// A marker without `vncEnabled` predates the policy and described VNC.
    var isVNCEnabled: Bool { vncEnabled ?? true }

    init(
        url: String?,
        sharedDirectories: [SharedDirectory]? = nil,
        vncEnabled: Bool? = nil,
        pid: Int32? = nil,
        startedAt: Double? = nil
    ) {
        self.url = url
        self.sharedDirectories = sharedDirectories
        self.vncEnabled = vncEnabled
        self.pid = pid
        self.startedAt = startedAt
    }

    /// Marker for a run started with `--vnc disabled`.
    static func vncDisabled(
        pid: Int32,
        startedAt: Double,
        sharedDirectories: [SharedDirectory]? = nil
    ) -> VNCSession {
        VNCSession(
            url: nil,
            sharedDirectories: sharedDirectories,
            vncEnabled: false,
            pid: pid,
            startedAt: startedAt
        )
    }
}

extension VMDirectory {
    /// Saves VNC session information to disk
    /// - Parameters:
    ///   - session: The VNC session to save
    ///   - sharedDirectories: Optional array of shared directories to save with the session
    /// - Throws: VMDirectoryError if the save operation fails
    func saveSession(_ session: VNCSession) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .prettyPrinted
        
        do {
            // The session URL holds the VNC password.
            try PrivateFile.write(try encoder.encode(session), to: sessionsPath.url)
        } catch {
            throw VMDirectoryError.invalidSessionData
        }
    }
    
    /// Loads the VNC session information from disk
    /// - Returns: The loaded VNC session
    /// - Throws: VMDirectoryError if the load operation fails
    func loadSession() throws -> VNCSession {
        guard let data = FileManager.default.contents(atPath: sessionsPath.path) else {
            throw VMDirectoryError.sessionNotFound
        }
        
        do {
            let decoder = JSONDecoder()
            return try decoder.decode(VNCSession.self, from: data)
        } catch {
            throw VMDirectoryError.invalidSessionData
        }
    }
    
    /// Removes the VNC session information from disk
    func clearSession() {
        try? FileManager.default.removeItem(atPath: sessionsPath.path)
    }
}

// MARK: - Provisioning Marker Management

/// Represents the provisioning state of a VM during long-running operations
struct ProvisioningMarker: Codable {
    /// The type of operation being performed (e.g., "ipsw_install", "unattended_setup")
    let operation: String
    /// When the provisioning started (Unix timestamp)
    let startedAt: Double
    
    init(operation: String) {
        self.operation = operation
        self.startedAt = Date().timeIntervalSince1970
    }
    
    /// Returns true if provisioning started more than the specified hours ago
    func isStale(hours: Double = 8.0) -> Bool {
        let elapsed = Date().timeIntervalSince1970 - startedAt
        return elapsed > (hours * 3600)
    }
}

extension VMDirectory {
    /// Saves a provisioning marker to indicate the VM is being created/configured
    /// - Parameter marker: The provisioning marker containing operation type
    /// - Throws: VMDirectoryError if the save operation fails
    func saveProvisioningMarker(_ marker: ProvisioningMarker) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .prettyPrinted

        do {
            let data = try encoder.encode(marker)
            guard FileManager.default.createFile(atPath: provisioningPath.path, contents: data) else {
                throw VMDirectoryError.fileCreationFailed(provisioningPath.path)
            }
        } catch {
            throw VMDirectoryError.fileCreationFailed(provisioningPath.path)
        }
    }

    /// Loads the provisioning marker if it exists
    /// - Returns: The provisioning marker, or nil if not in provisioning state
    func loadProvisioningMarker() -> ProvisioningMarker? {
        guard let data = FileManager.default.contents(atPath: provisioningPath.path) else {
            return nil
        }
        return try? JSONDecoder().decode(ProvisioningMarker.self, from: data)
    }

    /// Removes the provisioning marker after creation completes
    func clearProvisioningMarker() {
        try? FileManager.default.removeItem(atPath: provisioningPath.path)
    }

    /// Checks if the VM is currently being provisioned
    func isProvisioning() -> Bool {
        provisioningPath.exists()
    }
}

// MARK: - CustomStringConvertible
extension VMDirectory: CustomStringConvertible {
    var description: String {
        "VMDirectory(path: \(dir.path))"
    }
}

extension VMDirectory {
    func delete() throws {
        try VMStorage.remove(self)
    }

    /// Throws when a run or a resize uses this VM. Call it with the resize
    /// guard held exclusively to rely on the answer.
    func requireUnused(running: Error? = nil) throws {
        if hasResizeMarker() { throw DiskResizeError.resizeInProgress(name) }
        if heldRunLock() != nil { throw running ?? DiskResizeError.vmRunning(name) }
    }

    /// Moves the finished VM at `staged` here. An existing VM is replaced only
    /// with `replacing`, and never while it runs.
    func install(_ staged: URL, replacing: Bool) throws {
        guard let resizeGuard = try tryAcquireResizeGuard(exclusive: true) else {
            throw contentionError()
        }
        defer { LockFile.release(resizeGuard) }
        let existing = replacing ? try VMStorage.identity(of: self) : nil
        if existing != nil { try requireUnused() }
        try VMStorage.install(staged, at: self, replacing: existing)
    }
}

// MARK: - Lightweight VM Details

extension VMDirectory {
    /// Get disk size information without loading the full VM
    func getDiskSize() -> DiskSize {
        do {
            let resourceValues = try diskPath.url.resourceValues(forKeys: [
                .totalFileAllocatedSizeKey,
                .totalFileSizeKey,
            ])

            if let allocated = resourceValues.totalFileAllocatedSize,
               let total = resourceValues.totalFileSize {
                return DiskSize(allocated: UInt64(allocated), total: UInt64(total))
            }
        } catch {
            // Fallback to config value
        }

        // Try to get from config as fallback
        if let config = try? loadConfig() {
            return DiskSize(allocated: 0, total: config.diskSize ?? 0)
        }

        return DiskSize(allocated: 0, total: 0)
    }

    /// Creation time of the VM directory as seconds since the Unix epoch, or nil
    /// when the underlying filesystem does not report a valid creation date.
    func creationTimestamp() -> Double? {
        // Build a fresh URL so Foundation's per-URL resource cache cannot hide updates.
        let url = URL(fileURLWithPath: dir.path)
        guard let created = try? url.resourceValues(forKeys: [.creationDateKey]).creationDate else {
            return nil
        }
        let seconds = created.timeIntervalSince1970
        return seconds.isFinite && seconds > 0 ? seconds : nil
    }

    /// Build VMDetails directly without instantiating a full VM object
    /// This is much faster for listing VMs since it avoids:
    /// - Creating ImageLoader instances
    /// - Initializing virtualization services
    /// - Building the full VM object graph
    ///
    /// - Parameters:
    ///   - locationName: The storage location name for this VM
    ///   - status: The VM status ("running", "stopped", or "provisioning")
    ///   - provisioningOperation: Optional operation type if status is "provisioning"
    ///   - vncUrl: Optional VNC URL if running
    ///   - ipAddress: Optional IP address if running
    ///   - sshAvailable: Optional SSH availability status
    /// - Returns: VMDetails or nil if config cannot be loaded
    func getDetails(
        locationName: String,
        status: String,
        provisioningOperation: String? = nil,
        vncUrl: String?,
        ipAddress: String?,
        sshAvailable: Bool? = nil,
        downloadProgress: Double? = nil
    ) -> VMDetails? {
        guard let config = try? loadConfig() else {
            return nil
        }
        let vsockSession = status == "running" ? loadVsockSession() : nil

        return VMDetails(
            name: name,
            os: config.os,
            cpuCount: config.cpuCount ?? 0,
            memorySize: config.memorySize ?? 0,
            diskSize: getDiskSize(),
            display: config.display.string,
            status: status,
            provisioningOperation: provisioningOperation,
            vncUrl: vncUrl,
            ipAddress: ipAddress,
            sshAvailable: sshAvailable,
            locationName: locationName,
            sharedDirectories: nil,
            networkMode: config.networkMode.description,
            downloadProgress: downloadProgress,
            machineIdentifier: config.machineIdentifier?.base64EncodedString(),
            macAddress: config.macAddress,
            savedState: hasSavedState(),
            vsock: vsockSession.map { _ in true },
            forwards: vsockSession.flatMap { $0.agent ? $0.forwards : nil },
            createdAt: creationTimestamp()
        )
    }
}
