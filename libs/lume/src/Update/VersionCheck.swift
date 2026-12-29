import Foundation

enum LumeVersionCheck {
    static let releaseTagPrefix = "lume-v"
    static let nightlyReleaseTagPrefix = "nightly-lume-v"
    static let releasesURL = URL(string: "https://api.github.com/repos/trycua/cua/releases?per_page=40")!
    static let defaultInstallScriptURL =
        "https://cua.ai/lume/install.sh"

    private static let cacheRefreshSeconds: TimeInterval = 20 * 60 * 60
    private static let updateCheckEnv = "LUME_UPDATE_CHECK"
    private static let installScriptURLEnv = "LUME_INSTALL_SCRIPT_URL"
    private static var backgroundServicePlistPath: String {
        "Library/LaunchAgents/\(LumeChannel.current.lumeDaemonLabel).plist"
    }

    struct State: Codable {
        let currentVersion: String
        let currentChannel: String?
        let selectedChannel: String?
        let latestVersion: String?
        let updateAvailable: Bool
        let source: String
        let checkedAt: String
        let cacheHit: Bool
        let installCommand: String?
        let releaseNotesURL: String?
        let error: String?

        enum CodingKeys: String, CodingKey {
            case currentVersion
            case currentChannel
            case selectedChannel
            case latestVersion
            case updateAvailable
            case source
            case checkedAt
            case cacheHit
            case installCommand
            case releaseNotesURL
            case error
        }

        func encode(to encoder: Encoder) throws {
            var container = encoder.container(keyedBy: CodingKeys.self)
            try container.encode(currentVersion, forKey: .currentVersion)
            try encodeOptional(currentChannel, into: &container, forKey: .currentChannel)
            try encodeOptional(selectedChannel, into: &container, forKey: .selectedChannel)
            try encodeOptional(latestVersion, into: &container, forKey: .latestVersion)
            try container.encode(updateAvailable, forKey: .updateAvailable)
            try container.encode(source, forKey: .source)
            try container.encode(checkedAt, forKey: .checkedAt)
            try container.encode(cacheHit, forKey: .cacheHit)
            try encodeOptional(installCommand, into: &container, forKey: .installCommand)
            try encodeOptional(releaseNotesURL, into: &container, forKey: .releaseNotesURL)
            try encodeOptional(error, into: &container, forKey: .error)
        }

        private func encodeOptional(
            _ value: String?,
            into container: inout KeyedEncodingContainer<CodingKeys>,
            forKey key: CodingKeys
        ) throws {
            if let value {
                try container.encode(value, forKey: key)
            } else {
                try container.encodeNil(forKey: key)
            }
        }
    }

    struct Cache: Codable {
        var lastCheckedUnix: TimeInterval?
        var latestVersion: String?
        var channel: String?
    }

    static func checkUpdateState(noCache: Bool = false) async -> State {
        guard updateChecksEnabled() else {
            return disabledState()
        }

        let current = Lume.Version.current
        let now = Date()
        let checkedAt = ISO8601DateFormatter().string(from: now)
        let currentChannel = LumeReleaseChannel.current(for: current)
        let selectedChannel: LumeReleaseChannel
        do {
            selectedChannel = try LumeReleaseChannel.selected()
        } catch {
            return State(
                currentVersion: current,
                currentChannel: currentChannel?.rawValue,
                selectedChannel: nil,
                latestVersion: nil,
                updateAvailable: false,
                source: "github_releases",
                checkedAt: checkedAt,
                cacheHit: false,
                installCommand: nil,
                releaseNotesURL: nil,
                error: error.localizedDescription
            )
        }
        let cached = (try? readCache()) ?? Cache(lastCheckedUnix: nil, latestVersion: nil, channel: nil)
        let cacheFresh =
            cached.lastCheckedUnix
            .map { now.timeIntervalSince1970 - $0 < cacheRefreshSeconds } ?? false
        let cacheChannelMatches = (cached.channel ?? "stable") == selectedChannel.rawValue
        let useCache = !noCache && cacheFresh && cacheChannelMatches && cached.latestVersion != nil

        let latest: String?
        let cacheHit: Bool
        let fetchError: String?

        if useCache {
            latest = cached.latestVersion
            cacheHit = true
            fetchError = nil
        } else {
            do {
                let fetched = try await fetchLatestVersion(channel: selectedChannel)
                latest = fetched
                cacheHit = false
                fetchError = nil
                try? writeCache(Cache(
                    lastCheckedUnix: now.timeIntervalSince1970,
                    latestVersion: fetched,
                    channel: selectedChannel.rawValue
                ))
            } catch {
                if cacheChannelMatches, let cachedLatest = cached.latestVersion {
                    latest = cachedLatest
                    cacheHit = true
                    fetchError = nil
                } else {
                    latest = nil
                    cacheHit = false
                    fetchError = error.localizedDescription
                }
            }
        }

        let updateAvailable = latest.map {
            updateIsAvailable(
                latest: $0,
                current: current,
                currentChannel: currentChannel,
                selectedChannel: selectedChannel
            )
        } ?? false
        let prefix = selectedChannel == .nightly ? nightlyReleaseTagPrefix : releaseTagPrefix
        let releaseNotesURL =
            updateAvailable
            ? "https://github.com/trycua/cua/releases/tag/\(prefix)\(latest ?? "")"
            : nil

        return State(
            currentVersion: current,
            currentChannel: currentChannel?.rawValue,
            selectedChannel: selectedChannel.rawValue,
            latestVersion: latest,
            updateAvailable: updateAvailable,
            source: "github_releases",
            checkedAt: checkedAt,
            cacheHit: cacheHit,
            installCommand: updateAvailable ? manualInstallCommand(version: latest) : nil,
            releaseNotesURL: releaseNotesURL,
            error: fetchError
        )
    }

