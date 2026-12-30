// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import Darwin
import Foundation

/// What the person approved for an agent home while it runs (CUA-2630): see
/// every Space, use a machine. Written to `<cua home>/agent-home/grants.json`,
/// which this machine's cua daemon reads each time the home asks
/// (`children/home.rs`), so an approval takes effect at once with no restart.
/// The file is outside the home Space: the agent in it can never write it.
///
/// The Electron app and a second channel can share the cua home, so every
/// writer follows the same steps: lock `grants.json.lock`, read, replace by
/// rename, and refuse symlinks. `cua-spaces-desktop/src/model/home-grants.ts`
/// lists them and is the other writer: change both together.
struct HomeGrants: Equatable, Sendable {
    var listAll: Bool?
    var machines: [String]?
    /// Spaces and machines @mentioned in a later request (ids and names): an @mention counts as the grant.
    var mentions: [String]?

    /// The grants in a `spaces.setAccess` request's `home`; the wrong types are ignored.
    static func parse(_ value: Any?) -> HomeGrants? {
        guard let o = value as? [String: Any] else { return nil }
        var g = HomeGrants()
        if let l = o["listAll"] as? Bool { g.listAll = l }
        if let m = o["machines"] as? [Any] {
            g.machines = Array(Set(m.compactMap { $0 as? String }.filter { !$0.isEmpty })).sorted()
        }
        if let m = o["mentions"] as? [Any] {
            g.mentions = Array(Set(m.compactMap { $0 as? String }.filter { !$0.isEmpty })).sorted()
        }
        return g.listAll == nil && g.machines == nil && g.mentions == nil ? nil : g
    }

    /// The cua home the daemon uses (`CUA_HOME`, else `~/.cua`).
    static func cuaHome(_ env: [String: String] = ProcessInfo.processInfo.environment) -> URL {
        if let h = env["CUA_HOME"], !h.isEmpty { return URL(fileURLWithPath: h, isDirectory: true) }
        return URL(fileURLWithPath: env["HOME"] ?? NSHomeDirectory(), isDirectory: true).appendingPathComponent(".cua", isDirectory: true)
    }

    private static let lockWait: Duration = .seconds(5)
    private static let lockPoll: TimeInterval = 0.02
    private static let queue = DispatchQueue(label: "ai.cua.spaces.home-grants", qos: .userInitiated)

    /// `write` off the caller's thread, since it can wait for another app's lock. Calls apply in the order they were made.
    static func save(home: URL, space: String, _ g: HomeGrants, isolation: isolated (any Actor)? = #isolation) async throws {
        try await withCheckedThrowingContinuation { (done: CheckedContinuation<Void, any Error>) in
            queue.async { done.resume(with: Result { try write(home: home, space: space, g) }) }
        }
    }

    /// Sets `space`'s grants in the file, keeping the other homes'.
    static func write(home: URL, space: String, _ g: HomeGrants) throws {
        let dir = home.appendingPathComponent("agent-home", isDirectory: true).path
        let file = dir + "/grants.json"
        let dirHandle = try openPrivateDir(dir)
        defer { try? dirHandle.close() }
        let held = try lock(file + ".lock")
        defer { try? held.close() }

        var all = try readAll(file)
        let prev = all[space] as? [String: Any] ?? [:]
        // Mentions only accumulate: a later request never forgets what an earlier one named.
        let mentions = Array(Set((prev["mentions"] as? [String] ?? []) + (g.mentions ?? []))).sorted()
        var entry: [String: Any] = [
            "list_all": g.listAll ?? (prev["list_all"] as? Bool) ?? false,
            "machines": g.machines ?? (prev["machines"] as? [String]) ?? [],
        ]
        if !mentions.isEmpty { entry["mentions"] = mentions }
        all[space] = entry
        try replace(file, with: JSONSerialization.data(withJSONObject: all, options: [.sortedKeys]), dir: dirHandle)
    }

    private static func failure(_ path: String, _ code: Int32 = errno) -> NSError {
        NSError(domain: NSPOSIXErrorDomain, code: Int(code), userInfo: [NSFilePathErrorKey: path])
    }

    /// Opens `path`, never through a symlink. Throws a POSIX error.
    private static func openHandle(_ path: String, _ flags: Int32) throws -> FileHandle {
        let fd = open(path, flags | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC, 0o600)
        guard fd >= 0 else { throw failure(path) }
        return FileHandle(fileDescriptor: fd, closeOnDealloc: true)
    }

    private static func openRegular(_ path: String, _ flags: Int32) throws -> FileHandle {
        let h = try openHandle(path, flags)
        var st = stat()
        guard fstat(h.fileDescriptor, &st) == 0 else { throw failure(path) }
        guard st.st_mode & S_IFMT == S_IFREG else { throw failure(path, EFTYPE) }
        return h
    }

    private static func openPrivateDir(_ dir: String) throws -> FileHandle {
        try FileManager.default.createDirectory(atPath: dir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        let h = try openHandle(dir, O_RDONLY | O_DIRECTORY)
        guard fchmod(h.fileDescriptor, 0o700) == 0 else { throw failure(dir) }
        return h
    }

    /// Waits for the exclusive `flock`, taken by `open` as the Electron app does. Closing the handle releases it.
    private static func lock(_ path: String) throws -> FileHandle {
        let deadline = ContinuousClock.now + lockWait
        while true {
            do {
                let h = try openRegular(path, O_RDWR | O_CREAT | O_EXLOCK)
                guard fchmod(h.fileDescriptor, 0o600) == 0 else { throw failure(path) }
                return h
            } catch let e as NSError where e.domain == NSPOSIXErrorDomain && e.code == Int(EAGAIN) && ContinuousClock.now < deadline {
                Thread.sleep(forTimeInterval: lockPoll)
            }
        }
    }

    /// What the file holds: nothing when it is absent. A file that cannot be read or is not a JSON object throws, so it is not overwritten.
    private static func readAll(_ file: String) throws -> [String: Any] {
        let data: Data
        do {
            let h = try openRegular(file, O_RDONLY)
            defer { try? h.close() }
            data = try h.readToEnd() ?? Data()
        } catch let e as NSError where e.domain == NSPOSIXErrorDomain && e.code == Int(ENOENT) {
            return [:]
        }
        let parsed = try JSONSerialization.jsonObject(with: data)
        guard let obj = parsed as? [String: Any] else { throw failure(file, EFTYPE) }
        return obj
    }

    /// Replaces `file` in one step. Only the lock's holder calls it, so the one temporary name is free: what is there is from a crash.
    private static func replace(_ file: String, with data: Data, dir: FileHandle) throws {
        let tmp = file + ".tmp"
        guard unlink(tmp) == 0 || errno == ENOENT else { throw failure(tmp) }
        do {
            let h = try openHandle(tmp, O_WRONLY | O_CREAT | O_EXCL)
            defer { try? h.close() }
            try h.write(contentsOf: data)
            // A plain fsync leaves the data in the drive's cache; not every filesystem has the full one.
            guard fcntl(h.fileDescriptor, F_FULLFSYNC) == 0 || fsync(h.fileDescriptor) == 0 else { throw failure(tmp) }
            guard rename(tmp, file) == 0 else { throw failure(file) }
        } catch {
            unlink(tmp)
            throw error
        }
        // The new file is already in place; some filesystems cannot sync a directory.
        _ = fsync(dir.fileDescriptor)
    }
}
