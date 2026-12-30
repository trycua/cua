import Foundation
import Yams

/// Manages the application settings using a config file
struct LumeSettings: Codable, Sendable {
    var vmLocations: [VMLocation]
    var defaultLocationName: String
    var cacheDirectory: String
    var cachingEnabled: Bool
    var registry: RegistryConfig?
    var telemetryEnabled: Bool

    var defaultLocation: VMLocation? {
        vmLocations.first { $0.name == defaultLocationName }
    }

    // For backward compatibility
    var homeDirectory: String {
        defaultLocation?.path ?? LumeLayout.current.homeSetting
    }

    /// The settings of a Lume that has no settings file yet: VMs and cache in
    /// the layout's home (`~/.lume`, or `~/.lume-local` / `LUME_HOME` for `lume-local`).
    static func defaults(layout: LumeLayout = .current) -> LumeSettings {
        LumeSettings(
            vmLocations: [
                VMLocation(name: "home", path: layout.homeSetting)
            ],
            defaultLocationName: "home",
            cacheDirectory: layout.cacheSetting,
            cachingEnabled: false,
            registry: .defaultConfig,
            telemetryEnabled: true
        )
    }

    static var defaultSettings: LumeSettings { defaults() }

    /// Gets all locations sorted by name
    var sortedLocations: [VMLocation] {
        vmLocations.sorted { $0.name < $1.name }
    }
}

final class SettingsManager: @unchecked Sendable {
    // MARK: - Constants

    private enum Constants {
        static let configFileName = "config.yaml"
    }

    // MARK: - Properties

    static let shared = SettingsManager()
    private let fileManager: FileManager
    private let layoutProvider: @Sendable () -> LumeLayout

    private var layout: LumeLayout { layoutProvider() }

    // The config directory. lume-local keeps its settings in its own home;
    // the released Lume follows the XDG spec, as it always has (`LumeLayout`
    // decides).
    private var configDir: String {
        layout.configDir.path
    }

    // Path to config file
    private var configFilePath: String {
        return "\(configDir)/\(Constants.configFileName)"
    }

    // MARK: - Initialization

    init(
        fileManager: FileManager = .default,
        layout: (@Sendable () -> LumeLayout)? = nil
    ) {
        self.fileManager = fileManager
        self.layoutProvider = layout ?? { LumeLayout.current }
        ensureConfigDirectoryExists()
    }

    // MARK: - Settings Access

    func getSettings() -> LumeSettings {
        var defaultSettings = LumeSettings.defaults(layout: layout)
        do {
            if let settings = try readSettingsFromFile() { return settings }
            return try withSettingsLock {
                // Another process may have written the file meanwhile.
                if let settings = try readSettingsFromFile() { return settings }
                try write(defaultSettings)
                return defaultSettings
            }
        } catch let error as SettingsError {
            // The file stays as it is, for its owner to repair. It may turn
            // telemetry off, so nothing is sent until it can be read.
            Logger.error(error.localizedDescription)
            defaultSettings.telemetryEnabled = false
            return defaultSettings
        } catch {
            // The defaults could not be saved.
            return defaultSettings
        }
    }

    /// Changes the settings in the file as one step, so that changes other
    /// processes make at the same time are not lost. This is the only way to
    /// save settings: ones read earlier can be out of date. `change` must not
    /// wait for input, as every other Lume process waits for it.
    @discardableResult
    func update<T>(_ change: (inout LumeSettings) throws -> T) throws -> T {
        try withSettingsLock {
            var settings = try readSettingsFromFile() ?? LumeSettings.defaults(layout: layout)
            let result = try change(&settings)
            try write(settings)
            return result
        }
    }

