import Darwin
import Foundation

/// Manages the application's home directory and virtual machine directories.
/// Responsible for creating, accessing, and validating the application's directory structure.
final class Home {
    // MARK: - Properties

    private let settingsManager: SettingsManager
    private let fileManager: FileManager

    // MARK: - Initialization

    init(
        settingsManager: SettingsManager = SettingsManager.shared,
        fileManager: FileManager = .default
    ) {
        self.settingsManager = settingsManager
        self.fileManager = fileManager
    }

    // MARK: - VM Directory Management

    /// Creates a temporary VM directory with a unique identifier
    /// - Returns: A VMDirectory instance representing the created directory
    /// - Throws: HomeError if directory creation fails
    func createTempVMDirectory() throws -> VMDirectory {
        let uuid = UUID().uuidString
        let tempDir = Path(try getDefaultLocation().expandedPath).directory(uuid)

        Logger.info("Creating temporary directory", metadata: ["path": tempDir.path])

        do {
            try createDirectory(at: tempDir.url)
            return VMDirectory(tempDir)
        } catch {
            throw HomeError.directoryCreationFailed(path: tempDir.path)
        }
    }

    /// Gets a VM directory for a specific VM name and optional location
    ///
    /// - Parameters:
    ///   - name: Name of the VM directory
    ///   - storage: Optional name of the VM location (default: default location)
    /// - Returns: A VMDirectory instance
    /// - Throws: HomeError if location not found
    func getVMDirectory(_ name: String, storage: String? = nil) throws -> VMDirectory {
        // Special case for ephemeral storage using macOS temporary directory
        if let storage = storage, storage == "ephemeral" {
            // Get the current temporary directory
            let tmpDir = ProcessInfo.processInfo.environment["TMPDIR"] ?? "/tmp"
            // Remove trailing slash if present
            let cleanPath = tmpDir.hasSuffix("/") ? String(tmpDir.dropLast()) : tmpDir
            
            // Create the directory if it doesn't exist
            if !fileExists(at: cleanPath) {
                try createVMLocation(at: cleanPath)
            }
            
            let baseDir = Path(cleanPath)
            return try VMStorage.directory(named: name, in: baseDir)
        }

        // Check if storage is a direct path
        if let storage = storage, (storage.contains("/") || storage.contains("\\")) {
            return try VMStorage.directory(named: name, in: Path(storage))
        }

        // Read each time: another Lume process can change the locations.
        let location =
            try storage.map(settingsManager.getLocation(name:)) ?? getDefaultLocation()
        let baseDir = Path(location.expandedPath)
        return try VMStorage.directory(named: name, in: baseDir)
    }
    
    /// Gets a VM directory from a direct file path. Creates nothing: whatever
    /// makes a VM there creates the storage directory too.
    ///
    /// - Parameters:
    ///   - name: Name of the VM directory
    ///   - storagePath: Direct file system path where the VM is located
    /// - Returns: A VMDirectory instance
    /// - Throws: HomeError if path is invalid
    func getVMDirectoryFromPath(_ name: String, storagePath: String) throws -> VMDirectory {
        let baseDir = Path(storagePath)
        guard !baseDir.exists() || isValidDirectory(at: baseDir.path) else {
            throw HomeError.invalidHomeDirectory
        }
        return try VMStorage.directory(named: name, in: baseDir)
    }

    /// Returns all initialized VM directories across all locations
    /// - Returns: An array of VMDirectory instances with location info
    /// - Throws: HomeError if directory access is denied
    func getAllVMDirectories() throws -> [VMDirectoryWithLocation] {
        var results: [VMDirectoryWithLocation] = []

        // Loop through all locations
        let settings = settingsManager.getSettings()

        // Note: We intentionally do NOT scan TMPDIR for ephemeral VMs.
        // Ephemeral VMs are short-lived and should be explicitly managed by the code
        // that creates them, not automatically discovered. Scanning TMPDIR would pick up
        // test leftovers and other temporary directories that happen to look like VMs.

        for location in settings.vmLocations {
            let locationPath = Path(location.expandedPath)

            // Skip non-existent locations
            if !locationPath.exists() {
                continue
            }

            do {
                let allFolders = try fileManager.contentsOfDirectory(
                    at: locationPath.url,
                    includingPropertiesForKeys: nil
                )

                let folders =
                    allFolders
                    .compactMap { url -> VMDirectoryWithLocation? in
                        // Throws for a symbolic link and for content still being staged.
                        guard
                            let dir = try? VMStorage.directory(
                                named: url.lastPathComponent, in: locationPath),
                            dir.initialized()
                        else { return nil }
                        return VMDirectoryWithLocation(
                            directory: dir, locationName: location.name)
                    }

                results.append(contentsOf: folders)
            } catch {
                Logger.error(
                    "Failed to access VM location",
                    metadata: [
                        "location": location.name,
                        "error": error.localizedDescription,
                    ])
                // Continue to next location rather than failing completely
            }
        }

        return results
    }

