import Darwin
import Foundation
import Testing

@testable import lume

/// Runs the built `lume config`, each time in a process of its own, on a
/// settings file in a temporary home.
struct ConfigCommandTests {
    private final class Folder {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-config-\(UUID().uuidString)")
        deinit { try? FileManager.default.removeItem(at: url) }
    }

    private struct Command {
        let process: Process
        let output: URL

        /// What the command printed, once it has ended.
        func finish() throws -> (status: Int32, output: String) {
            process.waitUntilExit()
            return (process.terminationStatus, try String(contentsOf: output, encoding: .utf8))
        }
    }

    private let folder = Folder()
    private var directory: URL { folder.url.appendingPathComponent("config/lume") }
    private var file: URL { directory.appendingPathComponent("config.yaml") }

    init() throws {
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        try write(cachingEnabled: false, organization: "trycua", apiKey: "old-key")
    }

    private func write(cachingEnabled: Bool, organization: String, apiKey: String) throws {
        try """
            defaultLocationName: "home"
            cacheDirectory: "/cache"
            cachingEnabled: \(cachingEnabled)
            telemetryEnabled: false
            vmLocations:
              - name: "home"
                path: "/vms"
            registry:
              type: "ghcr"
              ghcr:
                registry: "ghcr.io"
                organization: "\(organization)"
              gcs:
                apiUrl: "https://old.example.com"
                apiKey: "\(apiKey)"
            """.write(to: file, atomically: true, encoding: .utf8)
    }

    private func settings() -> LumeSettings {
        let folder = folder.url
        return SettingsManager(layout: {
            LumeLayout.resolve(
                channel: .stable,
                environment: ["XDG_CONFIG_HOME": folder.appendingPathComponent("config").path],
                userHome: folder)
        }).getSettings()
    }

    private func start(_ arguments: [String], input: String = "") throws -> Command {
        // The test bundle and the executable are built into one directory.
        let executable = Bundle(for: Folder.self).bundleURL
            .deletingLastPathComponent().appendingPathComponent("lume")
        let output = folder.url.appendingPathComponent(UUID().uuidString)
        let inputFile = output.appendingPathExtension("in")
        try Data().write(to: output)
        try Data(input.utf8).write(to: inputFile)
        let process = Process()
        process.executableURL = executable
        process.arguments = ["config"] + arguments
        process.environment = [
            "HOME": folder.url.path, "CFFIXED_USER_HOME": folder.url.path,
            "XDG_CONFIG_HOME": folder.url.appendingPathComponent("config").path,
            "LUME_TELEMETRY_ENABLED": "false",
        ]
        let handle = try FileHandle(forWritingTo: output)
        process.standardInput = try FileHandle(forReadingFrom: inputFile)
        process.standardOutput = handle
        process.standardError = handle
        try process.run()
        return Command(process: process, output: output)
    }

    private func run(_ arguments: [String], input: String = "") throws -> (status: Int32, output: String) {
        try start(arguments, input: input).finish()
    }

    @Test("a registry command keeps what another process saves while it runs",
          arguments: [
              ["registry", "type", "gcs"],
              ["registry", "ghcr", "--registry", "registry.example.com"],
              ["registry", "gcs", "--api-url", "https://new.example.com"],
          ])
    func keepsChangesMadeMeanwhile(arguments: [String]) async throws {
        // Holds the settings lock as another process would, so that the command
        // has read the file by the time it changes, but has not saved it yet.
        let lock = open(directory.path, O_RDONLY | O_DIRECTORY | O_CLOEXEC)
        try #require(lock >= 0)
        defer { close(lock) }
        try #require(flock(lock, LOCK_EX) == 0)
        let command = try start(arguments)
        try await Task.sleep(for: .seconds(3))
        #expect(command.process.isRunning)
        try write(cachingEnabled: true, organization: "meanwhile", apiKey: "rotated-key")
        try #require(flock(lock, LOCK_UN) == 0)

        let result = try command.finish()
        #expect(result.status == 0, "\(result.output)")
        let saved = settings()
        #expect(saved.cachingEnabled)
        #expect(saved.registry?.ghcr.organization == "meanwhile")
        #expect(saved.registry?.gcs?.apiKey == "rotated-key")
        switch arguments[1] {
        case "type": #expect(saved.registry?.type == .gcs)
        case "ghcr": #expect(saved.registry?.ghcr.registry == "registry.example.com")
        default: #expect(saved.registry?.gcs?.apiUrl == "https://new.example.com")
        }
    }

    @Test("changes that several commands make at the same time are all kept")
    func concurrentCommands() throws {
        let storage = (0..<4).map { index in
            ["storage", "add", "vms-\(index)", folder.url.appendingPathComponent("\(index)").path]
        }
        let commands = try ([
            ["registry", "type", "gcs"],
            ["registry", "ghcr", "--registry", "registry.example.com"],
            ["registry", "ghcr", "--organization", "my-org"],
            ["registry", "gcs", "--api-url", "https://new.example.com"],
            ["registry", "gcs", "--api-key-stdin"],
            ["cache", "enable"],
        ] + storage).map { try start($0, input: "new-key\n") }
        for command in commands {
            let result = try command.finish()
            #expect(result.status == 0, "\(result.output)")
        }
        let saved = settings()
        #expect(saved.registry == RegistryConfig(
            type: .gcs,
            ghcr: GHCRConfig(registry: "registry.example.com", organization: "my-org"),
            gcs: GCSConfig(apiUrl: "https://new.example.com", apiKey: "new-key")))
        #expect(saved.cachingEnabled)
        #expect(saved.vmLocations.count == 5)
        #expect(
            try FileManager.default.attributesOfItem(atPath: file.path)[.posixPermissions] as? Int
                == 0o600)
    }

    @Test("a registry that no pull could use is refused, and nothing changes",
          arguments: [
              ["ghcr", "--organization", ""],
              ["ghcr", "--organization", "../other"],
              ["ghcr", "--organization", "my org"],
              ["ghcr", "--registry", ""],
              ["ghcr", "--registry", "https://ghcr.io"],
              ["ghcr", "--registry", "user@ghcr.io"],
              ["ghcr", "--registry", "ghcr.io:99999"],
              ["gcs", "--api-url", "https://example.com:99999"],
          ])
    func refusesUnusableRegistry(arguments: [String]) throws {
        let before = try Data(contentsOf: file)
        #expect(try run(["registry"] + arguments).status != 0)
        #expect(try Data(contentsOf: file) == before)
    }

    @Test("the API URL is checked before the key is read, and shown without secrets")
    func checksURLBeforeKey() throws {
        let result = try run(
            ["registry", "gcs", "--api-url", "http://user:hunter2@example.com/?token=hunter3",
             "--api-key-stdin"],
            input: "")
        #expect(result.status != 0)
        #expect(result.output.contains("https://"))
        #expect(!result.output.contains("API key is empty"))
        #expect(!result.output.contains("hunter"))
    }

    @Test("half of a registry API in the file survives other changes",
          arguments: ["apiUrl: \"https://example.com\"", "apiKey: \"key\""])
    func keepsHalfConfiguredGCS(line: String) throws {
        try "registry:\n  gcs:\n    \(line)\n".write(to: file, atomically: true, encoding: .utf8)
        let result = try run(["cache", "enable"])
        #expect(result.status == 0, "\(result.output)")
        #expect(try String(contentsOf: file, encoding: .utf8).contains(line))
    }
}
