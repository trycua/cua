import ArgumentParser
import Foundation
import Virtualization

struct Run: AsyncParsableCommand {
    static let configuration = CommandConfiguration(
        abstract: "Run a virtual machine"
    )

    @Argument(
        help: "Name of the virtual machine or image to pull and run (format: name or name:tag)",
        completion: .custom(completeVMName))
    var name: String

    @Option(
        help: "Local viewer to open: 'vnc', 'native', or 'none'. The VNC server remains available in every mode."
    )
    var display: DisplayMode = .native

    @Flag(
        name: [.customShort("d"), .customLong("no-display")],
        help: "Compatibility alias for --display none"
    )
    var noDisplay: Bool = false

    @Flag(
        name: .customLong("detach"),
        help: "Run the VM in the background and return immediately"
    )
    var detach: Bool = false

    @Option(
        name: .customLong("log-file"),
        help: "Log path for --detach (default: ~/Library/Logs/lume/{vm}.log)"
    )
    var logFile: String?

    @Option(
        name: [.customLong("shared-dir")],
        help:
            "Directory to share with the VM. Can be just a path for read-write access (e.g. ~/src) or path:tag where tag is 'ro' for read-only or 'rw' for read-write (e.g. ~/src:ro)"
    )
    var sharedDirectories: [String] = []

    @Option(
        help:
            "For Linux VMs only, a read-only disk image to attach to the VM (e.g. --mount=\"ubuntu.iso\")",
        completion: .file())
    var mount: String?

    @Option(
        name: [.customLong("usb-storage")],
        help: "Disk image to attach as a USB mass storage device (e.g. --usb-storage=\"disk.img\")",
        completion: .file())
    var usbStorageDevices: [String] = []

    @Option(
        name: [.customLong("disk")],
        help: "Disk image to attach as a read-write virtio-blk device (e.g. --disk=\"scratch.img\")",
        completion: .file())
    var additionalDisks: [String] = []

    @Option(help: "Github Container Registry to pull the images from. Defaults to ghcr.io")
    var registry: String = "ghcr.io"

    @Option(help: "Organization to pull the images from. Defaults to trycua")
    var organization: String = "trycua"

    @Option(
        name: .customLong("vnc"),
        help:
            "VNC server policy: 'enabled' (default) or 'disabled'. 'disabled' starts the VM with no VNC listener and reports a null vncUrl."
    )
    var vnc: VNCPolicy = .enabled

    @Option(
        name: [.customLong("vnc-port")],
        help: "Port to use for the VNC server. Defaults to 0 (auto-assign)")
    var vncPort: Int = 0

    @Option(
        name: [.customLong("vnc-password")],
        help: "Password for the VNC server. Defaults to a random password. Other local users can read command arguments: prefer the LUME_VNC_PASSWORD environment variable. VNC uses only the first 8 characters.")
    var vncPassword: String?

    @Option(
        name: [.customLong("vnc-listen")],
        help: "Who can reach the VNC server: 'loopback' (default; this Mac only) or 'all' (every network interface, including the guest, the LAN and VPNs)")
    var vncListen: VNCListen = .loopback

    @Option(help: "For MacOS VMs only, boot into the VM in recovery mode")
    var recoveryMode: Bool = false

    @Option(name: .customLong("storage"), help: "VM storage location to use or direct path to VM location")
    var storage: String?

    @Option(
        name: .customLong("disk-path"),
        help: "Override path to disk image file. When set, uses this file instead of the default disk.img in the VM directory.",
        completion: .file())
    var diskPath: String?

    @Option(
        name: .customLong("nvram-path"),
        help: "Override path to NVRAM file. When set, uses this file instead of the default nvram.bin in the VM directory.",
        completion: .file())
    var nvramPath: String?

    @Option(
        name: .customLong("network"),
        help: "Optional network override: 'nat', 'bridged', 'bridged:<interface>' (e.g. 'bridged:en0'), or 'gateway:<socket path>' (a Cua network gateway's datagram socket). Defaults to the VM's configured mode.")
    var network: String?

    @Flag(
        name: .customLong("clipboard"),
        help: "Enable bidirectional clipboard sync via SSH. This is automatic for native macOS display."
    )
    var clipboard: Bool = false

    @Option(
        name: .customLong("audio-device"),
        help: "Sound device for the guest: 'host' (default; host audio input and output), 'null-output' (an output-only device that discards the sound: guest apps can play audio, nothing reaches the host speakers, and there is no microphone), or 'none' (no sound device)."
    )
    var audioDevice: AudioDevice?

    @Flag(
        name: .customLong("no-audio-device"),
        help: "Alias for '--audio-device none': leave the virtio sound device out of the VM, so the guest has no audio device. Cannot be combined with --audio-device."
    )
    var noAudioDevice: Bool = false

    @Flag(
        name: .customLong("no-clipboard-device"),
        help: "Leave the clipboard-sharing device (SPICE agent port) out of the VM and turn off clipboard sync, so the guest shares no clipboard with the host. Cannot be combined with --clipboard."
    )
    var noClipboardDevice: Bool = false

    var hostDevices: HostDeviceOptions {
        get throws {
            HostDeviceOptions(
                audio: try AudioDevice.resolve(audioDevice: audioDevice, noAudioDevice: noAudioDevice),
                clipboard: !noClipboardDevice)
        }
    }

    @Option(
        name: .customLong("time-vsock"),
        help:
            "Serve the host's UTC time to the guest on this vsock port (adds a virtio socket device). Each guest connection to the host (CID 2) on the port receives one line, 'time-v1 <seconds> <nanoseconds>', for guests that have no clock to read at boot. Off by default."
    )
    var timeVsock: UInt32?

