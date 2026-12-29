import Darwin
import Foundation

struct RunOwner: Codable, Equatable {
    let pid: pid_t
    let seconds: UInt64
    let microseconds: UInt64

    static func current(_ pid: pid_t = getpid()) -> RunOwner? {
        guard pid > 0 else { return nil }
        var info = proc_bsdinfo()
        let size = MemoryLayout<proc_bsdinfo>.stride
        guard proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, Int32(size)) == Int32(size)
        else { return nil }
        return RunOwner(pid: pid, seconds: info.pbi_start_tvsec, microseconds: info.pbi_start_tvusec)
    }

    var matches: Bool { pid > 0 && Self.current(pid) == self }

    static func load(_ url: URL) -> RunOwner? {
        guard let data = try? Data(contentsOf: url),
            let owner = try? JSONDecoder().decode(Self.self, from: data), owner.pid > 0,
            owner.seconds > 0, owner.microseconds < 1_000_000 else { return nil }
        return owner
    }

    func save(_ url: URL) throws {
        try JSONEncoder().encode(self).write(to: url, options: .atomic)
    }

    func remove(_ url: URL) {
        if Self.load(url) == self { try? FileManager.default.removeItem(at: url) }
    }

    /// Reports whether an exclusive advisory lock is currently held on `url`
    /// without acquiring or modifying any lock.
    ///
    /// Probes with `F_OFD_GETLK` and `F_RDLCK` so shared `flock` holders and
    /// concurrent status queries neither report false positives nor contend
    /// with a starting `VM.run` calling `flock(LOCK_EX | LOCK_NB)`. On macOS
    /// `F_OFD_GETLK` sees `flock(2)` locks (including on another open file
    /// description in the same process), and closing the probe descriptor
    /// leaves `flock` locks on other descriptors intact.
    static func lockHeld(_ url: URL) -> Bool? {
        let fd = Darwin.open(url.path, O_RDONLY | O_CLOEXEC | O_NONBLOCK)
        guard fd >= 0 else { return nil }
        defer { Darwin.close(fd) }
        var query = Darwin.flock()
        query.l_start = 0
        query.l_len = 0
        query.l_pid = 0
        query.l_type = Int16(F_RDLCK)
        query.l_whence = Int16(SEEK_SET)
        guard Darwin.fcntl(fd, F_OFD_GETLK, &query) != -1 else { return nil }
        return query.l_type != Int16(F_UNLCK)
    }

    /// Whether this process holds `lock`, the locked file that shows the run
    /// (`VMDirectory.heldRunLock`).
    func verified(record: URL, lock: URL, probe: any RunLockProbe) -> Bool {
        guard pid != getpid(), Self.load(record) == self, matches,
            probe.recordedOwnerHasFile(pid: pid, path: lock.path) == true,
            Self.lockHeld(lock) == true else { return false }
        return matches && Self.load(record) == self
    }
}