    /// Clones a VM, and its saved machine state when `includeSavedState`, copy-on-write
    /// where the volume can. macOS disk and auxiliary storage must remain paired because
    /// boot policy state spans both files.
    /// Only the files that make up the VM are copied: what a run, a push or a resize
    /// left in the directory (sessions, owner records, locks, caches, backups) is not.
    /// - Parameters:
    ///   - sourceName: Name of the source VM
    ///   - destName: Name for the destination VM
    ///   - sourceLocation: Optional name of the source location
    ///   - destLocation: Optional name of the destination location
    ///   - prepare: Finishes the copy before it appears at the destination
    /// - Throws: HomeError if the clone operation fails
    func cloneVMDirectory(
        from sourceName: String,
        to destName: String,
        sourceLocation: String? = nil,
        destLocation: String? = nil,
        includeSavedState: Bool = false,
        prepare: (VMDirectory) throws -> Void = { _ in }
    ) throws {
        let sourceDir = try getVMDirectory(sourceName, storage: sourceLocation)
        let destDir = try getVMDirectory(destName, storage: destLocation)

        // Check if destination directory exists at all
        if destDir.exists() {
            throw HomeError.directoryAlreadyExists(path: destDir.dir.path)
        }

        // Built aside and moved into place when complete: a clone that fails
        // leaves nothing at the destination, and never touches a VM there.
        let destURL = try VMStorage.createStaging(for: destDir)
        defer { try? fileManager.removeItem(at: destURL) }

        let staged = VMDirectory(Path(destURL))

        var files = [
            (sourceDir.diskPath, staged.diskPath), (sourceDir.nvramPath, staged.nvramPath),
            (sourceDir.configPath, staged.configPath),
            (sourceDir.manifestDigestPath, staged.manifestDigestPath),
        ]
        // A saved machine state is cloned only when asked for (the clone then
        // keeps the source's MAC address and machine identifier, which the
        // state is bound to), together with its device marker.
        if includeSavedState {
            files += [
                (sourceDir.statePath, staged.statePath),
                (sourceDir.stateVsockPath, staged.stateVsockPath),
            ]
        }
        for (source, destination) in files {
            try cloneVMFile(source, to: destination)
        }
        try prepare(staged)
        try VMStorage.install(destURL, at: destDir)
    }

    /// Copies one file of a VM, if the VM has it (copy-on-write on APFS).
    private func cloneVMFile(_ source: Path, to destination: Path) throws {
        guard let attributes = try? fileManager.attributesOfItem(atPath: source.path) else { return }
        // A copied link would make both VMs write to one file.
        guard attributes[.type] as? FileAttributeType == .typeRegular else {
            throw HomeError.unsupportedVMFile(path: source.path)
        }
        if Darwin.clonefile(source.path, destination.path, 0) == 0 { return }
        Logger.info(
            "clonefile failed, falling back to regular copy",
            metadata: ["file": source.name, "errno": "\(errno)"])
        do {
            try fileManager.copyItem(at: source.url, to: destination.url)
        } catch {
            throw HomeError.directoryCreationFailed(path: destination.path)
        }
    }

    // MARK: - Location Management

    /// Adds a new VM location
    /// - Parameters:
    ///   - name: Location name
    ///   - path: Location path
    /// - Throws: Error if location cannot be added
    func addLocation(name: String, path: String) throws {
        try settingsManager.addLocation(VMLocation(name: name, path: path))
    }

    /// Removes a VM location
    /// - Parameter name: Location name
    /// - Throws: Error if location cannot be removed
    func removeLocation(name: String) throws {
        try settingsManager.removeLocation(name: name)
    }

    /// Sets the default VM location
    /// - Parameter name: Location name
    /// - Throws: Error if location cannot be set as default
    func setDefaultLocation(name: String) throws {
        try settingsManager.setDefaultLocation(name: name)
    }

    /// Makes `path` the "home" location, and that the default one
    func setHomeDirectory(path: String) throws {
        try settingsManager.setHomeDirectory(path: path)
    }

    /// Gets all available VM locations
    /// - Returns: Array of VM locations
    func getLocations() -> [VMLocation] {
        return settingsManager.getSettings().sortedLocations
    }

    /// Gets the default VM location
    /// - Returns: Default VM location
    /// - Throws: VMLocationError when the settings name a default that is not a location
    func getDefaultLocation() throws -> VMLocation {
        let settings = settingsManager.getSettings()
        guard let location = settings.defaultLocation else {
            throw VMLocationError.locationNotFound(name: settings.defaultLocationName)
        }
        return location
    }

    // MARK: - Private Helpers

    private func createVMLocation(at path: String) throws {
        do {
            try fileManager.createDirectory(
                atPath: path,
                withIntermediateDirectories: true
            )
        } catch {
            throw HomeError.directoryCreationFailed(path: path)
        }
    }

    private func createDirectory(at url: URL) throws {
        try fileManager.createDirectory(
            at: url,
            withIntermediateDirectories: true
        )
    }

    private func isValidDirectory(at path: String) -> Bool {
        var isDirectory: ObjCBool = false
        return fileManager.fileExists(atPath: path, isDirectory: &isDirectory)
            && isDirectory.boolValue
            && Path(path).writable()
    }

    private func fileExists(at path: String) -> Bool {
        return fileManager.fileExists(atPath: path)
    }
}

// MARK: - VM Directory with Location

/// Represents a VM directory with its location information
struct VMDirectoryWithLocation {
    let directory: VMDirectory
    let locationName: String
}

// MARK: - Home + CustomStringConvertible

extension Home: CustomStringConvertible {
    var description: String {
        "Home(path: \(settingsManager.getSettings().homeDirectory))"
    }
}
