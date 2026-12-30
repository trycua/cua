import Foundation

/// Which Lume this process is: the released one, or the source build that
/// `scripts/install-local.sh` installs beside it as `lume-local`.
///
/// The two never share a file, launchd label, port or log. Every name that
/// differs lives here, so nothing else hard-codes `.lume` or `7777`. The
/// accessors carry the same names as the `lume_*` methods of `CuaChannel`
/// (`libs/cua/crates/cua-home/src/channel.rs`), which is how Cua Spaces picks
/// the Lume that belongs to its own channel.
///
/// | | Stable | Local |
/// |---|---|---|
/// | binary | `lume` | `lume-local` |
/// | LaunchAgent | `com.trycua.lume_daemon` | `com.trycua.lume_daemon.local` |
/// | port | 7777 | 7787 |
/// | home and VMs | `~/.lume` | `~/.lume-local` |
///
/// The channel is the name the binary runs under, like `cua-driver-local`: a
/// process named `lume-local` is Local, anything else is Stable. Explicit
/// flags and `LUME_HOME` always win over the channel's defaults; see
/// `LumeLayout`.
enum LumeChannel: String, CaseIterable, Sendable {
    case stable
    case local

    /// The binary name that selects `.local`.
    static let localBinName = "lume-local"

    // MARK: - Names

    /// The Lume binary's file name: `lume` or `lume-local`.
    var lumeBinName: String {
        switch self {
        case .stable: return "lume"
        case .local: return Self.localBinName
        }
    }

    /// The Lume server's port.
    var lumePort: UInt16 {
        switch self {
        case .stable: return 7777
        case .local: return 7787
        }
    }

    /// The Lume server's URL (`LUME_API`'s default).
    var lumeAPI: String {
        "http://127.0.0.1:\(lumePort)"
    }

    /// The name of the directory under the user's home that holds Lume's
    /// VMs and state: `.lume` or `.lume-local`.
    var lumeDirName: String {
        switch self {
        case .stable: return ".lume"
        case .local: return ".lume-local"
        }
    }

    /// Where Lume keeps its VMs by default: `~/.lume` or `~/.lume-local`.
    func lumeDir(userHome: URL = FileManager.default.homeDirectoryForCurrentUser) -> URL {
        userHome.appendingPathComponent(lumeDirName, isDirectory: true)
    }

    /// The launchd label of the Lume daemon.
    var lumeDaemonLabel: String {
        switch self {
        case .stable: return "com.trycua.lume_daemon"
        case .local: return "com.trycua.lume_daemon.local"
        }
    }

    /// The environment variable that moves the Local daemon's logs. The
    /// installer sets it (in the LaunchAgent and in the `lume-local` command)
    /// when the logs go somewhere other than `~/Library/Logs/lume-local`.
    /// Stable ignores it.
    static let localLogDirVariable = "LUME_LOCAL_LOG_DIR"

