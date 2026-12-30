import CryptoKit
import Darwin
import Foundation

/// Prepares a freshly-installed macOS VM without driving Setup Assistant over VNC.
///
/// The patcher edits the guest Data volume offline:
/// - creates/updates the local `lume` admin user
/// - marks Setup Assistant complete
/// - enables autologin and SSH
/// - disables screensaver lock and sleep timers
///
/// Some macOS system plists are edited in place because launchd/loginwindow may ignore
/// atomically-replaced files on the next boot even when their contents look correct.
@MainActor
final class MacOSOfflineSetupPatcher {
    struct GuestOSVersion: Equatable, Sendable {
        let buildVersion: String
        let productVersion: String

        static let fallback = GuestOSVersion(
            buildVersion: "25F84",
            productVersion: "26.5.2"
        )
    }

    nonisolated static let setupAssistantBoolKeys: [String] = [
        "DidSeeAccessibility",
        "DidSeeAppearanceSetup",
        "DidSeeCloudSetup",
        "DidSeePrivacy",
        "DidSeeScreenTime",
        "DidSeeSiriSetup",
        "DidSeeTouchIDSetup",
        "DidSeeTrueToneSetup",
        "DidSeeiCloudLoginForStorageServices"
    ]

    nonisolated static let setupAssistantStringDefaults: [(key: String, value: String)] = [
        ("GestureMovieSeen", "none"),
        ("selectedFDEEscrowType", "DeclinedFDE")
    ]

    nonisolated static let setupAssistantProductVersionKeys: [String] = [
        "LastSeenAgeRangeSelectionProductVersion",
        "LastSeenCloudProductVersion",
        "LastSeenDiagnosticsProductVersion"
    ]

    nonisolated static let setupAssistantBuildVersionKey = "LastSeenBuddyBuildVersion"

    nonisolated static func setupAssistantPreferences(for osVersion: GuestOSVersion) -> [String: Any] {
        var preferences: [String: Any] = [:]
        for key in setupAssistantBoolKeys {
            preferences[key] = true
        }
        for entry in setupAssistantStringDefaults {
            preferences[entry.key] = entry.value
        }
        for key in setupAssistantProductVersionKeys {
            preferences[key] = osVersion.productVersion
        }
        preferences[setupAssistantBuildVersionKey] = osVersion.buildVersion
        return preferences
    }

    private let makeSession: (_ diskPath: String) -> DiskImageSession

    init(makeSession: @escaping (_ diskPath: String) -> DiskImageSession = { DiskImageSession(diskPath: $0) }) {
        self.makeSession = makeSession
    }

    func patch(vm: VM) throws {
        let diskPath = vm.vmDirContext.diskPath.path

        Logger.info("Starting offline macOS unattended setup", metadata: [
            "name": vm.name,
            "diskPath": diskPath
        ])

        // Held until the disk is detached, so the VM cannot start, or its disk
        // change, while the disk is mounted here.
        try vm.vmDirContext.dir.withExclusiveUse(running: VMError.alreadyRunning(vm.name)) {
            try patchDisk(at: diskPath)
        }

        Logger.info("Offline macOS unattended setup completed", metadata: ["name": vm.name])
    }

    /// Returns only once the host has detached the disk, so the VM can boot from it.
    func patchDisk(at diskPath: String) throws {
        let mount = try attachDataVolume(diskPath: diskPath)
        try mount.session.detachAfter {
            defer { unmount(mount) }
            try patchMountedDataVolume(at: mount.mountPoint, systemMountPoint: mount.systemMountPoint)
        }
    }

    // MARK: - Disk Attach/Mount

    private struct MountedDataVolume {
        let session: DiskImageSession
        let mountPoint: URL
        let systemMountPoint: URL?
    }

