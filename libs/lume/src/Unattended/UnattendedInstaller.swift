import Foundation

/// Orchestrates unattended macOS installation
@MainActor
final class UnattendedInstaller {
    // Publish the offline-created administrator to the VM's paired Recovery environment.
    static let recoveryUserMetadataRefreshCommand = "/usr/sbin/diskutil apfs updatePreboot / >/dev/null"

    private let injectedSSHExecutor: FallbackSSHExecutor?

    init(sshExecutor: FallbackSSHExecutor? = nil) {
        self.injectedSSHExecutor = sshExecutor
    }

    static var guestFinalizationScript: String {
        guestFinalizationScript(forUser: "lume")
    }

    static func guestFinalizationScript(forUser user: String) -> String {
        let escapedUser = SSH.shellEscape(user)
        var defaultsWrites: [String] = []
        for key in MacOSOfflineSetupPatcher.setupAssistantBoolKeys {
            defaultsWrites.append("    \"$@\" write \"$domain\" \(key) -bool true")
        }
        for entry in MacOSOfflineSetupPatcher.setupAssistantStringDefaults {
            defaultsWrites.append("    \"$@\" write \"$domain\" \(entry.key) -string \(SSH.shellEscape(entry.value))")
        }
        for key in MacOSOfflineSetupPatcher.setupAssistantProductVersionKeys {
            defaultsWrites.append("    \"$@\" write \"$domain\" \(key) -string \"$PRODUCT_VERSION\"")
        }
        defaultsWrites.append("    \"$@\" write \"$domain\" \(MacOSOfflineSetupPatcher.setupAssistantBuildVersionKey) -string \"$BUILD_VERSION\"")
        let defaultsBody = defaultsWrites.joined(separator: "\n")

        return """
        set -e
        /usr/bin/touch /var/db/.AppleSetupDone
        /usr/sbin/chown root:wheel /var/db/.AppleSetupDone
        /bin/chmod 644 /var/db/.AppleSetupDone
        /usr/bin/touch /var/db/.AppleDiagnosticsSetupDone
        /usr/sbin/chown root:wheel /var/db/.AppleDiagnosticsSetupDone
        /bin/chmod 644 /var/db/.AppleDiagnosticsSetupDone
        /usr/bin/defaults write /Library/Preferences/com.apple.loginwindow autoLoginUser -string \(escapedUser)
        /usr/bin/defaults write /Library/Preferences/com.apple.loginwindow GuestEnabled -bool false
        /usr/bin/defaults write /Library/Preferences/com.apple.loginwindow lastUser -string loggedIn
        /usr/bin/defaults write /Library/Preferences/com.apple.loginwindow lastUserName -string \(escapedUser)
        \(recoveryUserMetadataRefreshCommand)
        /bin/launchctl enable system/com.openssh.sshd
        if /usr/bin/pgrep -x "Setup Assistant" >/dev/null 2>&1; then
            /usr/bin/pkill -TERM -x "Setup Assistant" 2>/dev/null || true
            attempt=0
            while [ "$attempt" -lt 20 ] && /usr/bin/pgrep -x "Setup Assistant" >/dev/null 2>&1; do
                /bin/sleep 0.5
                attempt=$((attempt + 1))
            done
            if /usr/bin/pgrep -x "Setup Assistant" >/dev/null 2>&1; then
                /usr/bin/pkill -KILL -x "Setup Assistant" 2>/dev/null || true
                /bin/sleep 0.5
            fi
        fi
        /usr/bin/sudo -u \(escapedUser) -H /usr/bin/defaults -currentHost write com.apple.loginwindow MiniBuddyLaunch -bool false
        BUILD_VERSION="$(/usr/bin/sw_vers -buildVersion)"
        PRODUCT_VERSION="$(/usr/bin/sw_vers -productVersion)"
        test -n "$BUILD_VERSION"
        test -n "$PRODUCT_VERSION"
        apply_setup_assistant_defaults() {
            domain="$1"
            shift
        \(defaultsBody)
        }
        apply_setup_assistant_defaults /Library/Preferences/com.apple.SetupAssistant /usr/bin/defaults
        apply_setup_assistant_defaults com.apple.SetupAssistant /usr/bin/sudo -u \(escapedUser) -H /usr/bin/defaults
        /usr/bin/stat -f 'MARKER_OWNER=%u:%g' /var/db/.AppleSetupDone
        /usr/bin/stat -f 'DIAGNOSTICS_MARKER_OWNER=%u:%g' /var/db/.AppleDiagnosticsSetupDone
        """
    }

