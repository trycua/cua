import Darwin
import Foundation

/// Which directory a path named at one moment. A path can come to name
/// another directory later; its device and inode numbers cannot.
struct DirectoryIdentity: Equatable, Sendable {
    let device: dev_t
    let inode: ino_t
}

/// Creates, replaces and removes VM directories.
///
/// A VM directory is a real directory directly inside its storage root. No
/// operation here follows a symbolic link in its place, and none removes a
/// directory other than the one the caller made or named.
enum VMStorage {
    /// New VM content is prepared under this name, next to its destination.
    static let stagingPrefix = ".lume-staging-"
    /// Leaves room for the names derived from it, such as `.<name>.resize.guard`.
    private static let maximumNameLength = 200

    static func validateName(_ name: String) throws {
        let isValid =
            !name.isEmpty && name != "." && name != ".."
            && name.utf8.count <= maximumNameLength
            && !name.contains("/")
            && !name.hasPrefix(stagingPrefix)
            && !name.unicodeScalars.contains { $0.value < 0x20 || $0.value == 0x7f }
        guard isValid else { throw HomeError.invalidVMName(name) }
    }

    /// The directory of VM `name` in `root`. Throws when the name could leave
    /// `root`, or when a symbolic link or a file is in the directory's place.
    static func directory(named name: String, in root: Path) throws -> VMDirectory {
        try validateName(name)
        let directory = VMDirectory(root.directory(name))
        _ = try identity(of: directory)
        return directory
    }

    /// The identity of the VM's directory, or nil when there is none.
    static func identity(of directory: VMDirectory) throws -> DirectoryIdentity? {
        try identity(at: leafPath(of: directory))
    }

    // MARK: - Creating

    /// Creates the VM's directory. Throws when anything exists at its path, so
    /// only one caller can own a name.
    static func create(_ directory: VMDirectory) throws -> DirectoryIdentity {
        let path = leafPath(of: directory)
        try createParent(of: path)
        guard mkdir(path, 0o755) == 0 else {
            if errno == EEXIST { throw HomeError.directoryAlreadyExists(path: path) }
            throw HomeError.directoryCreationFailed(path: path)
        }
        guard let created = try identity(at: path) else {
            throw HomeError.directoryCreationFailed(path: path)
        }
        return created
    }

    /// Creates an empty directory next to the VM's directory, for content that
    /// `install` then moves into place.
    static func createStaging(for directory: VMDirectory) throws -> URL {
        let path = stagingPath(beside: leafPath(of: directory))
        try createParent(of: path)
        guard mkdir(path, 0o755) == 0 else { throw HomeError.directoryCreationFailed(path: path) }
        return URL(fileURLWithPath: path, isDirectory: true)
    }

    // MARK: - Installing

    /// Moves the finished directory `staged` to the VM's directory in one step.
    ///
    /// With `expected` nil, nothing may exist there. Otherwise the directory
    /// there must still be `expected`; it is removed only after the new one
    /// took its place, so a failure at any point leaves a complete VM.
    @discardableResult
    static func install(
        _ staged: URL, at directory: VMDirectory, replacing expected: DirectoryIdentity? = nil
    ) throws -> DirectoryIdentity {
        let destination = leafPath(of: directory)
        var source = withoutTrailingSlash(staged.path(percentEncoded: false))
        try createParent(of: destination)

        // rename(2) works within one volume only.
        let parent = (destination as NSString).deletingLastPathComponent
        var copiedFrom: String?
        if let stagedIdentity = try identity(at: source),
            stagedIdentity.device != fileInfo(at: parent + "/.")?.st_dev
        {
            let sibling = stagingPath(beside: destination)
            do {
                try FileManager.default.copyItem(atPath: source, toPath: sibling)
            } catch {
                try? remove(at: sibling)
                throw error
            }
            copiedFrom = source
            source = sibling
        }
        guard let installed = try identity(at: source) else {
            throw HomeError.vmDirectoryNotFound(source)
        }

        do {
            if let expected {
                let replaced = try exchange(source, with: destination, expecting: expected)
                discard(replaced)
            } else {
                try moveExclusively(source, to: destination)
            }
        } catch {
            if copiedFrom != nil { discard(source) }
            throw error
        }
        if let copiedFrom { discard(copiedFrom) }
        return installed
    }

