import Darwin
import Foundation

/// `flock(2)` locks on files that are never replaced.
///
/// A lock belongs to an inode, not to a name: once a locked file is unlinked
/// or renamed over, the next caller locks another inode and both hold "the"
/// lock. So a lock file is created in place, never written, and a lock counts
/// only while its inode is still the one the path names.
enum LockFile {
    /// Locks the file at `url` without waiting. Nil means another holder has
    /// it. With `create`, a missing file is created.
    static func tryAcquire(_ url: URL, exclusive: Bool, create: Bool = true) throws -> FileHandle? {
        let path = url.path(percentEncoded: false)
        let flags = O_RDWR | O_CLOEXEC | (create ? O_CREAT | O_NOFOLLOW : 0)
        for _ in 0..<16 {
            let descriptor = Darwin.open(path, flags, 0o600)
            guard descriptor >= 0 else { throw VMDirectoryError.fileCreationFailed(path) }
            let handle = FileHandle(fileDescriptor: descriptor, closeOnDealloc: true)
            guard flock(descriptor, (exclusive ? LOCK_EX : LOCK_SH) | LOCK_NB) == 0 else {
                let isHeld = errno == EWOULDBLOCK
                try? handle.close()
                if isHeld { return nil }
                throw VMDirectoryError.diskOperationFailed("could not lock \(path)")
            }
            if isCurrent(descriptor, at: path) { return handle }
            // The previous holder removed the file before this lock was taken.
            try? handle.close()
        }
        throw VMDirectoryError.diskOperationFailed("could not lock \(path): it keeps being replaced")
    }

    static func release(_ handle: FileHandle) {
        flock(handle.fileDescriptor, LOCK_UN)
        try? handle.close()
    }

    private static func isCurrent(_ descriptor: Int32, at path: String) -> Bool {
        var opened = stat()
        var named = stat()
        return fstat(descriptor, &opened) == 0 && stat(path, &named) == 0
            && opened.st_dev == named.st_dev && opened.st_ino == named.st_ino
    }
}

/// Another operation has the VM, or the request does not say which VM it means.
enum VMBusyError: Error, LocalizedError, Equatable {
    /// A copy, a rename, a settings change or a resize has exclusive use of the VM.
    case inUse(String)
    /// Another pull already downloads into the VM's directory.
    case pulling(String)
    /// VMs of this name run from several storage locations.
    case ambiguousName(String)

    var errorDescription: String? {
        switch self {
        case .inUse(let name):
            return "Another operation is using VM '\(name)' (a copy, push, rename, settings change or resize). Try again when it is done."
        case .pulling(let name):
            return "Another pull into VM '\(name)' is already in progress."
        case .ambiguousName(let name):
            return "VMs named '\(name)' run from several storage locations. Say which one with a storage location."
        }
    }
}
