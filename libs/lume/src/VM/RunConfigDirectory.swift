import Darwin
import Foundation

/// The directory a run shares with its guest to hand over the VNC port and
/// password (`vnc.env`). Every run has its own, readable by this user only, so
/// VMs that share a name never see each other's password.
///
/// They are kept together in one directory inside the temporary directory that
/// macOS gives each user, where no other user can create, rename or remove
/// anything. Finding the stale ones there does not list the temporary
/// directory, which can hold a great many files.
enum RunConfigDirectory {
    private static let prefix = "lume-run-config-"
    private static let vncFile = "vnc.env"
    private static let sweepMarker = "earlier-releases-swept"

    /// Creates the directory of a run of this process, and removes those of
    /// processes that ended without cleaning up.
    static func create(in parent: URL? = nil) throws -> URL {
        let root = try prepareRoot(in: parent)
        sweep(root)
        let suffix = UUID().uuidString.replacingOccurrences(of: "-", with: "")
        return try root.createDirectory("\(prefix)\(getpid())-\(suffix)").url
    }

    /// Removes the directories whose process is gone, such as one that was killed.
    static func removeStale(in parent: URL? = nil) {
        guard let root = try? prepareRoot(in: parent) else { return }
        sweep(root)
    }

    // MARK: - Location

    /// The directory that holds those of every run, created if needed.
    private static func prepareRoot(in parent: URL?) throws -> Folder {
        // Others may look into the parent, but not create names in it.
        let parent = try Folder(at: parent ?? userTemporaryDirectory(), denying: 0o022)
        let root = try parent.createDirectory("lume-run-configs", allowExisting: true)
        sweepEarlierReleases(in: parent, root: root)
        return root
    }

    /// The temporary directory macOS makes for this user alone. Asked for by
    /// name: `FileManager.temporaryDirectory` can fall back to a shared one.
    private static func userTemporaryDirectory() throws -> URL {
        var buffer = [CChar](repeating: 0, count: Int(PATH_MAX))
        let length = confstr(_CS_DARWIN_USER_TEMP_DIR, &buffer, buffer.count)
        guard length > 0, length <= buffer.count else {
            throw HomeError.directoryAccessDenied(path: "DARWIN_USER_TEMP_DIR")
        }
        // The length counts the terminating null.
        let path = buffer.prefix(length - 1).map { UInt8(bitPattern: $0) }
        return try temporaryDirectory(atPath: String(decoding: path, as: UTF8.self))
    }

    /// Refuses a path that would be looked up in the working directory.
    static func temporaryDirectory(atPath path: String) throws -> URL {
        guard path.hasPrefix("/") else {
            throw HomeError.directoryAccessDenied(path: "DARWIN_USER_TEMP_DIR (\"\(path)\")")
        }
        return URL(fileURLWithPath: path, isDirectory: true)
    }

    // MARK: - Sweeping

    /// Releases 0.11.13 to 0.11.25 made the directories directly in `parent`.
    ///
    /// Looks for them at most once a day, as that lists `parent`. The time is
    /// noted only after a sweep that had no failure and found none still in
    /// use, so any other is repeated by the next run.
    private static func sweepEarlierReleases(in parent: Folder, root: Folder) {
        if let marker = try? root.info(sweepMarker), marker.st_mode & S_IFMT == S_IFREG,
            abs(Date().timeIntervalSince1970 - Double(marker.st_mtimespec.tv_sec)) < 24 * 60 * 60
        {
            return
        }
        guard sweep(parent) else { return }
        try? PrivateFile.write(
            Data(), to: root.url.appendingPathComponent(sweepMarker, isDirectory: false))
    }

    /// Removes the directories in `folder` whose process has ended. Returns
    /// whether that left nothing to look at again: no step failed, and no
    /// directory is still in use.
    @discardableResult
    private static func sweep(_ folder: Folder) -> Bool {
        guard let names = try? folder.names() else { return false }
        var isComplete = true
        for name in names {
            guard let pid = owner(of: name) else { continue }
            do {
                // Those of a run are private. Anything else is not Lume's.
                guard let info = try folder.info(name), isOwnDirectory(info, denying: 0o077)
                else { continue }
                if hasEnded(pid) {
                    try remove(name, in: folder)
                } else {
                    isComplete = false
                }
            } catch {
                isComplete = false
            }
        }
        return isComplete
    }

    /// Removes the files Lume puts in a run's directory, then the directory
    /// itself. One that holds anything else stays.
    private static func remove(_ name: String, in folder: Folder) throws {
        let run = try folder.directory(name)
        for file in try run.names() where isRunFile(file) { try run.unlink(file) }
        try folder.removeDirectoryIfEmpty(name)
    }

    // MARK: - Names

