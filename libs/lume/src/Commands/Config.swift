import ArgumentParser
import Foundation
import Virtualization

struct Config: ParsableCommand {
    static let configuration = CommandConfiguration(
        commandName: "config",
        abstract: "Get or set lume configuration",
        subcommands: [Get.self, Storage.self, Cache.self, Telemetry.self, Registry.self, Network.self],
        defaultSubcommand: Get.self
    )

    // MARK: - Basic Configuration Subcommands

    struct Get: ParsableCommand {
        static let configuration = CommandConfiguration(
            commandName: "get",
            abstract: "Get current configuration"
        )

        func run() throws {
            let controller = LumeController()
            let settings = controller.getSettings()

            // Display default location
            print(
                "Default VM storage: \(settings.defaultLocationName) (\(settings.defaultLocation?.path ?? "not set"))"
            )

            // Display cache directory
            print("Cache directory: \(settings.cacheDirectory)")

            // Display caching enabled status
            print("Caching enabled: \(settings.cachingEnabled)")

            // Display telemetry status
            print("Telemetry enabled: \(settings.telemetryEnabled)")

            // Display registry info
            if let registry = settings.registry {
                print("Registry type: \(registry.type.rawValue)")
                print("Registry: \(registry.ghcr.registry)/\(registry.ghcr.organization)")
            }

            // Display all locations
            if !settings.vmLocations.isEmpty {
                print("\nConfigured VM storage locations:")
                for location in settings.sortedLocations {
                    let isDefault = location.name == settings.defaultLocationName
                    let defaultMark = isDefault ? " (default)" : ""
                    print("  - \(location.name): \(location.path)\(defaultMark)")
                }
            }
        }
    }

    // MARK: - Debug Command

    struct Debug: ParsableCommand {
        static let configuration = CommandConfiguration(
            commandName: "debug",
            abstract: "Output detailed debug information about current configuration",
            shouldDisplay: false
        )

        func run() throws {
            let debugInfo = SettingsManager.shared.debugSettings()
            print(debugInfo)
        }
    }

    // MARK: - Cache Management Subcommands

    struct Cache: ParsableCommand {
        static let configuration = CommandConfiguration(
            commandName: "cache",
            abstract: "Manage image cache settings",
            subcommands: [CacheDir.self, CacheEnable.self, CacheDisable.self, CacheStatus.self],
            defaultSubcommand: CacheStatus.self
        )

        struct CacheStatus: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "status",
                abstract: "Show cache status and directory"
            )

