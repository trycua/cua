import Darwin
import Foundation

/// Files on a guest volume mounted on this host.
///
/// The guest controls everything on its volume, so a path there can hold a
/// symbolic link that names a host file. Every operation resolves its path
/// from the volume's root and fails when any component is a link, and files
/// must be regular ones (opening a FIFO or a device could block or act).
final class GuestVolume {
    enum VolumeError: Error, LocalizedError, Equatable {
        case unsafePath(String)
        case operationFailed(String, code: Int32)

        var errorDescription: String? {
            switch self {
            case .unsafePath(let path):
                return "Refusing to use '\(path)' on the guest volume: "
                    + "it is, or goes through, a symbolic link or a special file"
            case .operationFailed(let path, let code):
                return "Could not access '\(path)' on the guest volume: \(String(cString: strerror(code)))"
            }
        }
    }

    /// Far above any property list or marker the patcher reads.
    private static let maximumFileSize = 64 * 1024 * 1024
    /// The access that path lookups need, which works on a directory that
    /// cannot be listed.
    private static let searchDirectory = O_EXEC | O_DIRECTORY

    private let root: Int32

    init(at mountPoint: URL) throws {
        let path = mountPoint.path(percentEncoded: false)
        root = open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC)
        guard root >= 0 else { throw VolumeError.operationFailed(path, code: errno) }
    }

    deinit { close(root) }

    // MARK: - Reading

    /// Whether `path` names a regular file or a directory. Throws for
    /// anything else in its place.
    func exists(_ path: String) throws -> Bool {
        try info(path) != nil
    }

    func permissions(_ path: String) throws -> mode_t? {
        try info(path).map { $0.st_mode & 0o7777 }
    }

    func read(_ path: String) throws -> Data {
        let handle = try openFile(path, O_RDONLY)
        defer { try? handle.close() }
        let data = try handle.read(upToCount: Self.maximumFileSize + 1) ?? Data()
        guard data.count <= Self.maximumFileSize else {
            throw VolumeError.operationFailed(path, code: EFBIG)
        }
        return data
    }

    /// The names in the directory, or none when it does not exist.
    func list(_ path: String) throws -> [String] {
        guard try exists(path) else { return [] }
        let descriptor = try openAt(path, O_RDONLY | O_DIRECTORY)
        guard let stream = fdopendir(descriptor) else {
            let code = errno
            close(descriptor)
            throw VolumeError.operationFailed(path, code: code)
        }
        defer { closedir(stream) }
        var names: [String] = []
        while let entry = readdir(stream) {
            let name = withUnsafePointer(to: &entry.pointee.d_name) {
                $0.withMemoryRebound(to: CChar.self, capacity: Int(entry.pointee.d_namlen) + 1) {
                    String(cString: $0)
                }
            }
            if name != "." && name != ".." { names.append(name) }
        }
        return names
    }

    // MARK: - Writing

    /// Writes the file in place, keeping its inode when it exists: launchd and
    /// loginwindow may ignore a replaced file on the next boot.
    func write(_ data: Data, to path: String, mode: mode_t) throws {
        if try exists(path) { try setPermissions(path, mode | 0o200) }
        let handle = try openFile(path, O_WRONLY | O_CREAT)
        defer { try? handle.close() }
        try handle.truncate(atOffset: 0)
        try handle.write(contentsOf: data)
        guard fchmod(handle.fileDescriptor, mode) == 0 else {
            throw VolumeError.operationFailed(path, code: errno)
        }
    }

    /// Creates the directory with `mode`, and any missing parents. One that
    /// exists keeps its mode: the guest may have made it private.
    func createDirectory(_ path: String, mode: mode_t) throws {
        if try exists(path) { return }
        var current = ""
        for component in try Self.components(path) {
            current = current.isEmpty ? component : "\(current)/\(component)"
            if try exists(current) { continue }
            try withParent(of: current) { parent, name in
                guard mkdirat(parent, name, 0o755) == 0 || errno == EEXIST else {
                    throw VolumeError.operationFailed(current, code: errno)
                }
            }
            // mkdirat applies this process's umask.
            try setPermissions(current, 0o755)
        }
        try setPermissions(path, mode)
    }

    func setPermissions(_ path: String, _ mode: mode_t) throws {
        guard try exists(path) else { throw VolumeError.operationFailed(path, code: ENOENT) }
        try withParent(of: path) { parent, name in
            guard fchmodat(parent, name, mode, AT_SYMLINK_NOFOLLOW) == 0 else {
                throw VolumeError.operationFailed(path, code: errno)
            }
        }
    }

    // MARK: - Path resolution

    private static func components(_ path: String) throws -> [String] {
        let components = path.split(separator: "/").map(String.init)
        guard !components.isEmpty, !components.contains(".."), !components.contains(".") else {
            throw VolumeError.unsafePath(path)
        }
        return components
    }

    private func info(_ path: String) throws -> stat? {
        var info = stat()
        do {
            try withParent(of: path) { parent, name in
                guard fstatat(parent, name, &info, AT_SYMLINK_NOFOLLOW) == 0 else {
                    throw VolumeError.operationFailed(path, code: errno)
                }
            }
        } catch VolumeError.operationFailed(_, code: ENOENT) {
            return nil
        }
        let type = info.st_mode & S_IFMT
        guard type == S_IFREG || type == S_IFDIR else { throw VolumeError.unsafePath(path) }
        return info
    }

    private func withParent<T>(of path: String, _ body: (Int32, String) throws -> T) throws -> T {
        let components = try Self.components(path)
        guard components.count > 1 else { return try body(root, components[0]) }
        let parent = try openAt(
            components.dropLast().joined(separator: "/"), Self.searchDirectory)
        defer { close(parent) }
        return try body(parent, components[components.count - 1])
    }

    private func openFile(_ path: String, _ flags: Int32) throws -> FileHandle {
        // O_NONBLOCK: opening a FIFO must fail the check below, not wait.
        let descriptor = try openAt(path, flags | O_NONBLOCK)
        let handle = FileHandle(fileDescriptor: descriptor, closeOnDealloc: true)
        var info = stat()
        guard fstat(descriptor, &info) == 0, info.st_mode & S_IFMT == S_IFREG else {
            throw VolumeError.unsafePath(path)
        }
        return handle
    }

    private func openAt(_ path: String, _ flags: Int32) throws -> Int32 {
        let relative = try Self.components(path).joined(separator: "/")
        // O_NOFOLLOW_ANY refuses a link in any component, not only the last.
        let descriptor = openat(root, relative, flags | O_NOFOLLOW_ANY | O_CLOEXEC, 0o600)
        guard descriptor >= 0 else {
            throw errno == ELOOP
                ? VolumeError.unsafePath(path) : VolumeError.operationFailed(path, code: errno)
        }
        return descriptor
    }
}