    /// Run unattended setup on a VM by patching the installed macOS disk offline.
    func install(
        vm: VM,
        config: UnattendedConfig,
        vncPort: Int = 0,
        noDisplay: Bool = false,
        debug: Bool = false,
        debugDir: String? = nil
    ) async throws {
        Logger.info("Starting offline unattended installation", metadata: [
            "vm": vm.name,
            "configBootCommandCount": "\(config.bootCommands.count)",
            "postSshCommandCount": "\(config.postSshCommands?.count ?? 0)",
            "verifyVncPort": "\(vncPort)",
            "compatNoDisplayFlag": "\(noDisplay)",
            "compatDebugFlag": "\(debug)",
            "compatDebugDir": debugDir ?? "default"
        ])

        try await materializeFirstBootState(vm: vm, vncPort: vncPort)

        let patcher = MacOSOfflineSetupPatcher()
        try patcher.patch(vm: vm)

        try await verifySetup(vm: vm, config: config, vncPort: vncPort)
    }

    private func materializeFirstBootState(vm: VM, vncPort: Int) async throws {
        Logger.info("Starting VM once to materialize first-boot state before offline patch", metadata: [
            "vm": vm.name
        ])

        var vmStartError: Error?
        let vmTask = Task {
            do {
                try await vm.run(
                    displayMode: .none,
                    sharedDirectories: [],
                    mount: nil,
                    vncPort: vncPort,
                    recoveryMode: false,
                    usbMassStoragePaths: []
                )
            } catch {
                vmStartError = error
                throw error
            }
        }

        try await Task.sleep(nanoseconds: 2_000_000_000)

        if let error = vmStartError {
            Logger.error("VM failed to start during first-boot materialization", metadata: [
                "error": error.localizedDescription
            ])
            throw error
        }

        do {
            let vmIP = try await waitForIPAddress(vm: vm, timeoutSeconds: 120)
            Logger.info("First-boot state materialized enough for offline patch", metadata: [
                "vm": vm.name,
                "ip": vmIP
            ])
        } catch {
            vmTask.cancel()
            try? await vm.stop()
            throw error
        }

        try await Task.sleep(nanoseconds: 10_000_000_000)

        Logger.info("Stopping VM before offline patch", metadata: ["vm": vm.name])
        vmTask.cancel()
        try? await vm.stop()
        try await Task.sleep(nanoseconds: 3_000_000_000)
    }