    /// The process in a name such as `lume-run-config-123-abcdef`.
    private static func owner(of name: String) -> pid_t? {
        guard name.hasPrefix(prefix) else { return nil }
        let parts = name.dropFirst(prefix.count).split(
            separator: "-", omittingEmptySubsequences: false)
        guard parts.count == 2, !parts[1].isEmpty,
            parts[0].allSatisfy({ $0.isASCII && $0.isNumber }),
            let pid = pid_t(parts[0]), pid > 0
        else { return nil }
        return pid
    }

    private static func hasEnded(_ pid: pid_t) -> Bool {
        kill(pid, 0) == -1 && errno == ESRCH
    }

    /// Whether `name` is `vnc.env`, or `vnc.env.<UUID>`, as `PrivateFile`
    /// stages it.
    private static func isRunFile(_ name: String) -> Bool {
        if name == vncFile { return true }
        guard name.hasPrefix("\(vncFile).") else { return false }
        let suffix = String(name.dropFirst(vncFile.count + 1))
        return UUID(uuidString: suffix)?.uuidString == suffix
    }

    // MARK: - Folders

    /// Whether `info` is of a directory, not a link to one, that belongs to
    /// this user and gives others none of the permissions in `mode`.
    private static func isOwnDirectory(_ info: stat, denying mode: mode_t) -> Bool {
        info.st_mode & S_IFMT == S_IFDIR && info.st_uid == geteuid() && info.st_mode & mode == 0
    }

    /// An open directory of this user. Names are looked up in the directory
    /// that was checked, whatever its path names later.
    private final class Folder {
        /// The access that lookups need, which works on a directory that
        /// cannot be listed.
        private static let flags = O_EXEC | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC

        let url: URL
        private let descriptor: Int32

        /// Takes over `descriptor`, the result of an open(2) of `url`.
        private init(_ descriptor: Int32, url: URL, denying mode: mode_t) throws {
            self.url = url
            self.descriptor = descriptor
            var info = stat()
            guard descriptor >= 0, fstat(descriptor, &info) == 0,
                isOwnDirectory(info, denying: mode)
            else { throw HomeError.directoryAccessDenied(path: url.path(percentEncoded: false)) }
        }

        convenience init(at url: URL, denying mode: mode_t) throws {
            // A trailing slash would make open(2) follow a link.
            var path = url.path(percentEncoded: false)
            while path.count > 1, path.hasSuffix("/") { path.removeLast() }
            try self.init(open(path, Self.flags), url: url, denying: mode)
        }

        deinit { if descriptor >= 0 { close(descriptor) } }

        /// Opens a directory that only this user can use.
        func directory(_ name: String) throws -> Folder {
            try Folder(
                openat(descriptor, name, Self.flags),
                url: url.appendingPathComponent(name, isDirectory: true), denying: 0o077)
        }

        func createDirectory(_ name: String, allowExisting: Bool = false) throws -> Folder {
            guard mkdirat(descriptor, name, 0o700) == 0 || (allowExisting && errno == EEXIST)
            else {
                throw HomeError.directoryCreationFailed(
                    path: url.appendingPathComponent(name).path(percentEncoded: false))
            }
            return try directory(name)
        }

        /// What `name` itself is, without following a link, or nil when there
        /// is nothing of that name.
        func info(_ name: String) throws -> stat? {
            var info = stat()
            if fstatat(descriptor, name, &info, AT_SYMLINK_NOFOLLOW) == 0 { return info }
            guard errno == ENOENT else { throw Self.lastError }
            return nil
        }

        func names() throws -> [String] {
            let listing = openat(descriptor, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC)
            guard listing >= 0 else { throw Self.lastError }
            guard let stream = fdopendir(listing) else {
                let error = Self.lastError
                close(listing)
                throw error
            }
            defer { closedir(stream) }
            var names: [String] = []
            while true {
                // Only errno tells a failed read from the end.
                errno = 0
                guard let entry = readdir(stream) else {
                    guard errno == 0 else { throw Self.lastError }
                    return names
                }
                names.append(
                    withUnsafePointer(to: &entry.pointee.d_name) {
                        $0.withMemoryRebound(
                            to: CChar.self, capacity: Int(entry.pointee.d_namlen) + 1
                        ) { String(cString: $0) }
                    })
            }
        }

        /// Another process may remove the same stale directory, so a name that
        /// is already gone is no failure, here and below.
        func unlink(_ name: String) throws {
            guard unlinkat(descriptor, name, 0) == 0 || errno == ENOENT else {
                throw Self.lastError
            }
        }

        func removeDirectoryIfEmpty(_ name: String) throws {
            guard unlinkat(descriptor, name, AT_REMOVEDIR) == 0
                || errno == ENOENT || errno == ENOTEMPTY
            else { throw Self.lastError }
        }

        private static var lastError: POSIXError {
            POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO)
        }
    }
}