            func run() throws {
                let controller = LumeController()
                let settings = controller.getSettings()
                print("Caching enabled: \(settings.cachingEnabled)")
                print("Cache directory: \(settings.cacheDirectory)")
            }
        }

        struct CacheDir: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "dir",
                abstract: "Get or set cache directory"
            )

            @Argument(help: "Path to cache directory (omit to show current)")
            var path: String?

            func run() throws {
                let controller = LumeController()
                if let path = path {
                    try controller.setCacheDirectory(path: path)
                    print("Cache directory set to: \(path)")
                } else {
                    let cacheDir = controller.getCacheDirectory()
                    print("Cache directory: \(cacheDir)")
                }
            }
        }

        struct CacheEnable: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "enable",
                abstract: "Enable image caching"
            )

            func run() throws {
                let controller = LumeController()
                try controller.setCachingEnabled(true)
                print("Caching enabled")
            }
        }

        struct CacheDisable: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "disable",
                abstract: "Disable image caching"
            )

            func run() throws {
                let controller = LumeController()
                try controller.setCachingEnabled(false)
                print("Caching disabled")
            }
        }
    }

    // MARK: - Storage Management Subcommands

    struct Storage: ParsableCommand {
        static let configuration = CommandConfiguration(
            commandName: "storage",
            abstract: "Manage VM storage locations",
            subcommands: [Add.self, Remove.self, List.self, Default.self]
        )

        struct Add: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "add",
                abstract: "Add a new VM storage location"
            )

            @Argument(help: "Storage name (alphanumeric with dashes/underscores)")
            var name: String

            @Argument(help: "Path to VM storage directory")
            var path: String

            func run() throws {
                let controller = LumeController()
                try controller.addLocation(name: name, path: path)
                print("Added VM storage location: \(name) at \(path)")
            }
        }

        struct Remove: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "remove",
                abstract: "Remove a VM storage location"
            )

            @Argument(help: "Storage name to remove")
            var name: String

            func run() throws {
                let controller = LumeController()
                try controller.removeLocation(name: name)
                print("Removed VM storage location: \(name)")
            }
        }

        struct List: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "list",
                abstract: "List all VM storage locations"
            )

            func run() throws {
                let controller = LumeController()
                let settings = controller.getSettings()

                if settings.vmLocations.isEmpty {
                    print("No VM storage locations configured")
                    return
                }

                print("VM Storage Locations:")
                for location in settings.sortedLocations {
                    let isDefault = location.name == settings.defaultLocationName
                    let defaultMark = isDefault ? " (default)" : ""
                    print("  - \(location.name): \(location.path)\(defaultMark)")
                }
            }
        }

        struct Default: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "default",
                abstract: "Set the default VM storage location"
            )

            @Argument(help: "Storage name to set as default")
            var name: String

            func run() throws {
                let controller = LumeController()
                try controller.setDefaultLocation(name: name)
                print("Set default VM storage location to: \(name)")
            }
        }
    }

    // MARK: - Telemetry Management Subcommands

    struct Telemetry: ParsableCommand {
        static let configuration = CommandConfiguration(
            commandName: "telemetry",
            abstract: "Manage pseudonymous telemetry settings",
            subcommands: [Status.self, Enable.self, Disable.self, ResetID.self],
            defaultSubcommand: Status.self
        )

        struct Status: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "status",
                abstract: "Show current telemetry status"
            )

            func run() throws {
                let status = TelemetryClient.shared.status()

                print("Telemetry enabled: \(status.enabled)")
                print("Effective source: \(status.source)")
                print("Persisted preference: \(status.persistedEnabled)")
                print("Installation ID: \(status.installationIdPresent ? "present (redacted)" : "not created")")

                print("\nTelemetry collects pseudonymous usage data to help improve Lume.")
                print("No prompts, VM/image names, file paths, or VM contents are collected.")
            }
        }

        struct Enable: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "enable",
                abstract: "Enable pseudonymous telemetry"
            )

            func run() throws {
                let controller = LumeController()
                try controller.setTelemetryEnabled(true)
                print("Telemetry enabled")
                print("Thank you for helping improve Lume!")
            }
        }

        struct Disable: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "disable",
                abstract: "Disable pseudonymous telemetry"
            )

            func run() throws {
                let controller = LumeController()
                try controller.setTelemetryEnabled(false)
                print("Telemetry disabled")
            }
        }

        struct ResetID: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "reset-id",
                abstract: "Delete the pseudonymous installation ID and registration markers"
            )

            func run() throws {
                try TelemetryClient.shared.resetInstallationId()
                print("Telemetry installation ID reset")
                print("The enabled/disabled preference was preserved.")
            }
        }
    }

    // MARK: - Registry Management Subcommands

    struct Registry: ParsableCommand {
        static let configuration = CommandConfiguration(
            commandName: "registry",
            abstract: "Manage container registry settings",
            subcommands: [RegistryStatus.self, RegistryType_.self, GHCR.self, GCS.self],
            defaultSubcommand: RegistryStatus.self
        )

        struct RegistryStatus: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "status",
                abstract: "Show current registry configuration"
            )

            func run() throws {
                let controller = LumeController()
                let settings = controller.getSettings()
                let registry = settings.registry ?? .defaultConfig

                print("Registry type: \(registry.type.rawValue)")
                print("")
                print("GHCR configuration:")
                print("  Registry: \(registry.ghcr.registry)")
                print("  Organization: \(registry.ghcr.organization)")

                if let gcs = registry.gcs {
                    print("")
                    print("GCS configuration:")
                    print("  API URL: \(gcs.apiUrl)")
                    print("  API Key: \(GCSAPIKey.status(gcs.apiKey))")
                } else if registry.type == .gcs {
                    print("")
                    print("GCS configuration: not set")
                    print("  Run 'lume config registry gcs --api-url <url> --api-key-stdin' to configure")
                }
            }
        }

        struct RegistryType_: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "type",
                abstract: "Get or set registry type"
            )

            @Argument(help: "Registry type to use (ghcr, gcs). Omit to show current.")
            var type: String?

            func run() throws {
                let settings = SettingsManager.shared.getSettings()

                guard let typeStr = type else {
                    let registry = settings.registry ?? .defaultConfig
                    print("Registry type: \(registry.type.rawValue)")
                    return
                }

                guard let newType = RegistryType(rawValue: typeStr) else {
                    throw ValidationError("Invalid registry type '\(typeStr)'. Valid types: ghcr, gcs")
                }

                var updated = settings
                var registry = updated.registry ?? .defaultConfig
                registry.type = newType
                updated.registry = registry
                try SettingsManager.shared.saveSettings(updated)
                print("Registry type set to: \(newType.rawValue)")
            }
        }

        struct GHCR: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "ghcr",
                abstract: "Configure GitHub Container Registry settings"
            )

            @Option(name: .long, help: "Registry URL (default: ghcr.io)")
            var registry: String?

            @Option(name: .long, help: "Organization/namespace (default: trycua)")
            var organization: String?

            func run() throws {
                let settings = SettingsManager.shared.getSettings()
                let currentRegistry = settings.registry ?? .defaultConfig

                // If no flags, just print current
                if registry == nil && organization == nil {
                    print("GHCR configuration:")
                    print("  Registry: \(currentRegistry.ghcr.registry)")
                    print("  Organization: \(currentRegistry.ghcr.organization)")
                    return
                }

                var updated = settings
                var reg = updated.registry ?? .defaultConfig
                if let registry = registry {
                    reg.ghcr.registry = registry
                }
                if let organization = organization {
                    reg.ghcr.organization = organization
                }
                updated.registry = reg
                try SettingsManager.shared.saveSettings(updated)

                print("GHCR configuration updated:")
                print("  Registry: \(reg.ghcr.registry)")
                print("  Organization: \(reg.ghcr.organization)")
            }
        }

        struct GCS: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "gcs",
                abstract: "Configure GCS registry settings",
                discussion: """
                    Pass the API key with --api-key-stdin: it prompts without echo in a
                    terminal, and otherwise reads the key from standard input.

                      lume config registry gcs --api-url <url> --api-key-stdin < key-file

                    With --api-url, the key can also come from the \(GCSAPIKey.environmentVariable)
                    environment variable. If no key is given or saved, a terminal prompts for it.
                    --api-key is deprecated, because other processes can read it from the
                    command line.
                    """
            )

            @Option(name: .long, help: "API URL for signed URL generation")
            var apiUrl: String?

            @Option(name: .long, help: "API key for authentication (deprecated: visible in process listings; use --api-key-stdin)")
            var apiKey: String?

            // Hidden from the option list only: the generated CLI reference
            // (CommandDocExtractor) does not have it. The discussion covers it.
            @Flag(name: .customLong("api-key-stdin"), help: .hidden)
            var apiKeyStdin: Bool = false

            func validate() throws {
                if apiKey != nil && apiKeyStdin {
                    throw ValidationError("--api-key cannot be combined with --api-key-stdin.")
                }
            }

            func run() throws {
                let settings = SettingsManager.shared.getSettings()
                let currentRegistry = settings.registry ?? .defaultConfig

                // If no flags, just print current
                if apiUrl == nil && apiKey == nil && !apiKeyStdin {
                    if let gcs = currentRegistry.gcs {
                        print("GCS configuration:")
                        print("  API URL: \(gcs.apiUrl)")
                        print("  API Key: \(GCSAPIKey.status(gcs.apiKey))")
                    } else {
                        print("GCS configuration: not set")
                        print("  Use --api-url and --api-key-stdin to configure")
                    }
                    return
                }

                var updated = settings
                var reg = updated.registry ?? .defaultConfig
                let currentGcs = reg.gcs ?? GCSConfig(apiUrl: "", apiKey: "")

                let newApiUrl = apiUrl ?? currentGcs.apiUrl
                if newApiUrl.isEmpty {
                    throw ValidationError("API URL is required. Use --api-url <url>")
                }

                if apiKey != nil {
                    FileHandle.standardError.write(Data((GCSAPIKey.argumentWarning + "\n").utf8))
                }
                let newApiKey = try GCSAPIKey.resolve(
                    argument: apiKey, fromStandardInput: apiKeyStdin, saved: currentGcs.apiKey)

                reg.gcs = GCSConfig(apiUrl: newApiUrl, apiKey: newApiKey)
                updated.registry = reg
                try SettingsManager.shared.saveSettings(updated)

                print("GCS configuration updated:")
                print("  API URL: \(newApiUrl)")
                print("  API Key: \(GCSAPIKey.status(newApiKey))")
            }
        }
    }

    // MARK: - Network Management Subcommands

    struct Network: ParsableCommand {
        static let configuration = CommandConfiguration(
            commandName: "network",
            abstract: "Manage network settings",
            subcommands: [Interfaces.self]
        )

        struct Interfaces: ParsableCommand {
            static let configuration = CommandConfiguration(
                commandName: "interfaces",
                abstract: "List available network interfaces for bridged networking"
            )

            func run() throws {
                let interfaces = VZBridgedNetworkInterface.networkInterfaces

                if interfaces.isEmpty {
                    print("No bridgeable network interfaces found.")
                    print("")
                    print("Note: Bridged networking requires the com.apple.vm.networking entitlement.")
                    return
                }

                print("Available network interfaces for bridged networking:")
                print("")
                for iface in interfaces {
                    let name = iface.localizedDisplayName ?? "Unknown"
                    print("  \(iface.identifier) — \(name)")
                }
                print("")
                print("Usage: lume run <vm-name> --network bridged:\(interfaces.first?.identifier ?? "en0")")
            }
        }
    }
}