    /// Runs `body` while no other thread or process changes the settings. The
    /// lock is on the directory, because every write replaces the file. It is
    /// not reentrant.
    private func withSettingsLock<T>(_ body: () throws -> T) throws -> T {
        try fileManager.createDirectory(atPath: configDir, withIntermediateDirectories: true)
        let descriptor = open(configDir, O_RDONLY | O_DIRECTORY | O_CLOEXEC)
        guard descriptor >= 0 else { throw Self.posixError(configDir) }
        defer { close(descriptor) }
        while flock(descriptor, LOCK_EX) != 0 {
            guard errno == EINTR else { throw Self.posixError(configDir) }
        }
        return try body()
    }

    private static func posixError(_ path: String) -> Error {
        NSError(domain: NSPOSIXErrorDomain, code: Int(errno), userInfo: [NSFilePathErrorKey: path])
    }

    /// Writes the settings file. It can hold the registry's API key, so only
    /// this user can read it. A file that cannot be read is never overwritten.
    private func write(_ settings: LumeSettings) throws {
        let current = try readSettingsFromFile()
        if let gcs = settings.registry?.gcs, gcs != current?.registry?.gcs {
            try gcs.requireSecureEndpoint()
        }
        // Written where a link the user put there leads, so the link stays.
        try PrivateFile.write(
            Data(Self.yaml(for: settings).utf8),
            to: URL(fileURLWithPath: configFilePath).resolvingSymlinksInPath())
    }

    /// The settings file's text. Other Cua tools read it line by line, so its
    /// layout stays: one key per line, strings in double quotes.
    private static func yaml(for settings: LumeSettings) -> String {
        var yamlContent = "# Lume Configuration\n\n"

        yamlContent += "defaultLocationName: \(quoted(settings.defaultLocationName))\n"
        yamlContent += "cacheDirectory: \(quoted(settings.cacheDirectory))\n"
        yamlContent += "cachingEnabled: \(settings.cachingEnabled)\n"
        yamlContent += "telemetryEnabled: \(settings.telemetryEnabled)\n"

        yamlContent += "\n# VM Locations\nvmLocations:\n"
        for location in settings.vmLocations {
            yamlContent += "  - name: \(quoted(location.name))\n"
            yamlContent += "    path: \(quoted(location.path))\n"
        }

        if let registry = settings.registry {
            yamlContent += "\n# Registry Configuration\nregistry:\n"
            yamlContent += "  type: \(quoted(registry.type.rawValue))\n"
            yamlContent += "  ghcr:\n"
            yamlContent += "    registry: \(quoted(registry.ghcr.registry))\n"
            yamlContent += "    organization: \(quoted(registry.ghcr.organization))\n"
            if let gcs = registry.gcs {
                yamlContent += "  gcs:\n"
                yamlContent += "    apiUrl: \(quoted(gcs.apiUrl))\n"
                yamlContent += "    apiKey: \(quoted(gcs.apiKey))\n"
            }
        }
        return yamlContent
    }

