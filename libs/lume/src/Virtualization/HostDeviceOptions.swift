import ArgumentParser
import Foundation
import Virtualization

/// The sound device a run gives the guest.
enum AudioDevice: String, CaseIterable, Codable, ExpressibleByArgument, Sendable {
    /// A virtio sound device wired to the host's audio input and output
    /// (lume's historic behavior).
    case host
    /// A virtio sound device with one output stream and no sink: the guest
    /// gets a working audio output (and its clock), but the sound is
    /// discarded and no host audio device is opened. There is no input
    /// stream, so the guest has no microphone. For headless VMs whose apps
    /// need an audio output to play media.
    case nullOutput = "null-output"
    /// No sound device at all.
    case none

    /// The sound device configurations to attach, empty for `none`.
    func soundDevices() -> [VZAudioDeviceConfiguration] {
        switch self {
        case .host:
            let sound = VZVirtioSoundDeviceConfiguration()
            let input = VZVirtioSoundDeviceInputStreamConfiguration()
            input.source = VZHostAudioInputStreamSource()
            let output = VZVirtioSoundDeviceOutputStreamConfiguration()
            output.sink = VZHostAudioOutputStreamSink()
            sound.streams = [input, output]
            return [sound]
        case .nullOutput:
            let sound = VZVirtioSoundDeviceConfiguration()
            // A nil sink discards everything the guest plays.
            let output = VZVirtioSoundDeviceOutputStreamConfiguration()
            output.sink = nil
            sound.streams = [output]
            return [sound]
        case .none:
            return []
        }
    }

    /// The device to attach given `--audio-device` and the older
    /// `--no-audio-device` alias for `none`; rejects passing both.
    static func resolve(audioDevice: AudioDevice?, noAudioDevice: Bool) throws -> AudioDevice {
        if noAudioDevice {
            guard audioDevice == nil else { throw VMError.audioDeviceConflict }
            return .none
        }
        return audioDevice ?? .host
    }
}

/// Devices that connect the guest to the host's desktop session: a virtio
/// sound device, and a SPICE agent console port that shares the host
/// clipboard. By default both are attached and the sound device uses the
/// host's audio input and output. `lume run --audio-device null-output`
/// attaches a silent output-only sound device instead, and
/// `--audio-device none` (or `--no-audio-device`) / `--no-clipboard-device`
/// (or the run API's `audioDevice` / `noAudioDevice` / `noClipboardDevice`)
/// leave the devices out of the VM entirely.
struct HostDeviceOptions: Equatable, Sendable {
    /// The sound device to attach.
    var audio: AudioDevice = .host
    /// Attach the SPICE agent console port that shares the host clipboard,
    /// and allow lume's own clipboard sync over SSH.
    var clipboard: Bool = true

    /// Every host device attached (lume's historic behavior).
    static let all = HostDeviceOptions()

    /// Adds the selected host devices to `vzConfig`. A device that is not
    /// selected is not created at all, so the guest never sees it.
    func apply(to vzConfig: VZVirtualMachineConfiguration) {
        vzConfig.audioDevices = audio.soundDevices()

        if clipboard {
            let console = VZVirtioConsoleDeviceConfiguration()
            let port = VZVirtioConsolePortConfiguration()
            port.name = VZSpiceAgentPortAttachment.spiceAgentPortName
            let attachment = VZSpiceAgentPortAttachment()
            attachment.sharesClipboard = true
            port.attachment = attachment
            console.ports[0] = port
            vzConfig.consoleDevices.append(console)
        }
    }

    /// Rejects clipboard sync (`--clipboard`) on a run with the clipboard
    /// device turned off: that run shares no clipboard with the host.
    func validate(clipboardSync: Bool) throws {
        if clipboardSync && !clipboard {
            throw VMError.clipboardDeviceConflict
        }
    }
}