    /// Puts `source` at `destination` and returns where the old directory is now.
    private static func exchange(
        _ source: String, with destination: String, expecting expected: DirectoryIdentity
    ) throws -> String {
        guard try identity(at: destination) == expected else {
            throw HomeError.directoryChanged(path: destination)
        }
        if renamex_np(source, destination, UInt32(RENAME_SWAP)) == 0 {
            // The check above and the swap are two steps: undo the swap when
            // another process replaced the directory in between.
            guard (try? identity(at: source)) == expected else {
                _ = renamex_np(source, destination, UInt32(RENAME_SWAP))
                throw HomeError.directoryChanged(path: destination)
            }
            return source
        }
        guard errno == ENOTSUP || errno == EINVAL else { throw moveError(destination) }

        // The volume cannot swap: keep the old directory until the new one is in place.
        let backup = stagingPath(beside: destination)
        guard rename(destination, backup) == 0 else { throw moveError(destination) }
        do {
            guard try identity(at: backup) == expected else {
                throw HomeError.directoryChanged(path: destination)
            }
            try moveExclusively(source, to: destination)
        } catch {
            _ = rename(backup, destination)
            throw error
        }
        return backup
    }

    private static func moveExclusively(_ source: String, to destination: String) throws {
        if renamex_np(source, destination, UInt32(RENAME_EXCL)) == 0 { return }
        // Without RENAME_EXCL, rename(2) can still replace only an empty directory.
        if errno == ENOTSUP || errno == EINVAL, rename(source, destination) == 0 { return }
        if errno == EEXIST || errno == ENOTEMPTY {
            throw HomeError.directoryAlreadyExists(path: destination)
        }
        throw moveError(destination)
    }

    // MARK: - Removing

    /// Removes the VM's directory. With `expected`, does nothing when the path
    /// names another directory by now. Never follows a symbolic link.
    static func remove(_ directory: VMDirectory, ifStill expected: DirectoryIdentity? = nil) throws {
        let path = leafPath(of: directory)
        guard let current = try identity(at: path) else {
            if expected != nil { return }
            throw HomeError.vmDirectoryNotFound(path)
        }
        if let expected, current != expected { return }
        try remove(at: path)
    }

    private static func remove(at path: String) throws {
        guard try identity(at: path) != nil else { return }
        try FileManager.default.removeItem(atPath: path)
    }

    /// Removes a directory that is no longer in use; the operation that made
    /// it obsolete already succeeded, so a failure is only logged.
    private static func discard(_ path: String) {
        do {
            try remove(at: path)
        } catch {
            Logger.warning(
                "Could not remove a leftover VM directory",
                metadata: ["path": path, "error": error.localizedDescription])
        }
    }

    // MARK: - Paths

    /// Without the trailing slash of a directory URL: with it, the system
    /// follows a symbolic link instead of naming the link itself.
    private static func leafPath(of directory: VMDirectory) -> String {
        withoutTrailingSlash(directory.dir.path)
    }

    private static func withoutTrailingSlash(_ path: String) -> String {
        path.count > 1 && path.hasSuffix("/") ? String(path.dropLast()) : path
    }

    private static func stagingPath(beside path: String) -> String {
        (path as NSString).deletingLastPathComponent + "/" + stagingPrefix + UUID().uuidString
    }

    private static func createParent(of path: String) throws {
        let parent = (path as NSString).deletingLastPathComponent
        do {
            try FileManager.default.createDirectory(
                atPath: parent, withIntermediateDirectories: true)
        } catch {
            throw HomeError.directoryCreationFailed(path: parent)
        }
    }

    private static func fileInfo(at path: String) -> stat? {
        var info = stat()
        return lstat(path, &info) == 0 ? info : nil
    }

    private static func identity(at path: String) throws -> DirectoryIdentity? {
        guard let info = fileInfo(at: path) else {
            guard errno == ENOENT else { throw HomeError.directoryAccessDenied(path: path) }
            return nil
        }
        guard info.st_mode & S_IFMT == S_IFDIR else { throw HomeError.notADirectory(path: path) }
        return DirectoryIdentity(device: info.st_dev, inode: info.st_ino)
    }

    private static func moveError(_ path: String) -> Error {
        VMDirectoryError.diskOperationFailed(
            "could not move a VM directory to \(path): \(String(cString: strerror(errno)))")
    }
}

/// A VM directory this process created and may still have to undo.
@MainActor
final class CreatedVMDirectory {
    let directory: VMDirectory
    private(set) var identity: DirectoryIdentity

    init(creating directory: VMDirectory) throws {
        self.directory = directory
        self.identity = try VMStorage.create(directory)
    }

    /// Replaces the directory with the finished one at `staged`.
    func replace(with staged: URL) throws {
        identity = try VMStorage.install(staged, at: directory, replacing: identity)
    }

    /// Removes the directory, unless its path names another one by now.
    func remove() throws {
        try VMStorage.remove(directory, ifStill: identity)
    }
}