    /// `value` as a double-quoted YAML scalar on one line. A JSON string is one.
    private static func quoted(_ value: String) -> String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .withoutEscapingSlashes
        // A Swift string always encodes.
        return String(decoding: (try? encoder.encode(value)) ?? Data("\"\"".utf8), as: UTF8.self)
    }

    // MARK: - VM Location Management

    func addLocation(_ location: VMLocation) throws {
        // Validate location name (alphanumeric, dash, underscore)
        guard location.name.wholeMatch(of: /[a-zA-Z0-9_-]+/) != nil else {
            throw VMLocationError.invalidLocationName(name: location.name)
        }
        // `Home` keeps VMs in this one in the temporary directory.
        guard location.name != "ephemeral" else {
            throw VMLocationError.reservedLocationName(name: location.name)
        }
        let location = VMLocation(name: location.name, path: Self.absolute(location.path))

        try update { settings in
            if settings.vmLocations.contains(where: { $0.name == location.name }) {
                throw VMLocationError.duplicateLocationName(name: location.name)
            }
            try location.validate()
            settings.vmLocations.append(location)
        }
    }

    func removeLocation(name: String) throws {
        try update { settings in
            guard settings.vmLocations.contains(where: { $0.name == name }) else {
                throw VMLocationError.locationNotFound(name: name)
            }
            if name == settings.defaultLocationName {
                throw VMLocationError.defaultLocationCannotBeRemoved(name: name)
            }
            settings.vmLocations.removeAll(where: { $0.name == name })
        }
    }

    func setDefaultLocation(name: String) throws {
        try update { settings in
            guard settings.vmLocations.contains(where: { $0.name == name }) else {
                throw VMLocationError.locationNotFound(name: name)
            }
            settings.defaultLocationName = name
        }
    }

    /// `path` as given, unless it is relative: the settings are read by
    /// processes with other working directories.
    private static func absolute(_ path: String) -> String {
        let expanded = (path as NSString).expandingTildeInPath
        guard !expanded.isEmpty, !expanded.hasPrefix("/") else { return path }
        return URL(fileURLWithPath: expanded).standardizedFileURL.path(percentEncoded: false)
    }

    func getLocation(name: String) throws -> VMLocation {
        let settings = getSettings()

        if let location = settings.vmLocations.first(where: { $0.name == name }) {
            return location
        }

        throw VMLocationError.locationNotFound(name: name)
    }

    // MARK: - Legacy Home Directory Compatibility

    /// Makes `path` the "home" location, and that the default one.
    func setHomeDirectory(path: String) throws {
        let home = VMLocation(name: "home", path: Self.absolute(path))
        try update { settings in
            try home.validate()
            if let index = settings.vmLocations.firstIndex(where: { $0.name == home.name }) {
                settings.vmLocations[index] = home
            } else {
                settings.vmLocations.append(home)
            }
            settings.defaultLocationName = home.name
        }
    }

    // MARK: - Cache Directory Management

    func setCacheDirectory(path: String) throws {
        let path = Self.absolute(path)

        // Validate path
        let expandedPath = (path as NSString).expandingTildeInPath
        var isDir: ObjCBool = false

        // If directory exists, check if it's writable
        if fileManager.fileExists(atPath: expandedPath, isDirectory: &isDir) {
            if !isDir.boolValue {
                throw SettingsError.notADirectory(path: expandedPath)
            }

            if !fileManager.isWritableFile(atPath: expandedPath) {
                throw SettingsError.directoryNotWritable(path: expandedPath)
            }
        } else {
            // Try to create the directory
            do {
                try fileManager.createDirectory(
                    atPath: expandedPath,
                    withIntermediateDirectories: true
                )
            } catch {
                throw SettingsError.directoryCreationFailed(path: expandedPath, error: error)
            }
        }

        // Update settings
        try update { $0.cacheDirectory = path }
    }

    func getCacheDirectory() -> String {
        return getSettings().cacheDirectory
    }

    func setCachingEnabled(_ enabled: Bool) throws {
        try update { $0.cachingEnabled = enabled }
    }

    func isCachingEnabled() -> Bool {
        return getSettings().cachingEnabled
    }

    // MARK: - Registry Management

    func setRegistryType(_ type: RegistryType) throws {
        try updateRegistry { $0.type = type }
    }

    /// Changes what is given and keeps the rest. Returns what is saved.
    func setGHCR(registry: String?, organization: String?) throws -> GHCRConfig {
        // What a pull or push would refuse must not be saved.
        if let registry {
            do { _ = try RegistryURL.registry(registry) } catch {
                throw SettingsError.invalidRegistryHost(registry)
            }
        }
        if let organization { try OCIReference.validateRepository(organization) }
        return try updateRegistry { config in
            if let registry { config.ghcr.registry = registry }
            if let organization { config.ghcr.organization = organization }
            return config.ghcr
        }
    }

    /// Changes what is given and keeps the rest. Returns what is saved.
    func setGCS(apiUrl: String?, apiKey: String?) throws -> GCSConfig {
        try updateRegistry { config in
            var gcs = config.gcs ?? GCSConfig(apiUrl: "", apiKey: "")
            if let apiUrl { gcs.apiUrl = apiUrl }
            if let apiKey { gcs.apiKey = apiKey }
            try gcs.requireSecureEndpoint()
            guard !gcs.apiKey.isEmpty else { throw RegistryConfigError.missingApiKey }
            config.gcs = gcs
            return gcs
        }
    }

    private func updateRegistry<T>(_ change: (inout RegistryConfig) throws -> T) throws -> T {
        try update { settings in
            var registry = settings.registry ?? .defaultConfig
            let result = try change(&registry)
            settings.registry = registry
            return result
        }
    }

    // MARK: - Telemetry Management

    func setTelemetryEnabled(_ enabled: Bool) throws {
        try update { $0.telemetryEnabled = enabled }
    }

    func isTelemetryEnabled() -> Bool {
        return getSettings().telemetryEnabled
    }

    // MARK: - Private Helpers

    private func ensureConfigDirectoryExists() {
        try? fileManager.createDirectory(atPath: configDir, withIntermediateDirectories: true)
    }

    /// The settings in the file, or nil when there is no file.
    private func readSettingsFromFile() throws -> LumeSettings? {
        guard fileExists(at: configFilePath) else { return nil }
        makeFilePrivate()
        do {
            let text = try String(contentsOf: URL(fileURLWithPath: configFilePath), encoding: .utf8)
            // Lume used to write strings unescaped, which is not always YAML.
            return try (try? parseYamlSettings(text))
                ?? parseYamlSettings(Self.escapingUnescapedStrings(in: text))
        } catch {
            // The parser's own message quotes the file, which can hold the API key.
            throw SettingsError.unreadable(path: configFilePath)
        }
    }

    /// Rewrites each `key: "value"` line so that `value` stands for itself.
    private static func escapingUnescapedStrings(in text: String) -> String {
        text.split(separator: "\n", omittingEmptySubsequences: false).map { line in
            guard let open = line.range(of: ": \""), line.hasSuffix("\""),
                open.upperBound < line.endIndex
            else { return String(line) }
            let value = line[open.upperBound..<line.index(before: line.endIndex)]
            return line[..<open.lowerBound] + ": " + quoted(String(value))
        }.joined(separator: "\n")
    }

    /// Lume used to write the file with the default permissions.
    private func makeFilePrivate() {
        var info = stat()
        guard stat(configFilePath, &info) == 0, info.st_uid == getuid(), info.st_mode & 0o077 != 0
        else { return }
        chmod(configFilePath, 0o600)
    }

    /// What a settings file may hold; whatever is missing has a default.
    private struct SettingsFile: Decodable {
        struct Location: Decodable {
            let name: String?
            let path: String?
        }
        struct Registry: Decodable {
            struct GHCR: Decodable {
                let registry: String?
                let organization: String?
            }
            struct GCS: Decodable {
                let apiUrl: String?
                let apiKey: String?
            }
            let type: String?
            let ghcr: GHCR?
            let gcs: GCS?
        }
        var defaultLocationName: String?
        var cacheDirectory: String?
        var cachingEnabled: Bool?
        var telemetryEnabled: Bool?
        var vmLocations: [Location]?
        var registry: Registry?
    }

    private func parseYamlSettings(_ text: String) throws -> LumeSettings {
        let decoder = YAMLDecoder()
        let file: SettingsFile
        if try Yams.compose(yaml: text) == nil {
            file = SettingsFile()  // Empty, or only comments.
        } else {
            file = try decoder.decode(SettingsFile.self, from: text)
        }

        var vmLocations = (file.vmLocations ?? []).compactMap { location -> VMLocation? in
            guard let name = location.name, let path = location.path else { return nil }
            return VMLocation(name: name, path: path)
        }
        // Ensure at least one location exists
        if vmLocations.isEmpty {
            vmLocations.append(VMLocation(name: "home", path: layout.homeSetting))
        }

        var gcs: GCSConfig?
        // Half of it is kept too, or the next change to any setting would erase it.
        if let saved = file.registry?.gcs, saved.apiUrl != nil || saved.apiKey != nil {
            gcs = GCSConfig(apiUrl: saved.apiUrl ?? "", apiKey: saved.apiKey ?? "")
        }
        let ghcr = GHCRConfig.defaultConfig
        return LumeSettings(
            vmLocations: vmLocations,
            defaultLocationName: file.defaultLocationName
                ?? (vmLocations.first { $0.name == "home" } ?? vmLocations[0]).name,
            cacheDirectory: file.cacheDirectory ?? layout.cacheSetting,
            cachingEnabled: file.cachingEnabled ?? false,  // off saves disk space
            registry: RegistryConfig(
                type: file.registry?.type.flatMap(RegistryType.init(rawValue:)) ?? .ghcr,
                ghcr: GHCRConfig(
                    registry: file.registry?.ghcr?.registry ?? ghcr.registry,
                    organization: file.registry?.ghcr?.organization ?? ghcr.organization),
                gcs: gcs),
            telemetryEnabled: file.telemetryEnabled ?? true
        )
    }

    /// Debug information about the current settings, without secrets.
    func debugSettings() -> String {
        var settings = getSettings()

        var output = "Current Settings:\n"
        output += "- Default VM storage: \(settings.defaultLocationName)\n"
        output += "- Cache directory: \(settings.cacheDirectory)\n"
        output += "- VM Locations (\(settings.vmLocations.count)):\n"

        for (i, location) in settings.vmLocations.enumerated() {
            let isDefault = location.name == settings.defaultLocationName
            let defaultMark = isDefault ? " (default)" : ""
            output += "  \(i+1). \(location.name): \(location.path)\(defaultMark)\n"
        }

        // Rendered from the settings: the file's own text could hold a secret anywhere.
        settings.registry?.gcs?.apiKey = "<redacted>"
        output += "\nSettings as YAML (secrets redacted):\n"
        output += Self.yaml(for: settings)

        return output
    }

    private func fileExists(at path: String) -> Bool {
        fileManager.fileExists(atPath: path)
    }
}

