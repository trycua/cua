import Foundation

/// Orchestrates unattended macOS installation
@MainActor
final class UnattendedInstaller {
    // Publish the offline-created administrator to the VM's paired Recovery environment.
    static let recoveryUserMetadataRefreshCommand = "/usr/sbin/diskutil apfs updatePreboot / >/dev/null"

    static var guestFinalizationScript: String {
        """
        set -e
        /usr/bin/touch /var/db/.AppleSetupDone
        /usr/sbin/chown root:wheel /var/db/.AppleSetupDone
        /bin/chmod 644 /var/db/.AppleSetupDone
        /usr/bin/defaults write /Library/Preferences/com.apple.loginwindow autoLoginUser -string lume
        /usr/bin/defaults write /Library/Preferences/com.apple.loginwindow GuestEnabled -bool false
        /usr/bin/defaults write /Library/Preferences/com.apple.loginwindow lastUser -string loggedIn
        /usr/bin/defaults write /Library/Preferences/com.apple.loginwindow lastUserName -string lume
        /usr/bin/defaults write /Library/Preferences/com.apple.SetupAssistant DidSeeCloudSetup -bool true
        /usr/bin/defaults write /Library/Preferences/com.apple.SetupAssistant DidSeePrivacy -bool true
        /usr/bin/defaults write /Library/Preferences/com.apple.SetupAssistant DidSeeSiriSetup -bool true
        /usr/bin/defaults write /Library/Preferences/com.apple.SetupAssistant DidSeeTouchIDSetup -bool true
        /usr/bin/defaults write /Library/Preferences/com.apple.SetupAssistant DidSeeTrueToneSetup -bool true
        \(recoveryUserMetadataRefreshCommand)
        /bin/launchctl enable system/com.openssh.sshd
        /usr/bin/stat -f 'MARKER_OWNER=%u:%g' /var/db/.AppleSetupDone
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

    /// Stops a VM running in a background `vm.run` task cleanly: requests an
    /// in-process-only stop first so `VM.run` exits its lifecycle wait normally
    /// without throwing `CancellationError` (and never signals another process),
    /// falls back to cancelling `runTask` if no running or paused in-process
    /// service is active, awaits `runTask` so session teardown and config-lock
    /// release finish before returning, and propagates stop failures or
    /// non-cancellation background run failures.
    static func stopRunningVM(_ vm: VM, runTask: Task<Void, Error>) async throws {
        // Run cleanup in an unstructured MainActor task so an already-cancelled caller
        // does not interrupt `waitForStart()`'s sleep loop or abort teardown mid-way.
        try await Task { @MainActor in
            var stopError: Error?
            do {
                let stopped = try await vm.stopInProcess()
                if !stopped {
                    runTask.cancel()
                }
            } catch {
                stopError = error
                runTask.cancel()
            }

            let runResult = await runTask.result

            if let stopError {
                throw stopError
            }
            switch runResult {
            case .success, .failure(is CancellationError):
                return
            case .failure(let error):
                throw error
            }
        }.value

        try Task.checkCancellation()
    }

    /// Best-effort teardown for error and cancellation paths that already have a
    /// primary error to propagate. Never signals another process.
    /// Returns `true` if a running in-process VM service was stopped cleanly.
    @discardableResult
    private static func cleanupRunningVM(_ vm: VM, runTask: Task<Void, Error>) async -> Bool {
        await Task { @MainActor in
            var stoppedService = false
            do {
                let stopped = try await vm.stopInProcess()
                stoppedService = stopped
                if !stopped {
                    runTask.cancel()
                }
            } catch {
                Logger.error(
                    "Failed to stop VM during cleanup",
                    metadata: ["vm": vm.name, "error": error.localizedDescription])
                runTask.cancel()
            }
            _ = await runTask.result
            return stoppedService
        }.value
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
            } catch is CancellationError {
                throw CancellationError()
            } catch {
                vmStartError = error
                throw error
            }
        }

        do {
            try await Task.sleep(nanoseconds: 2_000_000_000)
        } catch {
            await Self.cleanupRunningVM(vm, runTask: vmTask)
            throw error
        }

        if let error = vmStartError {
            _ = await vmTask.result
            Logger.error("VM failed to start during first-boot materialization", metadata: [
                "error": error.localizedDescription
            ])
            throw error
        }

        do {
            let vmIP = try await Self.waitForIPAddress(
                vm: vm,
                timeoutSeconds: 120,
                backgroundError: { vmStartError }
            )
            Logger.info("First-boot state materialized enough for offline patch", metadata: [
                "vm": vm.name,
                "ip": vmIP
            ])

            try await Task.sleep(nanoseconds: 10_000_000_000)
        } catch {
            await Self.cleanupRunningVM(vm, runTask: vmTask)
            throw error
        }

        Logger.info("Stopping VM before offline patch", metadata: ["vm": vm.name])
        try await Self.stopRunningVM(vm, runTask: vmTask)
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
                try Task.checkCancellation()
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
                } catch is CancellationError {
                    throw CancellationError()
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

        do {
            try await Task.sleep(nanoseconds: 2_000_000_000)
        } catch {
            await Self.cleanupRunningVM(vm, runTask: vmTask)
            throw error
        }

        if let error = vmStartError {
            _ = await vmTask.result
            Logger.error("VM failed to start", metadata: ["error": error.localizedDescription])
            throw error
        }

        do {
            let vmIP = try await Self.waitForIPAddress(
                vm: vm,
                timeoutSeconds: 300,
                backgroundError: { vmStartError }
            )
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

            let runner = HealthCheckRunner()
            let passed = try await runner.run(check: healthCheck, vmIP: vmIP) {
                if let error = vmStartError {
                    throw error
                }
            }

            guard passed else {
                throw UnattendedError.healthCheckFailed("Health check '\(healthCheck.type)' failed")
            }

            try await finalizeGuestSystemSetup(
                vmIP: vmIP,
                user: healthCheck.user ?? "lume",
                password: healthCheck.password ?? "lume"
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
        } catch is CancellationError {
            Logger.info("Offline unattended setup verification cancelled", metadata: ["vm": vm.name])
            await Self.cleanupRunningVM(vm, runTask: vmTask)
            throw CancellationError()
        } catch {
            Logger.error("Offline unattended setup verification failed", metadata: [
                "error": error.localizedDescription
            ])
            if await Self.cleanupRunningVM(vm, runTask: vmTask) {
                Logger.info("VM stopped after failure", metadata: ["name": vm.name])
            }
            throw error
        }

        Logger.info("Offline unattended setup verified - stopping VM")
        try await Self.stopRunningVM(vm, runTask: vmTask)
        Logger.info("VM stopped", metadata: ["name": vm.name])
    }

    private func finalizeGuestSystemSetup(vmIP: String, user: String, password: String) async throws {
        Logger.info("Finalizing guest system setup via SSH", metadata: [
            "host": vmIP,
            "user": user
        ])

        let sshClient = SSHClient(host: vmIP, port: 22, user: user, password: password)
        let escapedPassword = password.replacingOccurrences(of: "'", with: "'\\''")
        let script = Self.guestFinalizationScript
        let encodedScript = Data(script.utf8).base64EncodedString()
        let command = "printf '%s\\n' '\(escapedPassword)' | /usr/bin/sudo -S /bin/sh -c '/bin/echo \(encodedScript) | /usr/bin/base64 -D | /bin/sh'"
        let result = try await sshClient.execute(command: command, timeout: 60)

        guard result.exitCode == 0 else {
            throw UnattendedError.commandExecutionFailed(
                "Guest system finalization failed with exit code \(result.exitCode): \(result.output)"
            )
        }

        guard result.output.contains("MARKER_OWNER=0:0") else {
            throw UnattendedError.commandExecutionFailed(
                "Guest setup marker has unexpected ownership: \(result.output)"
            )
        }

        Logger.info("Guest system setup finalized via SSH", metadata: ["host": vmIP])
    }

    static func waitForIPAddress(
        vm: VM,
        timeoutSeconds: Int,
        pollInterval: Duration = .seconds(5),
        ipLookup: @MainActor (String) -> String? = { DHCPLeaseParser.getIPAddress(forMAC: $0) },
        backgroundError: @MainActor () -> Error? = { nil }
    ) async throws -> String {
        if let error = backgroundError() {
            throw error
        }
        guard let macAddress = vm.vmDirContext.config.macAddress else {
            throw UnattendedError.healthCheckFailed("VM MAC address not available")
        }

        let deadline = Date().addingTimeInterval(TimeInterval(timeoutSeconds))
        while Date() < deadline {
            if let error = backgroundError() {
                throw error
            }
            if vm.hasRunningService, let ip = ipLookup(macAddress) {
                Logger.info("Found VM IP for offline setup verification", metadata: [
                    "vm": vm.name,
                    "ip": ip
                ])
                return ip
            }

            try await Task.sleep(for: pollInterval)
        }

        if let error = backgroundError() {
            throw error
        }

        throw UnattendedError.healthCheckFailed("VM IP address not available after \(timeoutSeconds)s")
    }
}