    static func updateChecksEnabled(channel: LumeChannel = .current) -> Bool {
        // lume-local is a source build: there is no release to move it to, and
        // the update path runs the stable installer, which replaces `lume`.
        guard channel.supportsSelfUpdate else { return false }
        guard let value = ProcessInfo.processInfo.environment[updateCheckEnv]?.lowercased() else {
            return true
        }
        return !["0", "false", "no", "off"].contains(value)
    }

    /// Why `updateChecksEnabled()` is false.
    static func updateChecksDisabledReason(channel: LumeChannel = .current) -> String {
        channel.supportsSelfUpdate
            ? "Update checks disabled by LUME_UPDATE_CHECK"
            : "\(channel.lumeBinName) is a source build and has no update feed; "
                + "rebuild it with libs/lume/scripts/install-local.sh"
    }

    static func disabledState() -> State {
        State(
            currentVersion: Lume.Version.current,
            currentChannel: LumeReleaseChannel.current(for: Lume.Version.current)?.rawValue,
            selectedChannel: (try? LumeReleaseChannel.selected())?.rawValue,
            latestVersion: nil,
            updateAvailable: false,
            source: "github_releases",
            checkedAt: ISO8601DateFormatter().string(from: Date()),
            cacheHit: false,
            installCommand: nil,
            releaseNotesURL: nil,
            error: updateChecksDisabledReason()
        )
    }

    static func manualInstallCommand() -> String {
        "curl -fsSL \(installScriptURL()) | bash"
    }

    static func manualInstallCommand(version: String?) -> String {
        guard let version else {
            return manualInstallCommand()
        }
        return "curl -fsSL \(installScriptURL()) | LUME_VERSION=\(version) bash"
    }

    static func installScriptURL() -> String {
        ProcessInfo.processInfo.environment[installScriptURLEnv] ?? defaultInstallScriptURL
    }

    /// Downloads the installer, runs it, and returns only once `lume` reports
    /// `version`. Nothing runs unless the whole script arrived over HTTPS.
    static func applyUpdate(
        version: String,
        environment: [String: String] = ProcessInfo.processInfo.environment,
        scriptURL: String = installScriptURL(),
        temporaryDirectory: URL = FileManager.default.temporaryDirectory,
        download: (_ url: String, _ destination: URL) throws -> Void = downloadInstallScript
    ) throws {
        let directory = try makePrivateDirectory(in: temporaryDirectory)
        defer { try? FileManager.default.removeItem(at: directory) }

        let script = directory.appendingPathComponent("install.sh")
        guard FileManager.default.createFile(
            atPath: script.path, contents: nil, attributes: [.posixPermissions: 0o600]
        ) else {
            throw CocoaError(.fileWriteUnknown)
        }
        try download(scriptURL, script)
        try validateInstallScript(at: script)

        var environment = environment
        environment["LUME_VERSION"] = version
        environment["LUME_INSTALL_CHANNEL"] = "update_apply"
        let homeDirectory = homeDirectory(environment: environment)

        let status = try run(
            "/bin/bash",
            installScriptArguments(scriptPath: script.path, homeDirectory: homeDirectory),
            environment: environment
        )
        guard status == 0 else {
            throw UpdateApplyError.installerFailed(status: status)
        }

        let installed = installedVersion(
            at: installedBinary(environment: environment, homeDirectory: homeDirectory),
            environment: environment
        )
        guard installed == version else {
            throw UpdateApplyError.versionMismatch(expected: version, installed: installed)
        }
    }

    static func installScriptArguments(scriptPath: String, homeDirectory: URL) -> [String] {
        let servicePlist = homeDirectory.appendingPathComponent(backgroundServicePlistPath)
        let preserveService = FileManager.default.fileExists(atPath: servicePlist.path)
        return preserveService ? [scriptPath] : [scriptPath, "--no-background-service"]
    }

