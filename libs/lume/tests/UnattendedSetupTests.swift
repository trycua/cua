import Foundation
@preconcurrency import NIOConcurrencyHelpers
import Testing

@testable import lume

@Suite("Unattended macOS setup and SSH fallback")
struct UnattendedSetupTests {
    private func makeTempDirectory() throws -> URL {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-unattended-test-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
        return url
    }

    private func writeSystemVersionPlist(
        under root: URL,
        build: Any? = nil,
        product: Any? = nil
    ) throws {
        let dir = root.appendingPathComponent("System/Library/CoreServices", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        var plist: [String: Any] = ["ProductName": "macOS"]
        if let build {
            plist["ProductBuildVersion"] = build
        }
        if let product {
            plist["ProductVersion"] = product
        }
        let data = try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
        try data.write(to: dir.appendingPathComponent("SystemVersion.plist"))
    }

    private func readPlist(at url: URL) throws -> [String: Any] {
        let data = try Data(contentsOf: url)
        return try #require(
            try PropertyListSerialization.propertyList(from: data, options: [], format: nil) as? [String: Any]
        )
    }

    private func posixPermissions(at url: URL) throws -> Int {
        let attrs = try FileManager.default.attributesOfItem(atPath: url.path)
        return try #require(attrs[.posixPermissions] as? NSNumber).intValue
    }

    // MARK: - Guest OS version detection & offline Setup Assistant patching

    @MainActor
    @Test("Reads guest macOS build and product version from System or Data volume with System preferred")
    func readGuestOSVersionFromSystemAndDataVolumes() throws {
        let tempRoot = try makeTempDirectory()
        defer { try? FileManager.default.removeItem(at: tempRoot) }

        let systemVol = tempRoot.appendingPathComponent("Macintosh HD", isDirectory: true)
        let dataVol = tempRoot.appendingPathComponent("Macintosh HD - Data", isDirectory: true)
        try FileManager.default.createDirectory(at: systemVol, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: dataVol, withIntermediateDirectories: true)

        let patcher = MacOSOfflineSetupPatcher()

        // Neither volume has SystemVersion.plist -> fallback
        #expect(
            patcher.readGuestOSVersion(dataMountPoint: dataVol, systemMountPoint: systemVol)
                == .fallback
        )

