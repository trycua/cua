import Darwin
import Foundation

/// Files that hold a secret, readable by this user only.
enum PrivateFile {
    /// Replaces `file` with a new one that has mode 0600 from the moment it
    /// exists. A symlink or a file another user left there is replaced, never
    /// written through.
    static func write(_ data: Data, to file: URL) throws {
        let path = file.path(percentEncoded: false)
        let staged = path + "." + UUID().uuidString
        let descriptor = open(staged, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard descriptor >= 0 else { throw posixError(path) }
        let handle = FileHandle(fileDescriptor: descriptor, closeOnDealloc: true)
        do {
            try handle.write(contentsOf: data)
            try handle.close()
            guard rename(staged, path) == 0 else { throw posixError(path) }
        } catch {
            unlink(staged)
            throw error
        }
    }

    private static func posixError(_ path: String) -> Error {
        CocoaError(
            .fileWriteUnknown,
            userInfo: [
                NSFilePathErrorKey: path,
                NSUnderlyingErrorKey: NSError(domain: NSPOSIXErrorDomain, code: Int(errno)),
            ])
    }
}