    private func verifySetup(vm: VM, config: UnattendedConfig, vncPort: Int) async throws {
        Logger.info("Starting VM to verify offline unattended setup", metadata: [
            "vm": vm.name
        ])

        var vmStartError: Error?
        let vmTask = Task {
            var attempts = 0
            let maxAttempts = 3
            while attempts < maxAttempts {
                do {
                    try await vm.run(
                        displayMode: .none,
                        sharedDirectories: [],
                        mount: nil,
                        vncPort: vncPort,
                        recoveryMode: false,
                        usbMassStoragePaths: []
                    )
                    return
                } catch {
                    let errorDescription = error.localizedDescription
                    if errorDescription.contains("auxiliary storage") || errorDescription.contains("Failed to lock") {
                        attempts += 1
                        if attempts < maxAttempts {
                            Logger.info("VM start failed due to auxiliary storage lock, retrying", metadata: [
                                "attempt": "\(attempts)/\(maxAttempts)",
                                "waitTime": "5s"
                            ])
                            try await Task.sleep(nanoseconds: 5_000_000_000)  // Wait 5 seconds before retry
                            continue
                        }
                    }
                    vmStartError = error
                    throw error
                }
            }
        }

        try await Task.sleep(nanoseconds: 2_000_000_000)

        if let error = vmStartError {
            Logger.error("VM failed to start", metadata: ["error": error.localizedDescription])
            throw error
        }

        do {
            let vmIP = try await waitForIPAddress(vm: vm, timeoutSeconds: 300)
            let healthCheck = config.healthCheck ?? HealthCheck(
                type: "ssh",
                user: "lume",
                password: "lume",
                timeout: 5,
                retries: 60,
                retryDelay: 5
            )

            Logger.info("Running offline setup health check", metadata: [
                "type": healthCheck.type,
                "ip": vmIP
            ])

            let sshExecutor = injectedSSHExecutor ?? FallbackSSHExecutor()
            let runner = HealthCheckRunner(sshExecutor: sshExecutor)
            let passed = try await runner.run(check: healthCheck, vmIP: vmIP)

            guard passed else {
                throw UnattendedError.healthCheckFailed("Health check '\(healthCheck.type)' failed")
            }

            try await finalizeGuestSystemSetup(
                vmIP: vmIP,
                user: healthCheck.user ?? "lume",
                password: healthCheck.password ?? "lume",
                sshExecutor: sshExecutor
            )

            if let postCommands = config.postSshCommands, !postCommands.isEmpty {
                Logger.info("Running post-SSH commands", metadata: ["count": "\(postCommands.count)"])
                try await runner.runPostSshCommands(
                    commands: postCommands,
                    vmIP: vmIP,
                    user: healthCheck.user ?? "lume",
                    password: healthCheck.password ?? "lume"
                )
                Logger.info("Post-SSH commands completed")
            }

            Logger.info("Offline unattended setup verified - stopping VM")
            vmTask.cancel()
            try? await vm.stop()
            Logger.info("VM stopped", metadata: ["name": vm.name])
        } catch {
            Logger.error("Offline unattended setup verification failed", metadata: [
                "error": error.localizedDescription
            ])
            vmTask.cancel()
            try? await vm.stop()
            Logger.info("VM stopped after failure", metadata: ["name": vm.name])
            throw error
        }
    }

    func finalizeGuestSystemSetup(
        vmIP: String,
        user: String,
        password: String,
        sshExecutor: FallbackSSHExecutor? = nil
    ) async throws {
        Logger.info("Finalizing guest system setup via SSH", metadata: [
            "host": vmIP,
            "user": user
        ])

        let executor = sshExecutor ?? injectedSSHExecutor ?? FallbackSSHExecutor()
        let script = Self.guestFinalizationScript(forUser: user)
        let encodedScript = Data(script.utf8).base64EncodedString()
        // sudo reads the password from the command's input: arguments show up in
        // the process list of the guest and, with the system ssh, of this host.
        let command = "/usr/bin/sudo -S /bin/sh -c '/bin/echo \(encodedScript) | /usr/bin/base64 -D | /bin/sh'"
        let result = try await executor.execute(
            host: vmIP,
            port: 22,
            user: user,
            password: password,
            command: command,
            standardInput: Data("\(password)\n".utf8),
            timeout: 60
        )

        guard result.exitCode == 0 else {
            throw UnattendedError.commandExecutionFailed(
                "Guest system finalization failed with exit code \(result.exitCode): \(result.output)"
            )
        }

        let outputLines = result.output.split(whereSeparator: \.isNewline)
        guard outputLines.contains("MARKER_OWNER=0:0") else {
            throw UnattendedError.commandExecutionFailed(
                "Guest setup marker has unexpected ownership: \(result.output)"
            )
        }

        guard outputLines.contains("DIAGNOSTICS_MARKER_OWNER=0:0") else {
            throw UnattendedError.commandExecutionFailed(
                "Guest diagnostics setup marker has unexpected ownership: \(result.output)"
            )
        }

        Logger.info("Guest system setup finalized via SSH", metadata: ["host": vmIP])
    }

    private func waitForIPAddress(vm: VM, timeoutSeconds: Int) async throws -> String {
        guard let macAddress = vm.vmDirContext.config.macAddress else {
            throw UnattendedError.healthCheckFailed("VM MAC address not available")
        }

        let deadline = Date().addingTimeInterval(TimeInterval(timeoutSeconds))
        while Date() < deadline {
            if let ip = DHCPLeaseParser.getIPAddress(forMAC: macAddress) {
                Logger.info("Found VM IP for offline setup verification", metadata: [
                    "vm": vm.name,
                    "ip": ip
                ])
                return ip
            }

            try await Task.sleep(nanoseconds: 5_000_000_000)
        }

        throw UnattendedError.healthCheckFailed("VM IP address not available after \(timeoutSeconds)s")
    }
}