    private func attachDataVolume(diskPath: String) throws -> MountedDataVolume {
        let session = makeSession(diskPath)
        let wholeDisk = try session.attach(readWrite: true)

        do {
            let container = try session.apfsContainer(forMainPartitionOf: wholeDisk)
            let volumes = try volumeDevices(inContainer: container, session: session)
            _ = try session.run("/usr/sbin/diskutil", ["mount", volumes.data])
            let mountPoint = try mountPoint(forDevice: volumes.data, session: session)
            let systemMountPoint = volumes.system.flatMap {
                mountSystemVolumeReadOnly(device: $0, session: session)
            }
            return MountedDataVolume(
                session: session,
                mountPoint: mountPoint,
                systemMountPoint: systemMountPoint
            )
        } catch {
            return try session.detachAfter {
                session.unmountDiskIfMounted()
                throw error
            }
        }
    }

    private func mountSystemVolumeReadOnly(device: String, session: DiskImageSession) -> URL? {
        if let existing = try? mountPoint(forDevice: device, session: session) {
            return existing
        }

        do {
            _ = try session.run("/usr/sbin/diskutil", ["mount", "readOnly", device])
            return try mountPoint(forDevice: device, session: session)
        } catch {
            Logger.info("Could not mount guest System volume read-only; will check Data volume or fallback version", metadata: [
                "device": device,
                "error": error.localizedDescription
            ])
            return nil
        }
    }

    private func volumeDevices(inContainer container: String, session: DiskImageSession) throws -> (data: String, system: String?) {
        let plist = try session.runPlist("/usr/sbin/diskutil", ["apfs", "list", "-plist", container])
        guard let devices = Self.apfsVolumeDevices(from: plist) else {
            throw UnattendedError.commandExecutionFailed("Could not find APFS Data volume in \(container)")
        }
        return devices
    }

    nonisolated static func apfsVolumeDevices(from plist: [String: Any]) -> (data: String, system: String?)? {
        guard let containers = plist["Containers"] as? [[String: Any]] else {
            return nil
        }

        var dataDevice: String?
        var systemDevice: String?

        for container in containers {
            guard let volumes = container["Volumes"] as? [[String: Any]] else { continue }
            for volume in volumes {
                let roles = volume["Roles"] as? [String] ?? []
                guard let device = volume["DeviceIdentifier"] as? String else { continue }
                if dataDevice == nil, roles.contains("Data") {
                    dataDevice = device
                }
                if systemDevice == nil, roles.contains("System") {
                    systemDevice = device
                }
            }
        }

        guard let dataDevice else { return nil }
        return (data: dataDevice, system: systemDevice)
    }

    private func mountPoint(forDevice device: String, session: DiskImageSession) throws -> URL {
        let plist = try session.runPlist("/usr/sbin/diskutil", ["info", "-plist", device])
        guard let mountPoint = plist["MountPoint"] as? String, !mountPoint.isEmpty else {
            throw UnattendedError.commandExecutionFailed("Could not determine mount point for \(device)")
        }
        return URL(fileURLWithPath: mountPoint, isDirectory: true)
    }

    private func unmount(_ mount: MountedDataVolume) {
        if let systemMountPoint = mount.systemMountPoint, systemMountPoint != mount.mountPoint {
            _ = try? mount.session.run("/usr/sbin/diskutil", ["unmount", systemMountPoint.path])
        }
        _ = try? mount.session.run("/usr/sbin/diskutil", ["unmount", mount.mountPoint.path])
    }

    // MARK: - Guest Patching

