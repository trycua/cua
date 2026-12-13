import Foundation
import Testing
import Virtualization

@testable import lume

@Test("Host audio and clipboard devices are attached by default")
func hostDevicesDefaultToAll() {
    let vzConfig = VZVirtualMachineConfiguration()
    HostDeviceOptions.all.apply(to: vzConfig)

    #expect(vzConfig.audioDevices.count == 1)
    let sound = vzConfig.audioDevices.first as? VZVirtioSoundDeviceConfiguration
    #expect(sound?.streams.count == 2)
    let inputs = sound?.streams.compactMap { $0 as? VZVirtioSoundDeviceInputStreamConfiguration }
    let outputs = sound?.streams.compactMap { $0 as? VZVirtioSoundDeviceOutputStreamConfiguration }
    #expect(inputs?.count == 1)
    #expect(inputs?.first?.source is VZHostAudioInputStreamSource)
    #expect(outputs?.count == 1)
    #expect(outputs?.first?.sink is VZHostAudioOutputStreamSink)

    #expect(vzConfig.consoleDevices.count == 1)
    let console = vzConfig.consoleDevices.first as? VZVirtioConsoleDeviceConfiguration
    let port = console?.ports[0]
    #expect(port?.name == VZSpiceAgentPortAttachment.spiceAgentPortName)
    #expect((port?.attachment as? VZSpiceAgentPortAttachment)?.sharesClipboard == true)
}

@Test("Turning off the audio device leaves no sound device in the VM")
func noAudioDevice() {
    let vzConfig = VZVirtualMachineConfiguration()
    HostDeviceOptions(audio: .none, clipboard: true).apply(to: vzConfig)

    #expect(vzConfig.audioDevices.isEmpty)
    #expect(vzConfig.consoleDevices.count == 1)
}

@Test("Turning off the clipboard device leaves no SPICE agent port in the VM")
func noClipboardDevice() {
    let vzConfig = VZVirtualMachineConfiguration()
    HostDeviceOptions(audio: .host, clipboard: false).apply(to: vzConfig)

    #expect(vzConfig.audioDevices.count == 1)
    #expect(vzConfig.consoleDevices.isEmpty)
}

@Test("Turning off both leaves neither device and keeps other console devices")
func noHostDevices() {
    let vzConfig = VZVirtualMachineConfiguration()
    let other = VZVirtioConsoleDeviceConfiguration()
    vzConfig.consoleDevices = [other]
    HostDeviceOptions(audio: .none, clipboard: false).apply(to: vzConfig)

    #expect(vzConfig.audioDevices.isEmpty)
    #expect(vzConfig.consoleDevices.count == 1)
    #expect(vzConfig.consoleDevices.first === other)
}

@Test("Clipboard sync is rejected when the clipboard device is off")
func clipboardSyncConflict() throws {
    try HostDeviceOptions.all.validate(clipboardSync: true)
    try HostDeviceOptions(audio: .host, clipboard: false).validate(clipboardSync: false)
    #expect(throws: VMError.self) {
        try HostDeviceOptions(audio: .host, clipboard: false).validate(clipboardSync: true)
    }
}

@MainActor
@Test("The native-display clipboard sync stays off without the clipboard device")
func nativeClipboardSyncNeedsClipboardDevice() {
    #expect(
        !VM.shouldStartClipboardWatcher(
            displayMode: .native,
            osType: "macOS",
            explicitlyRequested: false,
            clipboardAllowed: false
        )
    )
    #expect(
        !VM.shouldStartClipboardWatcher(
            displayMode: .vnc,
            osType: "macOS",
            explicitlyRequested: true,
            clipboardAllowed: false
        )
    )
}

@MainActor
@Test("lume run keeps both host devices unless asked otherwise")
func runParsesHostDeviceFlags() throws {
    let plain = try #require(try Lume.parseAsRoot(["run", "vm"]) as? Run)
    #expect(try plain.hostDevices == .all)

    let hardened = try #require(
        try Lume.parseAsRoot(["run", "vm", "--no-audio-device", "--no-clipboard-device"]) as? Run)
    #expect(try hardened.hostDevices == HostDeviceOptions(audio: .none, clipboard: false))

    let audioOnly = try #require(try Lume.parseAsRoot(["run", "vm", "--no-audio-device"]) as? Run)
    #expect(try audioOnly.hostDevices == HostDeviceOptions(audio: .none, clipboard: true))
}

@MainActor
@Test("lume run rejects --clipboard with --no-clipboard-device")
func runRejectsClipboardWithoutDevice() {
    #expect(throws: (any Error).self) {
        _ = try Lume.parseAsRoot(["run", "vm", "--clipboard", "--no-clipboard-device"])
    }
}

