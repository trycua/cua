import Darwin
import Foundation

/// The directory a run shares with its guest to hand over the VNC port and
/// password (`vnc.env`). Every run has its own, readable by this user only, so
/// VMs that share a name never see each other's password.
enum RunConfigDirectory {
    private static let prefix = "lume-run-config-"

    /// Creates the directory of a run of this process, and removes those of
    /// processes that ended without cleaning up.
    static func create(
        in parent: URL = FileManager.default.temporaryDirectory
    ) throws -> URL {
        removeStale(in: parent)
        // mkdtemp(3) picks an unused name and creates it with mode 0700.
        let template = parent.appendingPathComponent("\(prefix)\(getpid())-XXXXXX")
        var path = Array(template.path(percentEncoded: false).utf8CString)
        let created = path.withUnsafeMutableBufferPointer { buffer in
            mkdtemp(buffer.baseAddress!).map { String(cString: $0) }
        }
        guard let created else {
            throw HomeError.directoryCreationFailed(path: template.path(percentEncoded: false))
        }
        return URL(fileURLWithPath: created, isDirectory: true)
    }

    /// Removes the directories whose process is gone, such as one that was killed.
    static func removeStale(in parent: URL = FileManager.default.temporaryDirectory) {
        let names = (try? FileManager.default.contentsOfDirectory(
            atPath: parent.path(percentEncoded: false))) ?? []
        for name in names where name.hasPrefix(prefix) {
            guard let owner = name.dropFirst(prefix.count).split(separator: "-").first,
                let pid = pid_t(owner), pid > 0,
                kill(pid, 0) == -1, errno == ESRCH
            else { continue }
            try? FileManager.default.removeItem(at: parent.appendingPathComponent(name))
        }
    }
}
