import Foundation

/// Free space on the host volume that holds a file.
protocol HostVolumeSpaceProbe {
    /// The volume holding `url` and the bytes it can still allocate, or nil
    /// when that cannot be determined.
    func volume(of url: URL) -> (volume: URL, availableBytes: UInt64)?
}

protocol HostVolumeResourceReader: Sendable {
    /// The volume holding `url` and the capacities Foundation reports for it.
    func resources(of url: URL) -> HostVolumeResources?
}

struct HostVolumeResources: Sendable {
    let volume: URL
    let importantUsage: Int64?
    let standardCapacity: Int?
}

struct FoundationHostVolumeResourceReader: HostVolumeResourceReader {
    func resources(of url: URL) -> HostVolumeResources? {
        guard
            let values = try? url.resourceValues(forKeys: [
                .volumeURLKey, .volumeAvailableCapacityForImportantUsageKey,
                .volumeAvailableCapacityKey,
            ]),
            let volume = values.volume
        else { return nil }
        return HostVolumeResources(
            volume: volume,
            importantUsage: values.volumeAvailableCapacityForImportantUsage,
            standardCapacity: values.volumeAvailableCapacity)
    }
}

struct FoundationHostVolumeSpaceProbe: HostVolumeSpaceProbe {
    var reader: any HostVolumeResourceReader = FoundationHostVolumeResourceReader()

    func volume(of url: URL) -> (volume: URL, availableBytes: UInt64)? {
        guard
            let resources = reader.resources(of: url),
            let available = HostDiskSpace.availableCapacity(
                importantUsage: resources.importantUsage,
                standardCapacity: resources.standardCapacity)
        else { return nil }
        return (resources.volume, available)
    }
}

/// The host room a writable VM start needs.
///
/// A guest write into a sparse disk image, or into blocks an APFS clone still
/// shares with its source, allocates new blocks on the host volume. The guest
/// sees only the image's logical free space, so when the host volume fills,
/// its writes fail and its file system is damaged (#2767). A start therefore
/// needs `reserveBytes` free on each volume holding a writable disk, or the
/// disks' whole logical size when that is smaller.
enum HostDiskSpace {
    static let reserveBytes: UInt64 = 2 * 1024 * 1024 * 1024

    struct Shortfall: Equatable {
        let volume: String
        let requiredBytes: UInt64
        let availableBytes: UInt64
    }

    /// The capacity the host can offer for writes. A positive Important Usage
    /// figure is authoritative: it accounts for purgeable space the guard
    /// relies on. Without a GUI login macOS reports 0 for it on a volume with
    /// room (#9888), so fall back to the standard capacity there.
    static func availableCapacity(
        importantUsage: Int64?,
        standardCapacity: Int?
    ) -> UInt64? {
        if let importantUsage, importantUsage > 0 {
            return UInt64(importantUsage)
        }
        guard let standardCapacity else { return nil }
        return UInt64(max(0, standardCapacity))
    }

    /// The first volume without the room the writable `disks` need, or nil.
    /// A volume whose free space cannot be read does not block the start.
    static func shortfall(
        writableDisks disks: [Path],
        probe: HostVolumeSpaceProbe
    ) -> Shortfall? {
        var logicalBytes: [URL: UInt64] = [:]
        var available: [URL: UInt64] = [:]
        var order: [URL] = []
        for disk in disks {
            guard let found = probe.volume(of: disk.url) else { continue }
            let volume = found.volume
            let size =
                (try? disk.url.resourceValues(forKeys: [.fileSizeKey]).fileSize)
                .map { UInt64(max(0, $0)) } ?? 0
            if logicalBytes[volume] == nil { order.append(volume) }
            logicalBytes[volume, default: 0] += size
            available[volume] = found.availableBytes
        }
        for volume in order {
            let required = min(logicalBytes[volume] ?? 0, reserveBytes)
            let free = available[volume] ?? 0
            if free < required {
                return Shortfall(
                    volume: volume.path(percentEncoded: false),
                    requiredBytes: required,
                    availableBytes: free)
            }
        }
        return nil
    }
}