    /// The directory the daemon's LaunchAgent writes its logs in, and where
    /// `logs` and the logs API read them: the user-private
    /// `~/Library/Logs/lume` for Stable, and `~/Library/Logs/lume-local` for
    /// Local (or the absolute `LUME_LOCAL_LOG_DIR` when set).
    func lumeDaemonLogDir(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        userHome: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> String {
        guard self == .local,
            let dir = environment[Self.localLogDirVariable],
            dir.hasPrefix("/")
        else { return lumeLogDir(userHome: userHome).path }
        return URL(fileURLWithPath: dir, isDirectory: true).standardizedFileURL.path
    }

    /// The daemon's stdout log, as written by its LaunchAgent.
    func lumeDaemonLogPath(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        userHome: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> String {
        let name = self == .stable ? "lume_daemon.log" : "lume_daemon.local.log"
        return "\(lumeDaemonLogDir(environment: environment, userHome: userHome))/\(name)"
    }

    /// The daemon's stderr log, as written by its LaunchAgent.
    func lumeDaemonErrorLogPath(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        userHome: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> String {
        let name = self == .stable ? "lume_daemon.error.log" : "lume_daemon.local.error.log"
        return "\(lumeDaemonLogDir(environment: environment, userHome: userHome))/\(name)"
    }

    /// Where `run --detach` writes `<vm>.log` by default:
    /// `~/Library/Logs/lume` or `~/Library/Logs/lume-local`.
    func lumeLogDir(
        userHome: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> URL {
        userHome.appendingPathComponent("Library/Logs", isDirectory: true)
            .appendingPathComponent(self == .stable ? "lume" : "lume-local", isDirectory: true)
    }

    /// Whether this Lume can update itself. A source build has no release to
    /// update to, and the update path runs the stable installer, which would
    /// replace the stable Lume.
    var supportsSelfUpdate: Bool {
        self == .stable
    }

    // MARK: - Resolution

    /// The channel of this process.
    static var current: LumeChannel {
        resolve(executablePaths: ownExecutablePaths())
    }

    /// The channel for a process known by `executablePaths`: Local when any of
    /// them is `lume-local` (or inside `lume-local.app`), else Stable.
    static func resolve(executablePaths: [String]) -> LumeChannel {
        executablePaths.contains(where: pathIsLocal) ? .local : .stable
    }

    /// Whether `path` names the Local binary.
    static func pathIsLocal(_ path: String) -> Bool {
        let url = URL(fileURLWithPath: path)
        if url.lastPathComponent == localBinName { return true }
        return url.pathComponents.contains("\(localBinName).app")
    }

    /// The paths this process is known by: `argv[0]` (which keeps the name a
    /// symlink was started under), the executable the system reports, and that
    /// path with symlinks resolved.
    static func ownExecutablePaths() -> [String] {
        var paths: [String] = []
        if let argv0 = CommandLine.arguments.first, !argv0.isEmpty {
            paths.append(argv0)
        }
        if let executable = Bundle.main.executablePath {
            paths.append(executable)
            paths.append(URL(fileURLWithPath: executable).resolvingSymlinksInPath().path)
        }
        return paths
    }
}

/// Where this Lume keeps its files.
///
/// **Stable** keeps them where it always has: VMs and cache in `~/.lume`, the
/// settings file in `$XDG_CONFIG_HOME/lume` (else `~/.config/lume`), and the
/// release-channel file in `$LUME_HOME` when that is set, else `~/.lume`.
/// `LUME_HOME` moves nothing else for Stable.
///
/// **Local** (a binary named `lume-local`) has a home of its own, `~/.lume-local`,
/// and `LUME_HOME` moves all of it: the VM directory, the settings file, the
/// image cache, the release-channel file and the telemetry identity. Local
/// also keeps its settings file in that home and ignores `XDG_CONFIG_HOME`:
/// that variable is shared by every Lume on the Mac, so honouring it would
/// point Local at Stable's `config.yaml`, and with it at Stable's VMs.
struct LumeLayout: Equatable, Sendable {
    let channel: LumeChannel
    /// The VM directory and state root, as an absolute path.
    let homeDir: URL
    /// `homeDir` as settings store it: `~/.lume` or `~/.lume-local` for a
    /// default home, so the settings file stays portable, else the absolute
    /// override.
    let homeSetting: String
    /// The directory of the settings file (`config.yaml`).
    let configDir: URL
    /// The release-channel file (`stable` or `nightly`, the update track).
    let releaseChannelFile: URL

    /// Whether the settings file lives in `homeDir` rather than in the shared
    /// XDG config directory.
    var configInHome: Bool { configDir == homeDir }

    /// The default image cache, as settings store it.
    var cacheSetting: String { "\(homeSetting)/cache" }

    /// The channel's default server port.
    var port: UInt16 { channel.lumePort }

    /// The layout for `channel` under `environment`, with `userHome` standing
    /// in for `~`.
    static func resolve(
        channel: LumeChannel,
        environment: [String: String],
        userHome: URL
    ) -> LumeLayout {
        switch channel {
        case .stable:
            let home = channel.lumeDir(userHome: userHome)
            // Exactly the release-channel rule Lume had before channels:
            // LUME_HOME, when non-empty, is where that one file lives.
            let channelDir: URL
            if let override = environment["LUME_HOME"], !override.isEmpty {
                channelDir = URL(fileURLWithPath: override)
            } else {
                channelDir = home
            }
            return LumeLayout(
                channel: channel,
                homeDir: home,
                homeSetting: "~/\(channel.lumeDirName)",
                configDir: xdgConfigDir(environment: environment, userHome: userHome),
                releaseChannelFile: channelDir.appendingPathComponent(LumeReleaseChannel.fileName)
            )
        case .local:
            // LUME_HOME is used exactly as given, whitespace included. Trimming
            // it here would turn a path the installer's guard accepted
            // ("~/.lume ", with a trailing space) into the released Lume's
            // home. A value of only whitespace counts as unset.
            let raw = environment["LUME_HOME"]
            let home: URL
            let setting: String
            if let raw, !raw.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                home = URL(fileURLWithPath: expandTilde(raw, userHome: userHome)).standardizedFileURL
                setting = home.path
            } else {
                home = channel.lumeDir(userHome: userHome)
                setting = "~/\(channel.lumeDirName)"
            }
            return LumeLayout(
                channel: channel,
                homeDir: home,
                homeSetting: setting,
                configDir: home,
                releaseChannelFile: home.appendingPathComponent(LumeReleaseChannel.fileName)
            )
        }
    }

    /// The layout of this process.
    static var current: LumeLayout {
        resolve(
            channel: .current,
            environment: ProcessInfo.processInfo.environment,
            userHome: FileManager.default.homeDirectoryForCurrentUser
        )
    }

    /// `$XDG_CONFIG_HOME/lume`, else `~/.config/lume`: where Stable has always
    /// kept its settings.
    private static func xdgConfigDir(environment: [String: String], userHome: URL) -> URL {
        if let xdg = environment["XDG_CONFIG_HOME"] {
            return URL(fileURLWithPath: "\(xdg)/lume", isDirectory: true)
        }
        return userHome.appendingPathComponent(".config/lume", isDirectory: true)
    }

    private static func expandTilde(_ path: String, userHome: URL) -> String {
        if path == "~" { return userHome.path }
        if path.hasPrefix("~/") { return userHome.path + String(path.dropFirst()) }
        return path
    }
}