@Test("The run API reads the host device options")
func runRequestHostDevices() throws {
    func decode(_ json: String) throws -> RunVMRequest {
        try JSONDecoder().decode(RunVMRequest.self, from: Data(json.utf8))
    }
    #expect(try decode("{}").validatedHostDevices() == .all)
    #expect(
        try decode(#"{"noAudioDevice": true, "noClipboardDevice": true}"#).validatedHostDevices()
            == HostDeviceOptions(audio: .none, clipboard: false))
    #expect(
        try decode(#"{"noClipboardDevice": false}"#).validatedHostDevices() == .all)
    #expect(throws: VMError.self) {
        try decode(#"{"clipboard": true, "noClipboardDevice": true}"#).validatedHostDevices()
    }
}

@Test("The null-output audio device has one silent output stream and no input")
func nullOutputAudioDevice() throws {
    let vzConfig = VZVirtualMachineConfiguration()
    HostDeviceOptions(audio: .nullOutput, clipboard: true).apply(to: vzConfig)

    #expect(vzConfig.audioDevices.count == 1)
    let sound = try #require(vzConfig.audioDevices.first as? VZVirtioSoundDeviceConfiguration)
    #expect(sound.streams.count == 1)
    let output = try #require(sound.streams.first as? VZVirtioSoundDeviceOutputStreamConfiguration)
    #expect(output.sink == nil)
    #expect(!sound.streams.contains { $0 is VZVirtioSoundDeviceInputStreamConfiguration })
    #expect(vzConfig.consoleDevices.count == 1)
}

@Test("Each audio device choice builds the expected sound devices")
func audioDeviceSoundDevices() {
    #expect(AudioDevice.host.soundDevices().count == 1)
    #expect(AudioDevice.nullOutput.soundDevices().count == 1)
    #expect(AudioDevice.none.soundDevices().isEmpty)
    #expect(AudioDevice.allCases.map(\.rawValue) == ["host", "null-output", "none"])
}

@Test("--no-audio-device resolves to none and conflicts with --audio-device")
func audioDeviceResolve() throws {
    #expect(try AudioDevice.resolve(audioDevice: nil, noAudioDevice: false) == .host)
    #expect(try AudioDevice.resolve(audioDevice: .nullOutput, noAudioDevice: false) == .nullOutput)
    #expect(try AudioDevice.resolve(audioDevice: nil, noAudioDevice: true) == .none)
    for device in AudioDevice.allCases {
        #expect(throws: VMError.self) {
            try AudioDevice.resolve(audioDevice: device, noAudioDevice: true)
        }
    }
}

@MainActor
@Test("lume run parses --audio-device")
func runParsesAudioDevice() throws {
    func hostDevices(_ args: [String]) throws -> HostDeviceOptions {
        try #require(try Lume.parseAsRoot(["run", "vm"] + args) as? Run).hostDevices
    }
    #expect(try hostDevices([]).audio == .host)
    #expect(try hostDevices(["--audio-device", "host"]) == .all)
    #expect(
        try hostDevices(["--audio-device", "null-output"])
            == HostDeviceOptions(audio: .nullOutput, clipboard: true))
    #expect(
        try hostDevices(["--audio-device", "none", "--no-clipboard-device"])
            == HostDeviceOptions(audio: .none, clipboard: false))
    #expect(try hostDevices(["--no-audio-device"]) == HostDeviceOptions(audio: .none, clipboard: true))
}

@MainActor
@Test("lume run rejects an unknown --audio-device and --audio-device with --no-audio-device")
func runRejectsBadAudioDevice() {
    #expect(throws: (any Error).self) {
        _ = try Lume.parseAsRoot(["run", "vm", "--audio-device", "speakers"])
    }
    for value in ["host", "null-output", "none"] {
        #expect(throws: (any Error).self) {
            _ = try Lume.parseAsRoot(["run", "vm", "--no-audio-device", "--audio-device", value])
        }
    }
}

@Test("The run API reads audioDevice")
func runRequestAudioDevice() throws {
    func decode(_ json: String) throws -> RunVMRequest {
        try JSONDecoder().decode(RunVMRequest.self, from: Data(json.utf8))
    }
    #expect(try decode(#"{"audioDevice": "host"}"#).validatedHostDevices() == .all)
    #expect(
        try decode(#"{"audioDevice": "null-output"}"#).validatedHostDevices()
            == HostDeviceOptions(audio: .nullOutput, clipboard: true))
    #expect(
        try decode(#"{"audioDevice": "none"}"#).validatedHostDevices()
            == HostDeviceOptions(audio: .none, clipboard: true))
    #expect(
        try decode(#"{"noAudioDevice": false, "audioDevice": "null-output"}"#).validatedHostDevices().audio
            == .nullOutput)
    #expect(throws: (any Error).self) {
        try decode(#"{"audioDevice": "speakers"}"#).validatedHostDevices()
    }
    #expect(throws: VMError.self) {
        try decode(#"{"noAudioDevice": true, "audioDevice": "none"}"#).validatedHostDevices()
    }
}