    func patchMountedDataVolume(at mountPoint: URL, systemMountPoint: URL? = nil) throws {
        var user = GuestUser(username: "lume", realName: "lume", password: "lume", uid: "501", gid: "20")
        let osVersion = readGuestOSVersion(dataMountPoint: mountPoint, systemMountPoint: systemMountPoint)

        Logger.info("Resolved guest macOS version for offline setup patch", metadata: [
            "buildVersion": osVersion.buildVersion,
            "productVersion": osVersion.productVersion
        ])

        let volume = try GuestVolume(at: mountPoint)
        try ensureDirectoryExecutable("private/var/db/dslocal/nodes/Default", on: volume)
        try ensureDirectoryExecutable("private/var/db/dslocal/nodes/Default/users", on: volume)

        let userUUID = try createOrUpdateUser(&user, on: volume)
        try addUserToGroups(user, uuid: userUUID, on: volume)
        try createHomeAndUserPreferences(user, on: volume)
        try markSetupAssistantComplete(user, on: volume, osVersion: osVersion)
        try configureAutologin(user, on: volume)
        try enableSSH(on: volume)
        try configurePowerAndLockSettings(on: volume)
    }

    /// Reads the guest's `ProductBuildVersion` and `ProductVersion` from the mounted
    /// System volume (canonical on SSV macOS) or Data volume, falling back when neither
    /// contains a valid `System/Library/CoreServices/SystemVersion.plist`.
    func readGuestOSVersion(dataMountPoint: URL, systemMountPoint: URL? = nil) -> GuestOSVersion {
        let candidates = [systemMountPoint, dataMountPoint].compactMap { $0 }
        let relativePath = "System/Library/CoreServices/SystemVersion.plist"

        for root in candidates {
            guard let volume = try? GuestVolume(at: root),
                  let plist = try? readPlist(relativePath, on: volume) else {
                continue
            }

            let build = (plist["ProductBuildVersion"] as? String)?
                .trimmingCharacters(in: .whitespacesAndNewlines)
            let product = (plist["ProductVersion"] as? String)?
                .trimmingCharacters(in: .whitespacesAndNewlines)

            if let build, !build.isEmpty, let product, !product.isEmpty {
                return GuestOSVersion(buildVersion: build, productVersion: product)
            }
        }

        Logger.info("Guest SystemVersion.plist unavailable; using fallback macOS version for offline patch", metadata: [
            "checkedRoots": candidates.map(\.path).joined(separator: ", "),
            "fallbackBuild": GuestOSVersion.fallback.buildVersion,
            "fallbackProduct": GuestOSVersion.fallback.productVersion
        ])
        return .fallback
    }

    private struct GuestUser {
        let username: String
        let realName: String
        let password: String
        var uid: String
        let gid: String

        var homeDirectory: String { "/Users/\(username)" }
        /// Relative to the root of the Data volume.
        var homePath: String { "Users/\(username)" }
    }

    /// Returns the user's UUID. A user the guest already has keeps its UID, which
    /// owns the user's files, and `user` gets it.
    private func createOrUpdateUser(_ user: inout GuestUser, on volume: GuestVolume) throws -> String {
        let usersDir = "private/var/db/dslocal/nodes/Default/users"
        let userPlist = "\(usersDir)/\(user.username).plist"

        var record: [String: Any]
        let userUUID: String

        if try volume.exists(userPlist) {
            record = try readPlist(userPlist, on: volume)
            userUUID = (record["generateduid"] as? [String])?.first ?? UUID().uuidString.uppercased()
            if let uid = (record["uid"] as? [String])?.first {
                user.uid = uid
            } else {
                try ensureUIDAvailable(user.uid, usersDir: usersDir, on: volume)
            }
        } else {
            try ensureUIDAvailable(user.uid, usersDir: usersDir, on: volume)
            userUUID = UUID().uuidString.uppercased()
            record = [
                "_writers_UserCertificate": [user.username],
                "_writers_hint": [user.username],
                "_writers_jpegphoto": [user.username],
                "_writers_passwd": [user.username],
                "_writers_picture": [user.username],
                "_writers_realname": [user.username],
                "record_daemon_version": ["9040000"],
                "unlockOptions": ["0"]
            ]
        }

        record["ShadowHashData"] = [try shadowHashData(for: user.password)]
        record["authentication_authority"] = [";ShadowHash;HASHLIST:<SALTED-SHA512-PBKDF2>"]
        record["generateduid"] = [userUUID]
        record["gid"] = [user.gid]
        record["home"] = [user.homeDirectory]
        record["name"] = [user.username]
        record["passwd"] = ["********"]
        record["realname"] = [user.realName]
        record["shell"] = ["/bin/zsh"]
        record["uid"] = [user.uid]

        try writePlist(record, to: userPlist, on: volume, mode: 0o600)
        return userUUID
    }

