import Foundation
import Testing

@testable import lume

struct SettingsFileTests {
    private final class Folder {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-settings-\(UUID().uuidString)")
        deinit { try? FileManager.default.removeItem(at: url) }
    }

    private let folder = Folder()
    private let manager: SettingsManager
    private var file: URL { folder.url.appendingPathComponent("config.yaml") }

    init() {
        let home = folder.url
        manager = SettingsManager(layout: {
            LumeLayout.resolve(
                channel: .local, environment: ["LUME_HOME": home.path], userHome: home)
        })
    }

    private func settings(apiKey: String, apiUrl: String = "https://example.com") -> LumeSettings {
        var settings = LumeSettings.defaultSettings
        settings.registry = RegistryConfig(
            type: .gcs, ghcr: .defaultConfig, gcs: GCSConfig(apiUrl: apiUrl, apiKey: apiKey))
        return settings
    }

    private func mode() throws -> Int {
        try #require(
            FileManager.default.attributesOfItem(atPath: file.path)[.posixPermissions] as? Int)
    }

    @Test("only this user can read the file, also when it was written before")
    func privateFile() throws {
        try manager.update { $0 = settings(apiKey: "key") }
        #expect(try mode() == 0o600)
        try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: file.path)
        _ = manager.getSettings()
        #expect(try mode() == 0o600)
        #expect(
            try FileManager.default.contentsOfDirectory(atPath: folder.url.path) == ["config.yaml"])
    }

    @Test("every string survives a round trip and cannot add keys",
          arguments: [
              "plain", "a\"b", "back\\slash", "a: b # c", "line\nbreak\ncachingEnabled: true",
              "\tTab", "\u{e9}\u{1F600}", "'single'", "",
          ])
    func roundTrip(value: String) throws {
        var saved = settings(apiKey: value)
        saved.vmLocations.append(VMLocation(name: "other", path: "/volumes/\(value)"))
        saved.cacheDirectory = value
        try manager.update { $0 = saved }
        let loaded = manager.getSettings()
        #expect(loaded.registry?.gcs?.apiKey == value)
        #expect(loaded.cacheDirectory == value)
        #expect(loaded.vmLocations.last?.path == "/volumes/\(value)")
        #expect(loaded.vmLocations.count == saved.vmLocations.count)
        #expect(!loaded.cachingEnabled)
    }

    @Test("a file with unescaped strings, as Lume used to write them, is still read")
    func olderFile() throws {
        try """
            # Lume Configuration
            defaultLocationName: "home"
            cacheDirectory: "/cache\\dir"
            cachingEnabled: true
            vmLocations:
              - name: "home"
                path: "/vms/a"b"
            """.write(to: file, atomically: true, encoding: .utf8)
        let loaded = manager.getSettings()
        #expect(loaded.cacheDirectory == "/cache\\dir")
        #expect(loaded.vmLocations.map(\.path) == ["/vms/a\"b"])
        #expect(loaded.cachingEnabled)
    }

    @Test("a file that cannot be read is never overwritten, and its text is not repeated")
    func unreadableFile() throws {
        let text = "registry: [apiKey: hunter2\n  : :"
        try text.write(to: file, atomically: true, encoding: .utf8)
        _ = manager.getSettings()
        do {
            try manager.setCachingEnabled(true)
            Issue.record("Expected the change to be refused")
        } catch {
            #expect(error is SettingsError)
            #expect(!"\(error) \(error.localizedDescription)".contains("hunter2"))
        }
        #expect(try String(contentsOf: file, encoding: .utf8) == text)
    }

    @Test("a file that cannot be read sends no telemetry, as it may turn it off")
    func unreadableFileKeepsTelemetryOff() throws {
        try "telemetryEnabled: false\nregistry: [\n  : :".write(
            to: file, atomically: true, encoding: .utf8)
        #expect(!manager.isTelemetryEnabled())
    }

    @Test("changes made at the same time are all kept")
    func concurrentChanges() throws {
        let home = folder.url
        let count = 24
        // One manager each, as separate processes have.
        DispatchQueue.concurrentPerform(iterations: count) { index in
            let manager = SettingsManager(layout: {
                LumeLayout.resolve(
                    channel: .local, environment: ["LUME_HOME": home.path], userHome: home)
            })
            do {
                try manager.addLocation(
                    VMLocation(name: "vms-\(index)", path: home.appendingPathComponent("\(index)").path))
            } catch {
                Issue.record(error)
            }
        }
        let names = manager.getSettings().vmLocations.map(\.name)
        #expect(Swift.Set(names) == Swift.Set((0..<count).map { "vms-\($0)" } + ["home"]))
        #expect(names.count == count + 1)
    }

    @Test("registry changes made at the same time are all kept")
    func concurrentRegistryChanges() throws {
        let home = folder.url
        let changes: [@Sendable (SettingsManager) throws -> Void] = [
            { try $0.setRegistryType(.gcs) },
            { _ = try $0.setGHCR(registry: "registry.example.com", organization: nil) },
            { _ = try $0.setGHCR(registry: nil, organization: "my-org") },
            { _ = try $0.setGCS(apiUrl: "https://new.example.com", apiKey: nil) },
            { _ = try $0.setGCS(apiUrl: nil, apiKey: "new") },
            { try $0.setCachingEnabled(true) },
        ]
        for _ in 0..<10 {
            try manager.update { settings in
                settings = self.settings(apiKey: "old")
                settings.registry?.type = .ghcr
            }
            DispatchQueue.concurrentPerform(iterations: changes.count) { index in
                let manager = SettingsManager(layout: {
                    LumeLayout.resolve(
                        channel: .local, environment: ["LUME_HOME": home.path], userHome: home)
                })
                do { try changes[index](manager) } catch { Issue.record(error) }
            }
            let settings = manager.getSettings()
            #expect(settings.registry == RegistryConfig(
                type: .gcs,
                ghcr: GHCRConfig(registry: "registry.example.com", organization: "my-org"),
                gcs: GCSConfig(apiUrl: "https://new.example.com", apiKey: "new")))
            #expect(settings.cachingEnabled)
        }
    }

    @Test("a registry API without a URL or a key is not saved")
    func incompleteGCS() throws {
        #expect(throws: SettingsError.self) { try manager.setGCS(apiUrl: nil, apiKey: "k") }
        #expect(throws: RegistryConfigError.self) {
            try manager.setGCS(apiUrl: "https://example.com", apiKey: nil)
        }
        #expect(manager.getSettings().registry?.gcs == nil)
    }

    @Test("a location name that means something else, or spans lines, is refused",
          arguments: ["ephemeral", "name\n", "a/b", "", "a b"])
    func locationNames(name: String) throws {
        #expect(throws: VMLocationError.self) {
            try manager.addLocation(VMLocation(name: name, path: folder.url.path))
        }
        #expect(manager.getSettings().vmLocations.map(\.name) == ["home"])
    }

    @Test("relative paths are saved as absolute ones")
    func relativePaths() throws {
        // Leads to the folder from whatever the working directory is.
        let up = String(
            repeating: "../",
            count: URL(fileURLWithPath: FileManager.default.currentDirectoryPath).pathComponents.count)
        let folder = folder.url.resolvingSymlinksInPath().path
        let relative = up + folder.dropFirst()
        try manager.addLocation(VMLocation(name: "vms", path: "\(relative)/vms"))
        try manager.setCacheDirectory(path: "\(relative)/cache")
        let settings = manager.getSettings()
        for path in [try manager.getLocation(name: "vms").path, settings.cacheDirectory] {
            #expect(path.hasPrefix("/"))
            #expect(!path.contains(".."))
            #expect(FileManager.default.fileExists(atPath: path))
        }
    }

    @Test("a new home directory is the default one, whichever was before")
    func homeDirectoryBecomesDefault() throws {
        let other = folder.url.appendingPathComponent("other").path
        let home = folder.url.appendingPathComponent("new-home").path
        try manager.addLocation(VMLocation(name: "other", path: other))
        try manager.setDefaultLocation(name: "other")
        try manager.setHomeDirectory(path: home)
        #expect(manager.getSettings().homeDirectory == home)
        #expect(try manager.getLocation(name: "other").path == other)
    }

    @Test("without a default in the file, a location in it is the default")
    func missingDefault() throws {
        try "vmLocations:\n  - name: \"ssd\"\n    path: \"/ssd\"\n".write(
            to: file, atomically: true, encoding: .utf8)
        #expect(manager.getSettings().defaultLocation?.path == "/ssd")
    }

    @Test("debug output has no secret")
    func debugOutput() throws {
        try manager.update { $0 = settings(apiKey: "hunter2") }
        let handle = try FileHandle(forWritingTo: file)
        try handle.seekToEnd()
        try handle.write(contentsOf: Data("# old key: hunter2\n".utf8))
        try handle.close()
        let output = manager.debugSettings()
        #expect(output.contains("https://example.com"))
        #expect(output.contains("<redacted>"))
        #expect(!output.contains("hunter2"))
    }

    @Test("the registry's API key is only sent over HTTPS, or to this Mac")
    func secureEndpoint() throws {
        for url in ["https://example.com/v1", "HTTPS://example.com", "http://localhost:8080",
                    "http://127.0.0.1:1", "http://[::1]:1"] {
            try GCSConfig(apiUrl: url, apiKey: "k").requireSecureEndpoint()
        }
        for url in ["http://example.com", "http://localhost.example.com", "example.com", "",
                    "https://", "http://localhost@example.com", "ftp://example.com"] {
            #expect(throws: SettingsError.self, "\(url)") {
                try GCSConfig(apiUrl: url, apiKey: "k").requireSecureEndpoint()
            }
            #expect(throws: SettingsError.self, "\(url)") {
                try manager.update { $0 = settings(apiKey: "k", apiUrl: url) }
            }
        }
    }
}