    /// curl exits non-zero on HTTP errors and on transfers cut short.
    static func downloadInstallScript(from url: String, to destination: URL) throws {
        let status = try run(
            "/usr/bin/curl",
            [
                "--fail", "--silent", "--show-error", "--location",
                "--proto", "=https", "--proto-redir", "=https", "--tlsv1.2",
                "--retry", "3", "--connect-timeout", "30", "--max-time", "300",
                "--output", destination.path, "--url", url,
            ],
            environment: ProcessInfo.processInfo.environment
        )
        guard status == 0 else {
            throw UpdateApplyError.downloadFailed(url: url, curlStatus: status)
        }
    }

    /// Rejects an empty file, a page that is not a shell script (a captive
    /// portal, say), and a script bash cannot parse to the end.
    static func validateInstallScript(at script: URL) throws {
        let data = try Data(contentsOf: script)
        guard !data.isEmpty else {
            throw UpdateApplyError.invalidInstaller("the downloaded file is empty")
        }
        let firstLine = String(decoding: data.prefix { $0 != UInt8(ascii: "\n") }, as: UTF8.self)
        guard firstLine.range(
            of: #"^#!\s*/\S*(/|/env\s+)(ba)?sh(\s|$)"#, options: .regularExpression
        ) != nil else {
            throw UpdateApplyError.invalidInstaller("the downloaded file is not a shell script")
        }
        guard try run("/bin/bash", ["-n", script.path], environment: [:]) == 0 else {
            throw UpdateApplyError.invalidInstaller("the downloaded script is incomplete or malformed")
        }
    }

    /// Where install.sh puts the `lume` command.
    static func installedBinary(environment: [String: String], homeDirectory: URL) -> URL {
        let directory = environment["INSTALL_DIR"].flatMap { $0.isEmpty ? nil : $0 }
            .map { URL(fileURLWithPath: $0, isDirectory: true) }
            ?? homeDirectory.appendingPathComponent(".local/bin", isDirectory: true)
        return directory.appendingPathComponent("lume")
    }