    private func ensureUIDAvailable(_ uid: String, usersDir: String, on volume: GuestVolume) throws {
        guard try volume.exists(usersDir) else {
            throw UnattendedError.commandExecutionFailed("Could not enumerate \(usersDir)")
        }

        for name in try volume.list(usersDir) where name.hasSuffix(".plist") {
            let path = "\(usersDir)/\(name)"
            guard try volume.exists(path),
                  let record = try? readPlist(path, on: volume),
                  let existingUID = (record["uid"] as? [String])?.first,
                  existingUID == uid else {
                continue
            }
            throw UnattendedError.commandExecutionFailed("UID \(uid) already exists in \(name)")
        }
    }

    private func addUserToGroups(_ user: GuestUser, uuid: String, on volume: GuestVolume) throws {
        let groupsDir = "private/var/db/dslocal/nodes/Default/groups"
        for groupName in ["admin", "staff"] {
            let groupPlist = "\(groupsDir)/\(groupName).plist"
            guard let mode = try volume.permissions(groupPlist) else { continue }

            var group = try readPlist(groupPlist, on: volume)
            var users = group["users"] as? [String] ?? []
            if !users.contains(user.username) {
                users.append(user.username)
            }
            group["users"] = users

            var members = group["groupmembers"] as? [String] ?? []
            if !members.contains(uuid) {
                members.append(uuid)
            }
            group["groupmembers"] = members

            try writePlist(group, to: groupPlist, on: volume, mode: mode)
        }
    }

    private func createHomeAndUserPreferences(_ user: GuestUser, on volume: GuestVolume) throws {
        let home = user.homePath
        for relativePath in [
            "Library/Preferences",
            "Library/Preferences/ByHost",
            "Desktop",
            "Documents",
            "Downloads"
        ] {
            try volume.createDirectory("\(home)/\(relativePath)", mode: 0o755)
        }

        let textEncoding = String(format: "0x%X:0x0:0x0\n", Int(user.uid) ?? 501)
        try writeData(Data(textEncoding.utf8), to: "\(home)/.CFUserTextEncoding", on: volume, mode: 0o644)

        var globalPreferences = try readPlistIfPresent("\(home)/Library/Preferences/.GlobalPreferences.plist", on: volume)
        globalPreferences["AppleKeyboardUIMode"] = 3
        try writePlist(globalPreferences, to: "\(home)/Library/Preferences/.GlobalPreferences.plist", on: volume)

        var screensaver = try readPlistIfPresent("\(home)/Library/Preferences/com.apple.screensaver.plist", on: volume)
        screensaver["askForPassword"] = 0
        screensaver["askForPasswordDelay"] = 0
        screensaver["idleTime"] = 0
        try writePlist(screensaver, to: "\(home)/Library/Preferences/com.apple.screensaver.plist", on: volume)

        for uuid in try byHostUUIDs(in: "\(home)/Library/Preferences/ByHost", on: volume) {
            try writePlist(
                ["idleTime": 0],
                to: "\(home)/Library/Preferences/ByHost/com.apple.screensaver.\(uuid).plist",
                on: volume
            )
        }
    }

    func markSetupAssistantComplete(
        username: String = "lume",
        mountPoint: URL,
        systemMountPoint: URL? = nil
    ) throws {
        let user = GuestUser(username: username, realName: username, password: "", uid: "501", gid: "20")
        let osVersion = readGuestOSVersion(dataMountPoint: mountPoint, systemMountPoint: systemMountPoint)
        try markSetupAssistantComplete(user, on: GuestVolume(at: mountPoint), osVersion: osVersion)
    }