        // Only Data volume has SystemVersion.plist -> reads from Data and trims whitespace
        try writeSystemVersionPlist(under: dataVol, build: " 25G83\n", product: " 26.6.2 ")
        #expect(
            patcher.readGuestOSVersion(dataMountPoint: dataVol, systemMountPoint: nil)
                == .init(buildVersion: "25G83", productVersion: "26.6.2")
        )
        #expect(
            patcher.readGuestOSVersion(dataMountPoint: dataVol, systemMountPoint: systemVol)
                == .init(buildVersion: "25G83", productVersion: "26.6.2")
        )

        // Both volumes present -> System volume wins
        try writeSystemVersionPlist(under: systemVol, build: "26B131", product: "27.2.1")
        #expect(
            patcher.readGuestOSVersion(dataMountPoint: dataVol, systemMountPoint: systemVol)
                == .init(buildVersion: "26B131", productVersion: "27.2.1")
        )
    }

    @MainActor
    @Test("Falls back when SystemVersion.plist is malformed or incomplete")
    func readGuestOSVersionFallbackOnInvalidPlist() throws {
        let tempRoot = try makeTempDirectory()
        defer { try? FileManager.default.removeItem(at: tempRoot) }

        let dataVol = tempRoot.appendingPathComponent("Data", isDirectory: true)
        let plistDir = dataVol.appendingPathComponent("System/Library/CoreServices", isDirectory: true)
        try FileManager.default.createDirectory(at: plistDir, withIntermediateDirectories: true)
        let plistURL = plistDir.appendingPathComponent("SystemVersion.plist")
        let patcher = MacOSOfflineSetupPatcher()

        // Corrupt bytes
        try Data("not a plist".utf8).write(to: plistURL)
        #expect(patcher.readGuestOSVersion(dataMountPoint: dataVol) == .fallback)

        // Missing ProductVersion
        try writeSystemVersionPlist(under: dataVol, build: "25G83", product: nil)
        #expect(patcher.readGuestOSVersion(dataMountPoint: dataVol) == .fallback)

        // Whitespace-only ProductBuildVersion
        try writeSystemVersionPlist(under: dataVol, build: "   ", product: "26.6.2")
        #expect(patcher.readGuestOSVersion(dataMountPoint: dataVol) == .fallback)

        // Invalid System volume falls through to valid Data volume
        let systemVol = tempRoot.appendingPathComponent("System", isDirectory: true)
        try writeSystemVersionPlist(under: systemVol, build: "", product: "26.6.2")
        try writeSystemVersionPlist(under: dataVol, build: "25G83", product: "26.6.2")
        #expect(
            patcher.readGuestOSVersion(dataMountPoint: dataVol, systemMountPoint: systemVol)
                == .init(buildVersion: "25G83", productVersion: "26.6.2")
        )
    }

    @Test("Extracts both Data and System APFS volume identifiers")
    func apfsVolumeDevicesParsing() {
        let plistWithBoth: [String: Any] = [
            "Containers": [
                [
                    "Volumes": [
                        ["DeviceIdentifier": "disk5s1", "Roles": ["System"]],
                        ["DeviceIdentifier": "disk5s2", "Roles": ["Preboot"]],
                        ["DeviceIdentifier": "disk5s5", "Roles": ["Data"]],
                    ]
                ]
            ]
        ]
        let both = MacOSOfflineSetupPatcher.apfsVolumeDevices(from: plistWithBoth)
        #expect(both?.data == "disk5s5")
        #expect(both?.system == "disk5s1")

        let plistDataOnly: [String: Any] = [
            "Containers": [
                [
                    "Volumes": [
                        ["DeviceIdentifier": "disk6s1", "Roles": ["Data"]]
                    ]
                ]
            ]
        ]
        let dataOnly = MacOSOfflineSetupPatcher.apfsVolumeDevices(from: plistDataOnly)
        #expect(dataOnly?.data == "disk6s1")
        #expect(dataOnly?.system == nil)

        let plistMissingData: [String: Any] = [
            "Containers": [
                [
                    "Volumes": [
                        ["DeviceIdentifier": "disk7s1", "Roles": ["System"]]
                    ]
                ]
            ]
        ]
        #expect(MacOSOfflineSetupPatcher.apfsVolumeDevices(from: plistMissingData) == nil)
        #expect(MacOSOfflineSetupPatcher.apfsVolumeDevices(from: [:]) == nil)
    }

    @MainActor
    @Test("markSetupAssistantComplete writes guest version keys, walkthrough flags, markers, and ByHost MiniBuddyLaunch")
    func markSetupAssistantCompleteWritesExpectedFiles() throws {
        let tempRoot = try makeTempDirectory()
        defer { try? FileManager.default.removeItem(at: tempRoot) }

        let systemVol = tempRoot.appendingPathComponent("System", isDirectory: true)
        let dataVol = tempRoot.appendingPathComponent("Data", isDirectory: true)
        try writeSystemVersionPlist(under: systemVol, build: "25G83", product: "26.6.2")

        // Pre-populate an existing ByHost loginwindow plist to verify merge
        let hostUUID = "12345678-1234-1234-1234-123456789ABC"
        let byHostDir = dataVol.appendingPathComponent("Users/lume/Library/Preferences/ByHost", isDirectory: true)
        try FileManager.default.createDirectory(at: byHostDir, withIntermediateDirectories: true)
        let byHostPlistURL = byHostDir.appendingPathComponent("com.apple.loginwindow.\(hostUUID).plist")
        let initialByHost = try PropertyListSerialization.data(
            fromPropertyList: ["MiniBuddyLaunch": true, "ExistingKey": "keep"],
            format: .binary,
            options: 0
        )
        try initialByHost.write(to: byHostPlistURL)

        let patcher = MacOSOfflineSetupPatcher()
        try patcher.markSetupAssistantComplete(mountPoint: dataVol, systemMountPoint: systemVol)

        // Both marker files exist with mode 0o644
        for marker in [".AppleSetupDone", ".AppleDiagnosticsSetupDone"] {
            let markerURL = dataVol.appendingPathComponent("private/var/db/\(marker)")
            #expect(FileManager.default.fileExists(atPath: markerURL.path))
            #expect(try posixPermissions(at: markerURL) == 0o644)
        }

        // Both user and system SetupAssistant plists have all keys populated with 25G83 / 26.6.2
        let expectedBoolKeys = [
            "DidSeeAccessibility",
            "DidSeeAppearanceSetup",
            "DidSeeCloudSetup",
            "DidSeePrivacy",
            "DidSeeScreenTime",
            "DidSeeSiriSetup",
            "DidSeeTouchIDSetup",
            "DidSeeTrueToneSetup",
            "DidSeeiCloudLoginForStorageServices",
        ]
        for relative in [
            "Users/lume/Library/Preferences/com.apple.SetupAssistant.plist",
            "Library/Preferences/com.apple.SetupAssistant.plist",
        ] {
            let plist = try readPlist(at: dataVol.appendingPathComponent(relative))
            for key in expectedBoolKeys {
                #expect(plist[key] as? Bool == true, "Missing or false key \(key) in \(relative)")
            }
            #expect(plist["GestureMovieSeen"] as? String == "none")
            #expect(plist["selectedFDEEscrowType"] as? String == "DeclinedFDE")
            #expect(plist["LastSeenBuddyBuildVersion"] as? String == "25G83")
            #expect(plist["LastSeenCloudProductVersion"] as? String == "26.6.2")
            #expect(plist["LastSeenDiagnosticsProductVersion"] as? String == "26.6.2")
            #expect(plist["LastSeenAgeRangeSelectionProductVersion"] as? String == "26.6.2")
        }

        // Existing ByHost loginwindow plist updated without clobbering unrelated keys
        let updatedByHost = try readPlist(at: byHostPlistURL)
        #expect(updatedByHost["MiniBuddyLaunch"] as? Bool == false)
        #expect(updatedByHost["ExistingKey"] as? String == "keep")
    }

    @MainActor
    @Test("markSetupAssistantComplete falls back to default version when SystemVersion.plist is absent")
    func markSetupAssistantCompleteUsesFallbackVersion() throws {
        let dataVol = try makeTempDirectory()
        defer { try? FileManager.default.removeItem(at: dataVol) }

        let patcher = MacOSOfflineSetupPatcher()
        try patcher.markSetupAssistantComplete(mountPoint: dataVol)

        let plist = try readPlist(
            at: dataVol.appendingPathComponent("Users/lume/Library/Preferences/com.apple.SetupAssistant.plist")
        )
        #expect(plist["LastSeenBuddyBuildVersion"] as? String == MacOSOfflineSetupPatcher.GuestOSVersion.fallback.buildVersion)
        #expect(plist["LastSeenCloudProductVersion"] as? String == MacOSOfflineSetupPatcher.GuestOSVersion.fallback.productVersion)
        #expect(plist["LastSeenDiagnosticsProductVersion"] as? String == MacOSOfflineSetupPatcher.GuestOSVersion.fallback.productVersion)
        #expect(plist["LastSeenAgeRangeSelectionProductVersion"] as? String == MacOSOfflineSetupPatcher.GuestOSVersion.fallback.productVersion)
        #expect(plist["selectedFDEEscrowType"] as? String == "DeclinedFDE")
    }

    // MARK: - Guest finalization script

    @MainActor
    @Test("Guest finalization script is valid POSIX shell and quits Setup Assistant before writing defaults")
    func guestFinalizationScriptSyntaxAndOrdering() throws {
        let script = UnattendedInstaller.guestFinalizationScript

        // Validate POSIX sh syntax without executing
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/bin/sh")
        process.arguments = ["-n"]
        let stdinPipe = Pipe()
        let stderrPipe = Pipe()
        process.standardInput = stdinPipe
        process.standardOutput = FileHandle.nullDevice
        process.standardError = stderrPipe
        try process.run()
        try stdinPipe.fileHandleForWriting.write(contentsOf: Data(script.utf8))
        try stdinPipe.fileHandleForWriting.close()
        process.waitUntilExit()
        let stderrData = try stderrPipe.fileHandleForReading.readToEnd() ?? Data()
        #expect(process.terminationStatus == 0, "sh -n failed: \(String(decoding: stderrData, as: UTF8.self))")

        // Also validate syntax for a username requiring quoting
        let customScript = UnattendedInstaller.guestFinalizationScript(forUser: "ci user")
        #expect(customScript.contains("/usr/bin/sudo -u 'ci user' -H /usr/bin/defaults -currentHost write com.apple.loginwindow MiniBuddyLaunch -bool false"))

        // Root-owned marker files
        #expect(script.contains("/usr/sbin/chown root:wheel /var/db/.AppleSetupDone"))
        #expect(script.contains("/usr/sbin/chown root:wheel /var/db/.AppleDiagnosticsSetupDone"))

        // Reads guest sw_vers dynamically
        #expect(script.contains("/usr/bin/sw_vers -buildVersion"))
        #expect(script.contains("/usr/bin/sw_vers -productVersion"))

        // Includes all Setup Assistant keys for both system and user domains
        for key in MacOSOfflineSetupPatcher.setupAssistantBoolKeys
            + MacOSOfflineSetupPatcher.setupAssistantProductVersionKeys
            + [MacOSOfflineSetupPatcher.setupAssistantBuildVersionKey, "GestureMovieSeen", "selectedFDEEscrowType"]
        {
            #expect(script.contains(key), "Finalization script missing key \(key)")
        }
        #expect(script.contains("apply_setup_assistant_defaults /Library/Preferences/com.apple.SetupAssistant /usr/bin/defaults"))
        #expect(script.contains("apply_setup_assistant_defaults com.apple.SetupAssistant /usr/bin/sudo -u lume -H /usr/bin/defaults"))

        // Setup Assistant must be quit and waited on BEFORE MiniBuddyLaunch and SetupAssistant defaults are written
        let quitTerm = try #require(script.range(of: "/usr/bin/pkill -TERM -x \"Setup Assistant\""))
        let quitWait = try #require(script.range(of: "/usr/bin/pgrep -x \"Setup Assistant\""))
        let miniBuddyWrite = try #require(
            script.range(of: "/usr/bin/sudo -u lume -H /usr/bin/defaults -currentHost write com.apple.loginwindow MiniBuddyLaunch -bool false")
        )
        let setupAssistantWrite = try #require(
            script.range(of: "apply_setup_assistant_defaults /Library/Preferences/com.apple.SetupAssistant")
        )
        let userSetupAssistantWrite = try #require(
            script.range(of: "apply_setup_assistant_defaults com.apple.SetupAssistant")
        )
        #expect(quitWait.lowerBound < quitTerm.lowerBound)
        #expect(quitTerm.upperBound < miniBuddyWrite.lowerBound)
        #expect(miniBuddyWrite.upperBound < setupAssistantWrite.lowerBound)
        #expect(setupAssistantWrite.upperBound < userSetupAssistantWrite.lowerBound)
    }

    // MARK: - SSH transport fallback and SystemSSHClient binary/timeout contract

    @Test("SystemSSHClient always invokes Apple's /usr/bin/ssh and bounds ConnectTimeout")
    func systemSSHClientExecutableAndConnectTimeout() {
        let client = SystemSSHClient(host: "192.168.64.5", port: 22, user: "lume", password: "secret")
        let process5 = client.makeExecuteProcess(command: "echo ok", askpassPath: "/tmp/askpass.sh", timeout: 5)
        #expect(process5.executableURL?.path == "/usr/bin/ssh")
        #expect(process5.arguments?.contains("ConnectTimeout=5") == true)
        #expect(process5.environment?["SSH_ASKPASS"] == "/tmp/askpass.sh")
        #expect(process5.environment?["SSH_ASKPASS_REQUIRE"] == "force")

        let processShort = client.makeExecuteProcess(command: "echo ok", askpassPath: "/tmp/askpass.sh", timeout: 0.2)
        #expect(processShort.arguments?.contains("ConnectTimeout=1") == true)

        let processLong = client.makeExecuteProcess(command: "echo ok", askpassPath: "/tmp/askpass.sh", timeout: 60)
        #expect(processLong.arguments?.contains("ConnectTimeout=10") == true)

        let processUnlimited = client.makeExecuteProcess(command: "echo ok", askpassPath: "/tmp/askpass.sh", timeout: 0)
        #expect(processUnlimited.arguments?.contains("ConnectTimeout=10") == true)

        #expect(SystemSSHClient.connectTimeoutSeconds(for: .infinity) == 10)
        #expect(SystemSSHClient.connectTimeoutSeconds(for: .nan) == 10)
        #expect(SystemSSHClient.connectTimeoutSeconds(for: -5) == 10)
    }

    @Test("A guest user name is never read as an ssh option that runs a command on the host")
    func userNameIsNotAnSSHOption() throws {
        let marker = FileManager.default.temporaryDirectory
            .appendingPathComponent("lume-ssh-option-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: marker) }
        let process = SystemSSHClient(
            host: "127.0.0.1", port: 1, user: "-oProxyCommand=touch \(marker.path) #"
        ).makeExecuteProcess(command: "localhost", askpassPath: "/usr/bin/false", timeout: 5)
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        try process.run()
        process.waitUntilExit()
        #expect(process.terminationStatus != 0)
        #expect(!FileManager.default.fileExists(atPath: marker.path))
    }

    @Test("A setup file with a wait that cannot run is refused", arguments: [
        "retry_delay: 9223372036854775807", "retry_delay: 99999999999", "retry_delay: -1",
        "timeout: 9223372036854775807", "timeout: -1",
    ])
    func impossibleHealthCheckWaits(line: String) throws {
        func yaml(_ line: String) -> String {
            "boot_commands: []\nboot_wait: 0\nhealth_check:\n  type: ssh\n  \(line)\n"
        }
        #expect(throws: UnattendedConfigError.self) {
            try UnattendedConfig.parse(yaml: yaml(line))
        }
        #expect(try UnattendedConfig.parse(yaml: yaml("retry_delay: 5")).healthCheck?.retryDelay == 5)
    }

    @Test("HealthCheckRunner falls back to system SSH on NIO connection failure and timeout")
    func healthCheckFallsBackToSystemSSH() async throws {
        let nioCalls = NIOLockedValueBox(0)
        let systemCalls = NIOLockedValueBox(0)

        let executor = FallbackSSHExecutor(
            executeNIO: { _, _, _, _, _, _, _ in
                let count = nioCalls.withLockedValue {
                    $0 += 1
                    return $0
                }
                if count == 1 {
                    throw SSHError.connectionFailed("No route to host")
                }
                throw SSHError.timeout
            },
            executeSystem: { _, _, _, _, command, _, _ in
                let count = systemCalls.withLockedValue {
                    $0 += 1
                    return $0
                }
                #expect(command == "echo health_check_ok")
                if count == 1 {
                    // Guest sshd not up yet; should NOT latch system SSH yet
                    return SSHResult(exitCode: 255, output: "Connection refused")
                }
                return SSHResult(exitCode: 0, output: "health_check_ok\n")
            }
        )

        let runner = HealthCheckRunner(sshExecutor: executor, commandDelayNanoseconds: 0)
        let check = HealthCheck(type: "ssh", user: "lume", password: "lume", timeout: 5, retries: 3, retryDelay: 0)
        let passed = try await runner.run(check: check, vmIP: "192.168.64.9")

        #expect(passed)
        #expect(nioCalls.withLockedValue { $0 } == 2)
        #expect(systemCalls.withLockedValue { $0 } == 2)
        #expect(executor.usesSystemSSH)
    }

    @Test("FallbackSSHExecutor does not fall back on authentication failure, command failure, or non-probe timeout")
    func fallbackDoesNotTriggerOnNonConnectionErrors() async {
        for error in [
            SSHError.authenticationFailed,
            SSHError.commandFailed(exitCode: 1, message: "boom"),
            SSHError.timeout,
        ] {
            let systemCalls = NIOLockedValueBox(0)
            let executor = FallbackSSHExecutor(
                executeNIO: { _, _, _, _, _, _, _ in throw error },
                executeSystem: { _, _, _, _, _, _, _ in
                    systemCalls.withLockedValue { $0 += 1 }
                    return SSHResult(exitCode: 0, output: "unexpected")
                }
            )

            await #expect(throws: SSHError.self) {
                try await executor.execute(
                    host: "192.168.64.9",
                    user: "lume",
                    password: "lume",
                    command: "echo hi",
                    timeout: 5,
                    fallbackOnTimeout: false
                )
            }
            #expect(systemCalls.withLockedValue { $0 } == 0)
            #expect(!executor.usesSystemSSH)
        }
    }

    @MainActor
    @Test("Finalization and post-SSH commands fall back to system SSH and share latched transport")
    func finalizationAndPostSshShareFallbackTransport() async throws {
        let nioCalls = NIOLockedValueBox(0)
        let systemCommands = NIOLockedValueBox<[String]>([])

        let executor = FallbackSSHExecutor(
            executeNIO: { _, _, _, _, _, _, _ in
                nioCalls.withLockedValue { $0 += 1 }
                throw SSHError.connectionFailed("NIOPosix.NIOConnectionError error 1")
            },
            executeSystem: { _, _, _, _, command, _, _ in
                systemCommands.withLockedValue { $0.append(command) }
                if command.contains("base64 -D") {
                    return SSHResult(exitCode: 0, output: "MARKER_OWNER=0:0\nDIAGNOSTICS_MARKER_OWNER=0:0\n")
                }
                return SSHResult(exitCode: 0, output: "health_check_ok\n")
            }
        )

        let runner = HealthCheckRunner(sshExecutor: executor, commandDelayNanoseconds: 0)
        let installer = UnattendedInstaller(sshExecutor: executor)

        // 1. Health check triggers fallback once and latches system SSH
        let ok = try await runner.run(
            check: HealthCheck(type: "ssh", user: "lume", password: "lume", timeout: 5, retries: 1, retryDelay: 0),
            vmIP: "192.168.64.10"
        )
        #expect(ok)
        #expect(nioCalls.withLockedValue { $0 } == 1)

        // 2. Finalization reuses system SSH without hitting NIO again
        try await installer.finalizeGuestSystemSetup(vmIP: "192.168.64.10", user: "lume", password: "lume")
        #expect(nioCalls.withLockedValue { $0 } == 1)

        // 3. Post-SSH commands reuse system SSH without hitting NIO again
        try await runner.runPostSshCommands(
            commands: ["echo first", "echo second"],
            vmIP: "192.168.64.10",
            user: "lume",
            password: "lume"
        )
        #expect(nioCalls.withLockedValue { $0 } == 1)
        #expect(systemCommands.withLockedValue { $0.count } == 4)
    }

    @MainActor
    @Test("Standalone finalization and post-SSH commands fall back on NIO connection failure")
    func standaloneFinalizationAndPostSshFallback() async throws {
        let finalizationSystemCalls = NIOLockedValueBox(0)
        let finalizationExecutor = FallbackSSHExecutor(
            executeNIO: { _, _, _, _, _, _, _ in throw SSHError.connectionFailed("Operation not permitted") },
            executeSystem: { _, _, _, _, _, _, _ in
                finalizationSystemCalls.withLockedValue { $0 += 1 }
                return SSHResult(exitCode: 0, output: "MARKER_OWNER=0:0\nDIAGNOSTICS_MARKER_OWNER=0:0\n")
            }
        )
        let installer = UnattendedInstaller(sshExecutor: finalizationExecutor)
        try await installer.finalizeGuestSystemSetup(vmIP: "192.168.64.11", user: "lume", password: "lume")
        #expect(finalizationSystemCalls.withLockedValue { $0 } == 1)

        let postSystemCommands = NIOLockedValueBox<[String]>([])
        let postExecutor = FallbackSSHExecutor(
            executeNIO: { _, _, _, _, _, _, _ in throw SSHError.connectionFailed("Operation not permitted") },
            executeSystem: { _, _, _, _, command, _, _ in
                postSystemCommands.withLockedValue { $0.append(command) }
                return SSHResult(exitCode: 0, output: "ok")
            }
        )
        let runner = HealthCheckRunner(sshExecutor: postExecutor, commandDelayNanoseconds: 0)
        try await runner.runPostSshCommands(commands: ["touch /tmp/a"], vmIP: "192.168.64.11", user: "lume", password: "lume")
        #expect(postSystemCommands.withLockedValue { $0 } == ["touch /tmp/a"])

        let zeroRetryCheck = HealthCheck(type: "ssh", user: "lume", password: "lume", timeout: 5, retries: 0, retryDelay: 0)
        #expect(try await runner.run(check: zeroRetryCheck, vmIP: "192.168.64.11") == false)
    }

    @MainActor
    @Test("Finalization rejects unexpected marker ownership for setup and diagnostics markers")
    func finalizationChecksBothMarkerOwners() async {
        for output in [
            "MARKER_OWNER=501:20\nDIAGNOSTICS_MARKER_OWNER=0:0\n",
            "MARKER_OWNER=0:0\nDIAGNOSTICS_MARKER_OWNER=501:20\n",
        ] {
            let executor = FallbackSSHExecutor(
                executeNIO: { _, _, _, _, _, _, _ in SSHResult(exitCode: 0, output: output) },
                executeSystem: { _, _, _, _, _, _, _ in SSHResult(exitCode: 0, output: output) }
            )
            let installer = UnattendedInstaller(sshExecutor: executor)
            await #expect(throws: UnattendedError.self) {
                try await installer.finalizeGuestSystemSetup(vmIP: "192.168.64.12", user: "lume", password: "lume")
            }
        }
    }
}