// MARK: - GCS API key input

enum GCSAPIKey {
    static let environmentVariable = "LUME_GCS_API_KEY"
    static let argumentWarning =
        "Warning: --api-key is deprecated: other processes can read it from the command line. "
        + "Use --api-key-stdin or \(environmentVariable)."

    /// What commands print in place of the key. Never part of the key itself.
    static func status(_ key: String) -> String {
        key.isEmpty ? "not configured" : "configured"
    }

    /// The key to save: the one asked for on the command line, then the
    /// environment, then the one already saved, then a prompt.
    static func resolve(
        argument: String?,
        fromStandardInput: Bool,
        saved: String,
        environment: [String: String] = ProcessInfo.processInfo.environment,
        standardInput: FileHandle = .standardInput,
        isTerminal: Bool = isatty(STDIN_FILENO) == 1,
        prompt: () throws -> String = promptWithoutEcho
    ) throws -> String {
        if fromStandardInput {
            if isTerminal { return try validated(prompt()) }
            let data = try standardInput.readToEnd() ?? Data()
            return try validated(String(decoding: data, as: UTF8.self))
        }
        if let argument { return try validated(argument) }
        if let value = environment[environmentVariable], !value.isEmpty {
            return try validated(value)
        }
        if !saved.isEmpty { return saved }
        guard isTerminal else {
            throw ValidationError(
                "API key is required. Pipe it to --api-key-stdin or set \(environmentVariable).")
        }
        return try validated(prompt())
    }

    /// Errors must not quote the key: they reach the terminal and logs.
    private static func validated(_ raw: String) throws -> String {
        let key = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !key.isEmpty else { throw ValidationError("The API key is empty.") }
        guard !key.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
            throw ValidationError("The API key must be a single line without control characters.")
        }
        return key
    }

    // Not getpass(), which silently cuts input at 128 characters.
    static func promptWithoutEcho() throws -> String {
        var buffer = [CChar](repeating: 0, count: 4096)
        guard readpassphrase("GCS API key: ", &buffer, buffer.count, RPP_REQUIRE_TTY) != nil else {
            throw ValidationError("Could not read the API key from the terminal.")
        }
        return buffer.withUnsafeBufferPointer { String(cString: $0.baseAddress!) }
    }
}