    private func markSetupAssistantComplete(
        _ user: GuestUser,
        on volume: GuestVolume,
        osVersion: GuestOSVersion
    ) throws {
        let varDb = "private/var/db"
        try volume.createDirectory(varDb, mode: 0o755)
        for markerName in [".AppleSetupDone", ".AppleDiagnosticsSetupDone"] {
            try createMarker("\(varDb)/\(markerName)", on: volume)
        }

        let setupPreferences = Self.setupAssistantPreferences(for: osVersion)

        let home = user.homePath
        try writePlist(setupPreferences, to: "\(home)/Library/Preferences/com.apple.SetupAssistant.plist", on: volume)
        let systemSetupAssistant = "Library/Preferences/com.apple.SetupAssistant.plist"
        try writePlist(
            setupPreferences,
            to: systemSetupAssistant,
            on: volume
        )

        let byHostDir = "\(home)/Library/Preferences/ByHost"
        for uuid in try byHostUUIDs(in: byHostDir, on: volume) {
            let loginwindowByHost = "\(byHostDir)/com.apple.loginwindow.\(uuid).plist"
            var preferences = try readPlistIfPresent(loginwindowByHost, on: volume)
            preferences["MiniBuddyLaunch"] = false
            try writePlist(
                preferences,
                to: loginwindowByHost,
                on: volume
            )
        }
    }

    private func configureAutologin(_ user: GuestUser, on volume: GuestVolume) throws {
        let loginwindowPath = "Library/Preferences/com.apple.loginwindow.plist"
        var loginwindow = try readPlistIfPresent(loginwindowPath, on: volume)

        var accountInfo = loginwindow["AccountInfo"] as? [String: Any] ?? [:]
        // A FirstLogins entry causes macOS to launch Setup Assistant on the
        // next graphical login, even when .AppleSetupDone is present.
        accountInfo.removeValue(forKey: "FirstLogins")
        accountInfo["MaximumUsers"] = max(accountInfo["MaximumUsers"] as? Int ?? 1, 1)
        accountInfo["OnConsole"] = accountInfo["OnConsole"] as? [String: Any] ?? [:]

        loginwindow["AccountInfo"] = accountInfo
        loginwindow["autoLoginUser"] = user.username
        loginwindow["GuestEnabled"] = false
        loginwindow["lastUser"] = "loggedIn"
        loginwindow["lastUserName"] = user.username
        loginwindow["RecentUsers"] = [user.username]
        loginwindow["SHOWFULLNAME"] = false

        try writePlist(
            loginwindow,
            to: loginwindowPath,
            on: volume
        )

        let kcpassword = "private/etc/kcpassword"
        try writeData(kcpasswordData(for: user.password), to: kcpassword, on: volume, mode: 0o600)
    }

    private func enableSSH(on volume: GuestVolume) throws {
        let launchdStateDir = "private/var/db/com.apple.xpc.launchd"
        let disabledPlist = "\(launchdStateDir)/disabled.plist"
        try volume.createDirectory(launchdStateDir, mode: 0o755)
        try createMarker("\(launchdStateDir)/disabled.migrated", on: volume)

        var disabled = try readPlistIfPresent(disabledPlist, on: volume)
        disabled["com.openssh.sshd"] = false
        try writePlist(
            disabled,
            to: disabledPlist,
            on: volume,
            format: .xml
        )
    }