    /// The version `binary --version` prints, or nil if it does not run.
    static func installedVersion(at binary: URL, environment: [String: String]) -> String? {
        let process = Process()
        process.executableURL = binary
        process.arguments = ["--version"]
        process.environment = environment
        process.standardInput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        let output = Pipe()
        process.standardOutput = output
        guard (try? process.run()) != nil else { return nil }
        let data = output.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        guard process.terminationReason == .exit, process.terminationStatus == 0 else { return nil }
        return String(decoding: data, as: UTF8.self)
            .trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private static func homeDirectory(environment: [String: String]) -> URL {
        environment["HOME"].map { URL(fileURLWithPath: $0, isDirectory: true) }
            ?? FileManager.default.homeDirectoryForCurrentUser
    }

    /// A new directory only this user can enter (mkdtemp creates it 0700).
    private static func makePrivateDirectory(in parent: URL) throws -> URL {
        var template = Array(parent.appendingPathComponent("lume-update.XXXXXX").path.utf8CString)
        guard mkdtemp(&template) != nil else {
            throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
        let path = template.withUnsafeBufferPointer { String(cString: $0.baseAddress!) }
        return URL(fileURLWithPath: path, isDirectory: true)
    }

    private static func run(
        _ executable: String, _ arguments: [String], environment: [String: String]
    ) throws -> Int32 {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: executable)
        process.arguments = arguments
        process.environment = environment
        process.standardInput = FileHandle.nullDevice
        try process.run()
        process.waitUntilExit()
        return process.terminationStatus
    }

    static func isNewer(_ lhs: String, than rhs: String) -> Bool {
        compare(lhs, rhs) == .orderedDescending
    }

    static func updateIsAvailable(
        latest: String,
        current: String,
        currentChannel: LumeReleaseChannel?,
        selectedChannel: LumeReleaseChannel
    ) -> Bool {
        currentChannel.map { $0 != selectedChannel } ?? false || isNewer(latest, than: current)
    }

    static func compare(_ lhs: String, _ rhs: String) -> ComparisonResult {
        let left = parseVersion(lhs)
        let right = parseVersion(rhs)
        for index in 0..<max(left.count, right.count) {
            let l = index < left.count ? left[index] : 0
            let r = index < right.count ? right[index] : 0
            if l < r { return .orderedAscending }
            if l > r { return .orderedDescending }
        }
        return .orderedSame
    }

    private static func fetchLatestVersion(channel: LumeReleaseChannel) async throws -> String {
        var versions: [String] = []

        for page in 1...5 {
            var components = URLComponents(url: releasesURL, resolvingAgainstBaseURL: false)!
            components.queryItems = [
                URLQueryItem(name: "per_page", value: "100"),
                URLQueryItem(name: "page", value: String(page)),
            ]

            guard let url = components.url else {
                throw VersionCheckError.invalidResponse
            }

            var request = URLRequest(url: url)
            request.timeoutInterval = 4
            request.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
            request.setValue("lume/\(Lume.Version.current)", forHTTPHeaderField: "User-Agent")

            let (data, response) = try await URLSession.shared.data(for: request)
            if let http = response as? HTTPURLResponse, !(200..<300).contains(http.statusCode) {
                throw VersionCheckError.httpStatus(http.statusCode)
            }

            guard let releases = try JSONSerialization.jsonObject(with: data) as? [[String: Any]] else {
                throw VersionCheckError.invalidResponse
            }

            versions.append(contentsOf: publishedVersions(from: releases, channel: channel))

            if releases.count < 100 {
                break
            }
        }

        let sortedVersions = versions.sorted { compare($0, $1) == .orderedDescending }

        guard let latest = sortedVersions.first else {
            throw VersionCheckError.noLumeRelease
        }
        return latest
    }

    private static func parseVersion(_ version: String) -> [Int] {
        LumeReleaseChannel.plainVersion(version)
            ?? LumeReleaseChannel.nightlyVersion(version)
            ?? []
    }

    static func publishedStableVersions(from releases: [[String: Any]]) -> [String] {
        publishedVersions(from: releases, channel: .stable)
    }

    static func publishedVersions(
        from releases: [[String: Any]],
        channel: LumeReleaseChannel
    ) -> [String] {
        let prefix = channel == .nightly ? nightlyReleaseTagPrefix : releaseTagPrefix
        return releases.compactMap { release -> String? in
            if release["draft"] as? Bool == true { return nil }
            guard let tag = release["tag_name"] as? String,
                tag.hasPrefix(prefix)
            else { return nil }
            let version = String(tag.dropFirst(prefix.count))
            switch channel {
            case .stable:
                return LumeReleaseChannel.plainVersion(version) != nil ? version : nil
            case .nightly:
                return LumeReleaseChannel.nightlyVersion(version) != nil ? version : nil
            }
        }
    }

    private static func cacheFileURL() -> URL {
        let env = ProcessInfo.processInfo.environment
        let cacheRoot =
            env["XDG_CACHE_HOME"]
            ?? "\(FileManager.default.homeDirectoryForCurrentUser.path)/.cache"
        return URL(fileURLWithPath: cacheRoot).appendingPathComponent("lume/version_check.json")
    }

    private static func readCache() throws -> Cache {
        let url = cacheFileURL()
        let data = try Data(contentsOf: url)
        return try JSONDecoder().decode(Cache.self, from: data)
    }

    private static func writeCache(_ cache: Cache) throws {
        let url = cacheFileURL()
        try FileManager.default.createDirectory(
            at: url.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let data = try encoder.encode(cache)
        try data.write(to: url, options: .atomic)
    }
}

enum VersionCheckError: Error, CustomStringConvertible, LocalizedError {
    case httpStatus(Int)
    case invalidResponse
    case noLumeRelease

    var description: String {
        switch self {
        case .httpStatus(let status):
            return "GitHub releases request failed with HTTP \(status)"
        case .invalidResponse:
            return "GitHub releases response was not valid JSON"
        case .noLumeRelease:
            return "No lume-v* release was found"
        }
    }

    var errorDescription: String? {
        description
    }
}

enum UpdateApplyError: Error, Equatable, CustomStringConvertible, LocalizedError {
    case downloadFailed(url: String, curlStatus: Int32)
    case invalidInstaller(String)
    case installerFailed(status: Int32)
    case versionMismatch(expected: String, installed: String?)

    var description: String {
        switch self {
        case .downloadFailed(let url, let status):
            return "Could not download the installer from \(url) (curl exit status \(status)). Nothing was installed."
        case .invalidInstaller(let reason):
            return "Refusing to run the installer: \(reason). Nothing was installed."
        case .installerFailed(let status):
            return "Installer failed with exit status \(status)."
        case .versionMismatch(let expected, let installed):
            return "The installer finished, but lume \(expected) is not installed "
                + "(found \(installed ?? "no working lume"))."
        }
    }

    var errorDescription: String? {
        description
    }

    var exitStatus: Int32 {
        if case .installerFailed(let status) = self { return status }
        return 1
    }

    /// One of the values the telemetry schema allows.
    var telemetryFailureClass: String {
        switch self {
        case .downloadFailed, .invalidInstaller: return "installer_launch"
        case .installerFailed: return "installer_exit"
        case .versionMismatch: return "unknown"
        }
    }
}
