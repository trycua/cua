import ArgumentParser
import Virtualization

/// How a VM's root disk is attached: the VM's disk image, or a disk stack in its place (a read-only base with this
/// VM's writes in the topmost layer), and for a macOS guest the host caching mode. The defaults are what Lume did
/// before these could be chosen.
struct RootDisk {
    /// Whether the host caches a macOS guest's root disk. Linux guests always use `cached`.
    enum Caching: String, CaseIterable, ExpressibleByArgument {
        case automatic
        case cached
        case uncached

        var mode: VZDiskImageCachingMode {
            switch self {
            case .automatic: return .automatic
            case .cached: return .cached
            case .uncached: return .uncached
            }
        }
    }

    var stack: StackedDiskSpec? = nil
    var caching: Caching = .automatic

    /// The root storage device: the stack when there is one, else the disk image at `diskPath`.
    @MainActor
    func storageDevice(diskPath: Path, cachingMode: VZDiskImageCachingMode) throws -> VZStorageDeviceConfiguration {
        if let stack {
            return try stack.storageDeviceConfiguration(cachingMode: cachingMode)
        }
        return try BaseVirtualizationService.createStorageDeviceConfiguration(
            diskPath: diskPath, cachingMode: cachingMode)
    }
}