    private func configurePowerAndLockSettings(on volume: GuestVolume) throws {
        let systemGlobal = "Library/Preferences/.GlobalPreferences.plist"
        var global = try readPlistIfPresent(systemGlobal, on: volume)
        global["com.apple.autologout.AutoLogOutDelay"] = 0
        try writePlist(global, to: systemGlobal, on: volume)

        let powerManagement: [String: Any] = [
            "AC Power": [
                "Automatic Restart On Power Loss": true,
                "DarkWakeBackgroundTasks": 0,
                "Disk Sleep Timer": 0,
                "Display Sleep Timer": 0,
                "System Sleep Timer": 0,
                "Wake On LAN": 1
            ],
            "SystemPowerSettings": [
                "Update DarkWakeBG Setting": true
            ]
        ]
        let powerPath = "Library/Preferences/com.apple.PowerManagement.plist"
        try writePlist(powerManagement, to: powerPath, on: volume)

        let byHostDir = "Users/lume/Library/Preferences/ByHost"
        for uuid in try byHostUUIDs(in: byHostDir, on: volume) {
            let perHostPower: [String: Any] = [
                "AC Power": [
                    "PrioritizeNetworkReachabilityOverSleep": 0,
                    "Sleep On Power Button": false,
                    "SleepServices": 0,
                    "Standby Delay": 0,
                    "Standby Enabled": 0,
                    "TCPKeepAlivePref": 1,
                    "TTYSPreventSleep": 1
                ]
            ]
            let perHostPath = "Library/Preferences/com.apple.PowerManagement.\(uuid).plist"
            try writePlist(perHostPower, to: perHostPath, on: volume)
        }
    }

    // MARK: - Hashing

    private func shadowHashData(for password: String) throws -> Data {
        var salt = Data()
        salt.reserveCapacity(32)
        var generator = SystemRandomNumberGenerator()
        for _ in 0..<32 {
            salt.append(UInt8.random(in: UInt8.min...UInt8.max, using: &generator))
        }

        let entropy = pbkdf2SHA512(password: Data(password.utf8), salt: salt, iterations: 50_000, keyLength: 128)
        let shadow: [String: Any] = [
            "SALTED-SHA512-PBKDF2": [
                "entropy": entropy,
                "iterations": 50_000,
                "salt": salt
            ]
        ]
        return try PropertyListSerialization.data(fromPropertyList: shadow, format: .binary, options: 0)
    }

    private func pbkdf2SHA512(password: Data, salt: Data, iterations: Int, keyLength: Int) -> Data {
        let hmacKey = SymmetricKey(data: password)
        let hashLength = 64
        let blockCount = Int(ceil(Double(keyLength) / Double(hashLength)))
        var derivedKey = Data()

        for blockIndex in 1...blockCount {
            var blockSalt = salt
            blockSalt.append(UInt8((blockIndex >> 24) & 0xff))
            blockSalt.append(UInt8((blockIndex >> 16) & 0xff))
            blockSalt.append(UInt8((blockIndex >> 8) & 0xff))
            blockSalt.append(UInt8(blockIndex & 0xff))

            var u = Data(HMAC<SHA512>.authenticationCode(for: blockSalt, using: hmacKey))
            var t = u

            if iterations > 1 {
                for _ in 2...iterations {
                    u = Data(HMAC<SHA512>.authenticationCode(for: u, using: hmacKey))
                    for index in 0..<t.count {
                        t[index] ^= u[index]
                    }
                }
            }

            derivedKey.append(t)
        }

        return derivedKey.prefix(keyLength)
    }

