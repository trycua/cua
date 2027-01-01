import AppKit
import Foundation

enum ClipboardSyncError: LocalizedError {
    case unavailable
    case emptyClipboard
    case contentTooLarge
    case transferFailed
    case guestCopyTimedOut
    case transferInProgress

    var errorDescription: String? {
        switch self {
        case .unavailable:
            return "Clipboard sync is waiting for guest SSH access."
        case .emptyClipboard:
            return "The clipboard does not contain supported text or image data."
        case .contentTooLarge:
            return "The clipboard content is too large to transfer."
        case .transferFailed:
            return "The clipboard transfer failed."
        case .guestCopyTimedOut:
            return "The VM did not copy new content. Select something in the VM and try again."
        case .transferInProgress:
            return "Another clipboard transfer is already in progress."
        }
    }
}

private enum ClipboardPayload: Equatable, Sendable {
    case text(String)
    case png(Data)

    var byteCount: Int {
        switch self {
        case .text(let value):
            return value.utf8.count
        case .png(let data):
            return data.count
        }
    }

    var kind: String {
        switch self {
        case .text: return "text"
        case .png: return "image"
        }
    }
}

/// Watches text and image clipboards and syncs bidirectionally over SSH.
/// Requires SSH/Remote Login to be enabled on the VM.
public actor ClipboardWatcher {
    private let vmName: String
    private let storage: String?
    private let macAddress: String?
    private var watchTask: Task<Void, Never>?
    private var isRunning = false

    private var lastHostPayload: ClipboardPayload?
    private var lastVMPayload: ClipboardPayload?
    private var pendingHostPayload: ClipboardPayload?
    private var lastHostChangeCount = 0
    private var lastVMChangeCount: Int?

    /// Runs a command in the guest. Tests replace it; nil uses SSH.
    typealias GuestCommand = @Sendable (_ command: String, _ timeout: TimeInterval) async throws
        -> SSHResult
    private let guestCommand: GuestCommand?

    // Cached SSH client to avoid reconnecting every poll cycle.
    private var cachedSSHClient: SSHClient?
    private var cachedIPAddress: String?
    private var sshCommandInProgress = false
    private var manualTransferInProgress = false
    private var manualTransferRequested = false
    private var automaticSyncInProgress = false

    // Error suppression to avoid flooding logs with repeated failures.
    private var consecutiveFailures = 0
    private var lastLoggedError: String?

    private static let pollInterval: TimeInterval = 1.0
    private static let backoffInterval: TimeInterval = 5.0
    private static let errorLogThreshold = 3
    private static let maxTextSize = 1_000_000
    private static let maxImageSize = 10_000_000

    public init(vmName: String, storage: String?, macAddress: String? = nil) {
        self.init(vmName: vmName, storage: storage, macAddress: macAddress, guestCommand: nil)
    }

    init(vmName: String, storage: String?, macAddress: String?, guestCommand: GuestCommand?) {
        self.vmName = vmName
        self.storage = storage
        self.macAddress = macAddress
        self.guestCommand = guestCommand
    }

    public func start() {
        guard !isRunning else { return }
        isRunning = true

        watchTask = Task { [weak self] in
            guard let self else { return }
            await self.initializeState()
            Logger.info("Clipboard sync started", metadata: ["vm": self.vmName])

            while !Task.isCancelled {
                await self.syncBidirectional()
                let interval = await self.currentPollInterval()
                try? await Task.sleep(for: .seconds(interval))
            }

            Logger.info("Clipboard sync stopped", metadata: ["vm": self.vmName])
        }
    }

    public func stop() {
        watchTask?.cancel()
        watchTask = nil
        isRunning = false
        cachedSSHClient = nil
        cachedIPAddress = nil
        pendingHostPayload = nil
    }

    /// Prevent the automatic watcher from changing either pasteboard between a
    /// manual action's baseline read, injected shortcut, and payload transfer.
    func beginManualTransfer() async throws {
        manualTransferRequested = true
        do {
            // A command may spend five seconds connecting before its normal
            // 30-second image timeout. Bound the wait without rejecting a
            // healthy in-flight poll at its documented ceiling.
            for _ in 0..<1_800 {
                try Task.checkCancellation()
                if !manualTransferInProgress && !automaticSyncInProgress {
                    manualTransferRequested = false
                    manualTransferInProgress = true
                    return
                }
                try await Task.sleep(for: .milliseconds(25))
            }
        } catch {
            manualTransferRequested = false
            throw error
        }
        manualTransferRequested = false
        throw ClipboardSyncError.transferInProgress
    }

    func endManualTransfer() {
        manualTransferInProgress = false
    }

    /// Immediately copies host text or image data into the guest clipboard.
    func pushHostClipboardToVM() async throws {
        let snapshot = await readHostClipboard()
        guard let payload = snapshot.payload else {
            throw ClipboardSyncError.emptyClipboard
        }
        try validateSize(of: payload)
        try await writePayloadToVM(payload)

        lastHostChangeCount = snapshot.changeCount
        lastHostPayload = payload
        lastVMPayload = payload
        pendingHostPayload = nil
        lastVMChangeCount = try? await readVMChangeCount()
    }

    /// Returns the current guest pasteboard generation for reliable Copy handling.
    func vmClipboardChangeCount() async throws -> Int {
        try await readVMChangeCount()
    }

    /// Immediately reads guest text or image data into the host clipboard.
    /// When a baseline is supplied, requires the guest's Copy command to
    /// advance the pasteboard generation before reading its payload.
    func pullVMClipboardToHost(after baseline: Int? = nil) async throws {
        if let baseline {
            try await waitForVMClipboardChange(after: baseline)
        }

        let payload = try await readPayloadFromVM()
        try validateSize(of: payload)
        lastVMPayload = payload
        pendingHostPayload = nil
        lastVMChangeCount = try? await readVMChangeCount()
        lastHostChangeCount = await writeHostClipboard(payload)
        lastHostPayload = payload
        resetFailureState()
    }

    func currentPollInterval() -> TimeInterval {
        consecutiveFailures >= Self.errorLogThreshold
            ? Self.backoffInterval
            : Self.pollInterval
    }

    func initializeState() async {
        let snapshot = await readHostClipboard()
        lastHostChangeCount = snapshot.changeCount
        lastHostPayload = snapshot.payload
        // Do not overwrite either side merely because the VM has just started.
        lastVMPayload = snapshot.payload
    }

    func syncBidirectional() async {
        // Manual Copy/Paste is a multi-step transaction. Do not let polling
        // overwrite a pasteboard or satisfy a change-count wait in the middle.
        guard !manualTransferRequested, !manualTransferInProgress, !automaticSyncInProgress else {
            return
        }
        automaticSyncInProgress = true
        defer { automaticSyncInProgress = false }

        let hostClipboard = await readHostClipboard()
        guard !manualTransferRequested else { return }
        if hostClipboard.changeCount != lastHostChangeCount {
            lastHostChangeCount = hostClipboard.changeCount
            if let payload = hostClipboard.payload,
               payload != lastHostPayload,
               payload != lastVMPayload,
               isValidSize(payload) {
                lastHostPayload = payload
                pendingHostPayload = payload
            }
        }

        // Retry host changes until SSH accepts them. Do not pull stale guest content
        // while a host-to-guest transfer is pending.
        if let pendingHostPayload {
            do {
                try await writePayloadToVM(pendingHostPayload)
                guard !manualTransferRequested else { return }
                lastVMPayload = pendingHostPayload
                self.pendingHostPayload = nil
                lastVMChangeCount = try? await readVMChangeCount()
                guard !manualTransferRequested else { return }
                resetFailureState()
            } catch {
                handleSyncError("Failed to sync clipboard to VM", error: error)
            }
            return
        }

        do {
            let currentChangeCount = try await readVMChangeCount()
            guard !manualTransferRequested else { return }
            guard let previousChangeCount = lastVMChangeCount else {
                lastVMChangeCount = currentChangeCount
                resetFailureState()
                return
            }
            guard currentChangeCount != previousChangeCount else {
                resetFailureState()
                return
            }

            let payload: ClipboardPayload
            do {
                payload = try await readPayloadFromVM()
            } catch {
                // The next poll retries a read that got no answer. One that got
                // an answer Lume cannot use would only get it again.
                if !Self.isWorthRetrying(error) { lastVMChangeCount = currentChangeCount }
                throw error
            }
            guard !manualTransferRequested else { return }
            lastVMChangeCount = currentChangeCount
            resetFailureState()
            guard payload != lastVMPayload,
                  payload != lastHostPayload,
                  isValidSize(payload) else {
                return
            }

            lastVMPayload = payload
            lastHostChangeCount = await writeHostClipboard(payload)
            lastHostPayload = payload
            Logger.debug("Clipboard synced from VM", metadata: [
                "vm": vmName,
                "kind": payload.kind,
                "size": "\(payload.byteCount)",
            ])
        } catch {
            handleSyncError("Failed to sync clipboard from VM", error: error)
        }
    }

    /// Whether reading the guest's clipboard again could end differently.
    private static func isWorthRetrying(_ error: Error) -> Bool {
        switch error {
        case ClipboardSyncError.emptyClipboard, SSHError.commandFailed: return false
        default: return true
        }
    }

    private func writePayloadToVM(_ payload: ClipboardPayload) async throws {
        let command: String
        let timeout: TimeInterval
        switch payload {
        case .text(let content):
            guard let data = content.data(using: .utf8) else {
                throw ClipboardSyncError.transferFailed
            }
            command = Self.guestTextWriteCommand(data)
            timeout = 10

        case .png(let data):
            let encoded = data.base64EncodedString()
            let path = "/tmp/lume-clipboard-\(UUID().uuidString).png"
            command = """
                base64 -D <<'LUME_CLIPBOARD_EOF' > '\(path)'
                \(encoded)
                LUME_CLIPBOARD_EOF
                /usr/bin/osascript -e 'set the clipboard to (read (POSIX file "\(path)") as «class PNGf»)'
                lume_status=$?
                rm -f '\(path)'
                exit $lume_status
                """
            timeout = 30
        }

        let result = try await executeSSHCommand(command: command, timeout: timeout)
        guard result.exitCode == 0 else {
            throw ClipboardSyncError.transferFailed
        }

        resetFailureState()
        Logger.debug("Clipboard synced to VM", metadata: [
            "vm": vmName,
            "kind": payload.kind,
            "size": "\(payload.byteCount)",
        ])
    }

    /// pbcopy and pbpaste take text for UTF-8 only in a UTF-8 locale, and a
    /// command run over SSH has no locale.
    private static let utf8Locale = "LC_ALL=en_US.UTF-8"

    /// Puts UTF-8 text on the guest's clipboard.
    static func guestTextWriteCommand(_ text: Data) -> String {
        let encoded = text.base64EncodedString()
        if encoded.count < 65_536 {
            return "printf '%s' '\(encoded)' | base64 -D | \(utf8Locale) pbcopy"
        }
        return """
            base64 -D <<'LUME_CLIPBOARD_EOF' | \(utf8Locale) pbcopy
            \(encoded)
            LUME_CLIPBOARD_EOF
            """
    }

    private func readVMChangeCount() async throws -> Int {
        let command =
            "osascript -l JavaScript -e 'ObjC.import(\"AppKit\"); $.NSPasteboard.generalPasteboard.changeCount'"
        let result = try await executeSSHCommand(command: command, timeout: 5)
        guard result.exitCode == 0,
              let value = Int(result.output.trimmingCharacters(in: .whitespacesAndNewlines)) else {
            throw ClipboardSyncError.transferFailed
        }
        return value
    }

    /// Wait for the guest pasteboard generation to advance after Command-C.
    /// This is internal so the timeout behavior can be regression-tested without
    /// requiring a VM or live SSH server.
    static func guestClipboardWaitCommand(
        after baseline: Int,
        attempts: Int = 25,
        changeCountExpression: String = "Number(pasteboard.changeCount)"
    ) -> String {
        let boundedAttempts = max(1, attempts)
        return """
            /usr/bin/osascript -l JavaScript -e '\
            ObjC.import("AppKit"); \
            ObjC.import("stdlib"); \
            const pasteboard = $.NSPasteboard.generalPasteboard; \
            const baseline = \(baseline); \
            const attempts = \(boundedAttempts); \
            for (let attempt = 0; attempt < attempts; attempt += 1) { \
              const current = \(changeCountExpression); \
              if (current !== baseline) { console.log(String(current)); $.exit(0); } \
              $.NSThread.sleepForTimeInterval(0.1); \
            } \
            $.exit(75);'
            """
    }

    /// Wait in one guest-side command instead of opening a new SSH connection
    /// for every poll. Besides being faster, this makes a missed guest shortcut
    /// an explicit timeout rather than allowing stale clipboard content through.
    private func waitForVMClipboardChange(after baseline: Int) async throws {
        let result: SSHResult
        do {
            result = try await executeSSHCommand(
                command: Self.guestClipboardWaitCommand(after: baseline),
                timeout: 5
            )
        } catch SSHError.timeout {
            throw ClipboardSyncError.guestCopyTimedOut
        }
        if result.exitCode == 75 {
            throw ClipboardSyncError.guestCopyTimedOut
        }
        guard result.exitCode == 0 else {
            throw ClipboardSyncError.transferFailed
        }
    }

    /// Prints the kind of the guest's clipboard content and the content in base64.
    static func guestReadCommand() -> String {
        let path = "/tmp/lume-clipboard-\(UUID().uuidString).png"
        return """
            if /usr/bin/osascript \\
              -e 'set imageData to the clipboard as «class PNGf»' \\
              -e 'set fileRef to open for access POSIX file "\(path)" with write permission' \\
              -e 'set eof fileRef to 0' \\
              -e 'write imageData to fileRef' \\
              -e 'close access fileRef' >/dev/null 2>&1; then
              printf 'IMAGE\\n'
              base64 < '\(path)'
            else
              printf 'TEXT\\n'
              \(utf8Locale) pbpaste | base64
            fi
            lume_status=$?
            rm -f '\(path)'
            exit $lume_status
            """
    }

    private func readPayloadFromVM() async throws -> ClipboardPayload {
        let result = try await executeSSHCommand(command: Self.guestReadCommand(), timeout: 30)
        guard result.exitCode == 0,
              let separator = result.output.firstIndex(of: "\n") else {
            throw ClipboardSyncError.transferFailed
        }

        let kind = result.output[..<separator].trimmingCharacters(in: .whitespacesAndNewlines)
        let encoded = String(result.output[result.output.index(after: separator)...])
        guard let data = Data(base64Encoded: encoded, options: .ignoreUnknownCharacters),
              !data.isEmpty else {
            throw ClipboardSyncError.emptyClipboard
        }

        switch kind {
        case "IMAGE":
            return .png(data)
        case "TEXT":
            guard let content = String(data: data, encoding: .utf8), !content.isEmpty else {
                throw ClipboardSyncError.emptyClipboard
            }
            return .text(content)
        default:
            throw ClipboardSyncError.transferFailed
        }
    }

    private func readHostClipboard() async -> (changeCount: Int, payload: ClipboardPayload?) {
        await MainActor.run {
            let pasteboard = NSPasteboard.general
            let payload: ClipboardPayload?

            if let png = pasteboard.data(forType: .png), !png.isEmpty {
                payload = .png(png)
            } else if let tiff = pasteboard.data(forType: .tiff),
                      let representation = NSBitmapImageRep(data: tiff),
                      let png = representation.representation(using: .png, properties: [:]) {
                payload = .png(png)
            } else if let content = pasteboard.string(forType: .string), !content.isEmpty {
                payload = .text(content)
            } else {
                payload = nil
            }
            return (pasteboard.changeCount, payload)
        }
    }

    private func writeHostClipboard(_ payload: ClipboardPayload) async -> Int {
        await MainActor.run {
            let pasteboard = NSPasteboard.general
            pasteboard.clearContents()
            switch payload {
            case .text(let content):
                pasteboard.setString(content, forType: .string)
            case .png(let data):
                pasteboard.setData(data, forType: .png)
                if let image = NSImage(data: data), let tiff = image.tiffRepresentation {
                    pasteboard.setData(tiff, forType: .tiff)
                }
            }
            return pasteboard.changeCount
        }
    }

    private func validateSize(of payload: ClipboardPayload) throws {
        guard isValidSize(payload) else {
            throw ClipboardSyncError.contentTooLarge
        }
    }

    private func isValidSize(_ payload: ClipboardPayload) -> Bool {
        switch payload {
        case .text:
            return payload.byteCount <= Self.maxTextSize
        case .png:
            return payload.byteCount <= Self.maxImageSize
        }
    }

    private func executeSSHCommand(
        command: String,
        timeout: TimeInterval
    ) async throws -> SSHResult {
        try Task.checkCancellation()
        guard !sshCommandInProgress else {
            throw ClipboardSyncError.transferInProgress
        }

        sshCommandInProgress = true
        defer { sshCommandInProgress = false }

        if let guestCommand { return try await guestCommand(command, timeout) }

        for attempt in 0..<2 {
            guard let sshClient = await getSSHClient() else {
                throw ClipboardSyncError.unavailable
            }
            do {
                let result = try await sshClient.execute(command: command, timeout: timeout)
                try Task.checkCancellation()
                return result
            } catch is CancellationError {
                throw CancellationError()
            } catch let error as SSHError {
                guard case .connectionFailed = error, attempt == 0,
                      !manualTransferRequested else {
                    throw error
                }
                cachedSSHClient = nil
                cachedIPAddress = nil
                Logger.debug(
                    "Retrying clipboard SSH command after a connection failure",
                    metadata: [
                        "vm": vmName,
                        "error": error.localizedDescription,
                    ])
                try await Task.sleep(for: .milliseconds(250))
            } catch {
                throw error
            }
        }

        throw ClipboardSyncError.transferFailed
    }

    private func handleSyncError(_ message: String, error: Error) {
        cachedSSHClient = nil
        consecutiveFailures += 1
        let errorDescription = error.localizedDescription

        if errorDescription != lastLoggedError {
            Logger.debug(message, metadata: [
                "vm": vmName,
                "error": errorDescription,
            ])
            lastLoggedError = errorDescription
        } else if consecutiveFailures == Self.errorLogThreshold {
            Logger.debug(
                "Clipboard sync errors repeating, suppressing further logs until resolved",
                metadata: ["vm": vmName]
            )
        }
    }

    /// Call when a poll got its answers from the guest, also when there was
    /// nothing to copy: the slower polling is only for a guest that fails.
    private func resetFailureState() {
        if consecutiveFailures >= Self.errorLogThreshold {
            Logger.debug("Clipboard sync recovered", metadata: ["vm": vmName])
        }
        consecutiveFailures = 0
        lastLoggedError = nil
    }

    private func getSSHClient() async -> SSHClient? {
        if let cachedSSHClient, cachedIPAddress != nil {
            return cachedSSHClient
        }

        do {
            let ipAddress: String?
            if let macAddress {
                ipAddress = await withCheckedContinuation { continuation in
                    DispatchQueue.global(qos: .userInitiated).async {
                        continuation.resume(
                            returning: DHCPLeaseParser.getIPAddress(forMAC: macAddress)
                        )
                    }
                }
            } else {
                let vmDetails = try await MainActor.run {
                    let controller = LumeController()
                    return try controller.getDetails(name: vmName, storage: storage)
                }
                guard vmDetails.status == "running", vmDetails.sshAvailable == true else {
                    return nil
                }
                ipAddress = vmDetails.ipAddress
            }

            guard let ipAddress, !ipAddress.isEmpty else {
                return nil
            }

            let client = SSHClient(
                host: ipAddress,
                port: 22,
                user: "lume",
                password: "lume",
                connectTimeout: 5
            )
            cachedSSHClient = client
            cachedIPAddress = ipAddress
            return client
        } catch {
            return nil
        }
    }
}