// MARK: - Registry Endpoint

extension GCSConfig {
    /// Throws unless requests can reach the API over HTTPS, or it runs on this
    /// Mac: every request carries the API key.
    func requireSecureEndpoint() throws {
        let components = URLComponents(string: apiUrl)
        let host = components?.host?.lowercased() ?? ""
        let isLocal = ["localhost", "127.0.0.1", "::1", "[::1]"].contains(host)
        switch components?.scheme?.lowercased() {
        case "https" where !host.isEmpty: break
        case "http" where isLocal: break
        default: throw SettingsError.insecureEndpoint(url: RegistryURL.redacted(apiUrl))
        }
        _ = try RegistryURL.make(apiUrl)
    }
}

// MARK: - Errors

enum SettingsError: Error, LocalizedError {
    case unreadable(path: String)
    case insecureEndpoint(url: String)
    case invalidRegistryHost(String)
    case notADirectory(path: String)
    case directoryNotWritable(path: String)
    case directoryCreationFailed(path: String, error: Error)

    var errorDescription: String? {
        switch self {
        case .unreadable(let path):
            return "The settings file at \(path) is not readable YAML. It was left unchanged; repair or remove it."
        case .insecureEndpoint(let url):
            return "The registry API URL must start with https://: \(url)"
        case .invalidRegistryHost(let registry):
            return "The registry must be a host such as ghcr.io, without https://: "
                + RegistryURL.redacted(registry).debugDescription
        case .notADirectory(let path):
            return "Path is not a directory: \(path)"
        case .directoryNotWritable(let path):
            return "Directory is not writable: \(path)"
        case .directoryCreationFailed(let path, let error):
            return "Failed to create directory at \(path): \(error.localizedDescription)"
        }
    }
}