    private func kcpasswordData(for password: String) -> Data {
        let key: [UInt8] = [0x7d, 0x89, 0x52, 0x23, 0xd2, 0xbc, 0xdd, 0xea, 0xa3, 0xb9, 0x1f]

        // Pad the PLAINTEXT to a multiple of 12 with NULs and XOR the whole
        // padded buffer. Padding AFTER the XOR — which this did until it was
        // measured — writes raw 0x00 bytes to the file, and loginwindow's
        // decoder XORs those back into KEY bytes rather than terminating, so it
        // reads the password as `<password>` plus a tail of key material.
        //
        // For "lume" the file held 11 fc 3f 46 00 00 00 00 00 00 00 00, which
        // decodes to "lume\xd2\xbc\xdd\xea\xa3\xb9\x1f\x7d"; the correct file is
        // 11 fc 3f 46 d2 bc dd ea a3 b9 1f 7d, which decodes to "lume".
        //
        // The autologin still SUCCEEDS with the wrong value (loginwindow logs
        // the user in by another path), so nothing about the VM looks broken —
        // but `loginwindow` cannot unlock the login keychain with it:
        //   SecKeychainLogin failed: -2147413984, password was supplied
        //   loginResetLoginKeychainIfPossible | ERROR: Unable to get ALPW
        //   Keychain could not be unlocked, local account, moving login
        //   keychain to the side and creating a replacement
        //   SecKeychainResetLogin: reset AKS passphrase
        // On EVERY boot. The replacement is keyed to an AKS passphrase, so its
        // password is known to nobody — not the tooling, not the user — and any
        // secret written into it raises an "<App> wants to access key …" prompt
        // that cannot be answered. That, and the pile of login_renamed_N files
        // these VMs accumulate (one image had 22), is this one padding bug.
        //
        // Always append at least one NUL: when the password length is already a
        // multiple of 12 the decoder needs a terminator, so pad by a full 12.
        var plaintext = Array(password.utf8)
        plaintext.append(contentsOf: Array(repeating: 0, count: 12 - (plaintext.count % 12)))

        return Data(plaintext.enumerated().map { $0.element ^ key[$0.offset % key.count] })
    }

    // MARK: - Plist and File Helpers

    private func readPlistIfPresent(_ path: String, on volume: GuestVolume) throws -> [String: Any] {
        guard try volume.exists(path) else { return [:] }
        return try readPlist(path, on: volume)
    }

    private func readPlist(_ path: String, on volume: GuestVolume) throws -> [String: Any] {
        let data = try volume.read(path)
        guard let plist = try PropertyListSerialization.propertyList(from: data, options: [], format: nil) as? [String: Any] else {
            throw UnattendedError.commandExecutionFailed("Invalid plist at \(path)")
        }
        return plist
    }

    private func writePlist(
        _ plist: [String: Any],
        to path: String,
        on volume: GuestVolume,
        mode: mode_t = 0o644,
        format: PropertyListSerialization.PropertyListFormat = .binary
    ) throws {
        let data = try PropertyListSerialization.data(fromPropertyList: plist, format: format, options: 0)
        try writeData(data, to: path, on: volume, mode: mode)
    }

    private func writeData(_ data: Data, to path: String, on volume: GuestVolume, mode: mode_t) throws {
        try volume.createDirectory((path as NSString).deletingLastPathComponent, mode: 0o755)
        try volume.write(data, to: path, mode: mode)
    }

    private func createMarker(_ path: String, on volume: GuestVolume) throws {
        if try volume.exists(path) {
            try volume.setPermissions(path, 0o644)
        } else {
            try volume.write(Data(), to: path, mode: 0o644)
        }
    }

    private func ensureDirectoryExecutable(_ path: String, on volume: GuestVolume) throws {
        guard let current = try volume.permissions(path) else { return }
        try volume.setPermissions(path, current | 0o100)
    }

    private func byHostUUIDs(in directory: String, on volume: GuestVolume) throws -> [String] {
        let pattern = #"([0-9A-Fa-f]{8}-(?:[0-9A-Fa-f]{4}-){3}[0-9A-Fa-f]{12})\.plist$"#
        guard let regex = try? NSRegularExpression(pattern: pattern) else { return [] }

        return Array(Swift.Set(try volume.list(directory).compactMap { name in
            let range = NSRange(name.startIndex..<name.endIndex, in: name)
            guard let match = regex.firstMatch(in: name, range: range),
                  let uuidRange = Range(match.range(at: 1), in: name) else {
                return nil
            }
            return String(name[uuidRange]).uppercased()
        })).sorted()
    }

}