    @Option(
        name: .customLong("vsock-unix"),
        help:
            "Carry guest vsock connections on PORT to the host Unix stream socket at PATH, as PORT=PATH (adds a virtio socket device). Repeatable. The guest connects to the host (CID 2) on PORT; each connection opens a new connection to PATH, so a host service that restarts is reached without restarting the VM. PATH must be an absolute path to a socket (symbolic links are refused). At most 8 connections per port at a time."
    )
    var vsockUnix: [String] = []

    var parsedVsockUnixForwards: [VsockUnixForward] {
        get throws {
            try vsockUnix.map { argument in
                do {
                    return try VsockUnixForward(argument: argument)
                } catch let error as VsockUnixForwardError {
                    throw ValidationError(error.description)
                }
            }
        }
    }

    private var parsedNetworkMode: NetworkMode? {
        get throws {
            guard let network else {
                return nil
            }
            guard let mode = NetworkMode.parse(network) else {
                throw ValidationError(
                    "Invalid network mode '\(network)'. Expected 'nat', 'bridged', 'bridged:<interface>' or 'gateway:<socket path>'."
                )
            }
            return mode
        }
    }

    var parsedSharedDirectories: [SharedDirectory] {
        get throws { try sharedDirectories.map(Self.parseSharedDirectory) }
    }

    /// Parses `PATH`, `PATH:ro` or `PATH:rw`.
    static func parseSharedDirectory(_ argument: String) throws -> SharedDirectory {
        // Empty parts are kept: ":ro" has no path, it is not a path named "ro".
        let components = argument.split(
            separator: ":", maxSplits: 1, omittingEmptySubsequences: false)
        let hostPath = String(components[0])
        guard !hostPath.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw ValidationError(
                "Invalid --shared-dir '\(argument)': the path is empty. Expected PATH, PATH:ro or PATH:rw.")
        }

        let readOnly: Bool
        switch components.count == 1 ? "rw" : components[1].lowercased() {
        case "ro":
            readOnly = true
        case "rw":
            readOnly = false
        default:
            throw ValidationError(
                "Invalid --shared-dir '\(argument)': the part after ':' must be 'ro' for read-only or 'rw' for read-write."
            )
        }

        return SharedDirectory(
            hostPath: hostPath,
            tag: VZVirtioFileSystemDeviceConfiguration.macOSGuestAutomountTag,
            readOnly: readOnly
        )
    }

    private var parsedUSBStorageDevices: [Path] {
        usbStorageDevices.map { Path($0) }
    }

    private var parsedAdditionalDisks: [Path] {
        additionalDisks.map { Path($0) }
    }

    init() {
    }

    func validate() throws {
        // Checked here so --detach reports a bad value instead of starting a
        // background process that fails.
        _ = try parsedSharedDirectories
        _ = try parsedNetworkMode
        if clipboard && noClipboardDevice {
            throw ValidationError("'--clipboard' cannot be combined with '--no-clipboard-device'.")
        }
        if noAudioDevice && audioDevice != nil {
            throw ValidationError("'--no-audio-device' cannot be combined with '--audio-device'.")
        }
        if let timeVsock, !GuestTimeService.isValidPort(timeVsock) {
            throw ValidationError(
                "Invalid --time-vsock port \(timeVsock). Expected 1 to \(GuestTimeService.validPorts.upperBound).")
        }
        do {
            try VsockUnixForward.validate(parsedVsockUnixForwards, guestTimePort: timeVsock)
        } catch let error as VsockUnixForwardError {
            throw ValidationError(error.description)
        }
        if let option = VNCPolicy.conflictingOption(
            policy: vnc,
            displayMode: DisplayMode.resolve(requested: display, noDisplay: noDisplay),
            vncPort: vncPort,
            vncPassword: vncPassword,
            vncListen: vncListen
        ) {
            throw ValidationError(
                "'--vnc disabled' starts no VNC server, so it cannot be combined with '\(option)'.")
        }
    }

    @MainActor
    func run() async throws {
        let vncPassword = vncPassword ?? VNCPassword.takeFromEnvironment()
        if detach {
            let result = try DetachedVMRunner.launch(
                vmName: name, logPath: logFile, vncPassword: vncPassword)
            print("Started '\(name)' in the background (PID \(result.processIdentifier)).")
            print("Log: \(result.logURL.path)")
            return
        }

        // Record telemetry
        let displayMode = DisplayMode.resolve(requested: display, noDisplay: noDisplay)
        TelemetryClient.shared.record(event: TelemetryEvent.run, properties: [
            "headless": displayMode == .none
        ])

        try await runVM(displayMode: displayMode, vncPassword: vnc.isEnabled ? vncPassword : nil)
    }

    @MainActor
    private func runVM(displayMode: DisplayMode, vncPassword: String?) async throws {
        try await LumeController().runVM(
            name: name,
            noDisplay: noDisplay,
            displayMode: displayMode,
            sharedDirectories: parsedSharedDirectories,
            mount: mount.map { Path($0) },
            registry: registry,
            organization: organization,
            vncPort: vncPort,
            vncPassword: vncPassword,
            vncListen: vncListen,
            recoveryMode: recoveryMode,
            storage: storage,
            diskPath: diskPath.map { Path($0) },
            nvramPath: nvramPath.map { Path($0) },
            usbMassStoragePaths: parsedUSBStorageDevices.isEmpty ? nil : parsedUSBStorageDevices,
            additionalDiskPaths: parsedAdditionalDisks.isEmpty ? nil : parsedAdditionalDisks,
            networkMode: parsedNetworkMode,
            clipboard: clipboard,
            vncPolicy: vnc,
            hostDevices: hostDevices,
            guestTimePort: timeVsock,
            vsockUnixForwards: parsedVsockUnixForwards
        )
    }
}
