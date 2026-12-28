// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

@testable import CuaSpacesMacKit
import Darwin
import Foundation
import Testing

/// An agent home's grants reach the daemon through a file in the cua home (CUA-2630).
@Suite("An agent home's grants file")
struct HomeGrantsTests {
    func temp() -> URL {
        FileManager.default.temporaryDirectory.appendingPathComponent("cua-home-grants-\(UUID().uuidString)", isDirectory: true)
    }

    func read(_ home: URL) throws -> [String: Any] {
        let data = try Data(contentsOf: home.appendingPathComponent("agent-home/grants.json"))
        return try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    @Test func readsTheRequestsGrantsAndIgnoresTheWrongTypes() {
        #expect(HomeGrants.parse(["listAll": true, "machines": ["b", "a", "a", 3, ""]]) == HomeGrants(listAll: true, machines: ["a", "b"]))
        #expect(HomeGrants.parse(["listAll": "yes"]) == nil)
        #expect(HomeGrants.parse(nil) == nil)
    }

    @Test func isWrittenPerSpaceOwnerOnlyAndKeepsTheOtherHomes() throws {
        let home = temp()
        defer { try? FileManager.default.removeItem(at: home) }
        try HomeGrants.write(home: home, space: "local:home-a", HomeGrants(listAll: true))
        try HomeGrants.write(home: home, space: "local:home-b", HomeGrants(machines: ["m-air"]))
        try HomeGrants.write(home: home, space: "local:home-a", HomeGrants(machines: ["m-mini"]))
        let all = try read(home)
        let a = try #require(all["local:home-a"] as? [String: Any])
        let b = try #require(all["local:home-b"] as? [String: Any])
        #expect(a["list_all"] as? Bool == true && a["machines"] as? [String] == ["m-mini"])
        #expect(b["list_all"] as? Bool == false && b["machines"] as? [String] == ["m-air"])
        let mode = try FileManager.default.attributesOfItem(atPath: home.appendingPathComponent("agent-home/grants.json").path)[.posixPermissions] as? Int
        #expect(mode.map { $0 & 0o077 } == 0)
    }

    @Test func keepsWhatLaterRequestsMentionAddingToItAndNeverForgettingIt() throws {
        #expect(HomeGrants.parse(["mentions": ["ci", "local:ci", "ci", 4]]) == HomeGrants(mentions: ["ci", "local:ci"]))
        let home = temp()
        defer { try? FileManager.default.removeItem(at: home) }
        try HomeGrants.write(home: home, space: "local:home-m", HomeGrants(mentions: ["ci", "local:ci"]))
        try HomeGrants.write(home: home, space: "local:home-m", HomeGrants(mentions: ["studio"]))
        try HomeGrants.write(home: home, space: "local:home-m", HomeGrants(listAll: true))
        let m = try #require(try read(home)["local:home-m"] as? [String: Any])
        #expect(m["list_all"] as? Bool == true)
        #expect(m["mentions"] as? [String] == ["ci", "local:ci", "studio"])
    }

    @Test func losesNoGrantWhenSeveralWritersWriteAtOnce() throws {
        let home = temp()
        defer { try? FileManager.default.removeItem(at: home) }
        // Each write opens the lock file itself, so threads exclude each other as two apps do.
        DispatchQueue.concurrentPerform(iterations: 40) { i in
            do { try HomeGrants.write(home: home, space: "local:shared", HomeGrants(mentions: ["s-\(i)"])) } catch { Issue.record(error) }
        }
        let m = try #require(try read(home)["local:shared"] as? [String: Any])
        #expect((m["mentions"] as? [String])?.count == 40)
        let left = try FileManager.default.contentsOfDirectory(atPath: home.appendingPathComponent("agent-home").path)
        #expect(left.sorted() == ["grants.json", "grants.json.lock"])
    }

    @Test func waitsForAnotherAppsLockAndClearsWhatACrashLeft() async throws {
        let home = temp()
        defer { try? FileManager.default.removeItem(at: home) }
        try HomeGrants.write(home: home, space: "local:a", HomeGrants(listAll: true))
        let file = home.appendingPathComponent("agent-home/grants.json")
        try Data("part".utf8).write(to: URL(fileURLWithPath: file.path + ".tmp"))
        var fd = open(file.path + ".lock", O_RDWR)
        defer { if fd >= 0 { close(fd) } }
        try #require(fd >= 0 && flock(fd, LOCK_EX | LOCK_NB) == 0)
        let write = Task { try await HomeGrants.save(home: home, space: "local:b", HomeGrants(listAll: true)) }
        try await Task.sleep(for: .milliseconds(200))
        #expect(try read(home).keys.sorted() == ["local:a"])
        close(fd)
        fd = -1
        try await write.value
        #expect(try read(home).keys.sorted() == ["local:a", "local:b"])
        #expect(!FileManager.default.fileExists(atPath: file.path + ".tmp"))
    }

    @Test @MainActor func appliesOneAppsCallsInTheOrderTheyWereMade() async throws {
        let home = temp()
        defer { try? FileManager.default.removeItem(at: home) }
        let dir = home.appendingPathComponent("agent-home")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        var fd = open(dir.appendingPathComponent("grants.json.lock").path, O_RDWR | O_CREAT | O_EXLOCK | O_NONBLOCK, 0o600)
        defer { if fd >= 0 { close(fd) } }
        try #require(fd >= 0)
        let tasks = (0..<30).map { i in
            Task.immediate {
                try await HomeGrants.save(
                    home: home,
                    space: i.isMultiple(of: 2) ? "local:b" : "local:a",
                    HomeGrants(machines: ["m-\(i)"], mentions: ["s-\(i)"])
                )
            }
        }
        close(fd)
        fd = -1
        for task in tasks { try await task.value }
        let all = try read(home)
        let a = try #require(all["local:a"] as? [String: Any])
        let b = try #require(all["local:b"] as? [String: Any])
        #expect(a["machines"] as? [String] == ["m-29"])
        #expect(b["machines"] as? [String] == ["m-28"])
        #expect((a["mentions"] as? [String])?.count == 15)
        #expect((b["mentions"] as? [String])?.count == 15)
    }

    @Test func makesTheDirectoryAndItsFilesPrivateAlsoOnesThatWereNot() throws {
        let home = temp()
        defer { try? FileManager.default.removeItem(at: home) }
        let dir = home.appendingPathComponent("agent-home")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let files = ["grants.json", "grants.json.lock"].map { dir.appendingPathComponent($0).path }
        for f in files { try Data("{}".utf8).write(to: URL(fileURLWithPath: f)) }
        for f in files { try #require(chmod(f, 0o644) == 0) }
        try #require(chmod(dir.path, 0o755) == 0)
        try HomeGrants.write(home: home, space: "local:a", HomeGrants(listAll: true))
        let modes = try ([dir.path] + files).map { try FileManager.default.attributesOfItem(atPath: $0)[.posixPermissions] as? Int }
        #expect(modes == [0o700, 0o600, 0o600])
    }

    @Test(arguments: ["agent-home", "agent-home/grants.json", "agent-home/grants.json.lock"])
    func refusesASymlink(_ name: String) throws {
        let home = temp()
        defer { try? FileManager.default.removeItem(at: home) }
        let link = home.appendingPathComponent(name), target = home.appendingPathComponent("target")
        try FileManager.default.createDirectory(at: link.deletingLastPathComponent(), withIntermediateDirectories: true)
        if name == "agent-home" {
            try FileManager.default.createDirectory(at: target, withIntermediateDirectories: true)
        } else {
            try Data("untouched".utf8).write(to: target)
        }
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: target)
        #expect(throws: (any Error).self) { try HomeGrants.write(home: home, space: "local:a", HomeGrants(listAll: true)) }
        if name == "agent-home" {
            #expect(try FileManager.default.contentsOfDirectory(atPath: target.path).isEmpty)
        } else {
            #expect(try String(contentsOf: target, encoding: .utf8) == "untouched")
        }
    }

    @Test(arguments: ["{bad", "[]"])
    func refusesToOverwriteCorruptOrNonObjectGrants(_ raw: String) throws {
        let home = temp()
        defer { try? FileManager.default.removeItem(at: home) }
        let dir = home.appendingPathComponent("agent-home")
        let file = dir.appendingPathComponent("grants.json")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        try Data(raw.utf8).write(to: file)
        let err = #expect(throws: NSError.self) { try HomeGrants.write(home: home, space: "local:a", HomeGrants(listAll: true)) }
        if raw == "[]" {
            #expect(err?.domain == NSPOSIXErrorDomain && err?.code == Int(EFTYPE))
        } else {
            #expect(err?.domain == NSCocoaErrorDomain)
        }
        #expect(try String(contentsOf: file, encoding: .utf8) == raw)
        let left = try FileManager.default.contentsOfDirectory(atPath: dir.path)
        #expect(left.sorted() == ["grants.json", "grants.json.lock"])
    }

    @Test(.enabled(if: geteuid() != 0))
    func refusesToOverwriteAnUnreadableGrantsFile() throws {
        let home = temp()
        defer { try? FileManager.default.removeItem(at: home) }
        let dir = home.appendingPathComponent("agent-home")
        let file = dir.appendingPathComponent("grants.json")
        let raw = #"{"local:keep":{"list_all":true,"machines":[]}}"#
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        try Data(raw.utf8).write(to: file)
        try #require(chmod(file.path, 0o000) == 0)
        defer { _ = chmod(file.path, 0o600) }
        let err = #expect(throws: NSError.self) { try HomeGrants.write(home: home, space: "local:a", HomeGrants(listAll: true)) }
        #expect(err?.domain == NSPOSIXErrorDomain && err?.code == Int(EACCES))
        let mode = try FileManager.default.attributesOfItem(atPath: file.path)[.posixPermissions] as? Int
        #expect(mode.map { $0 & 0o777 } == 0o000)
        let left = try FileManager.default.contentsOfDirectory(atPath: dir.path)
        #expect(left.sorted() == ["grants.json", "grants.json.lock"])
        try #require(chmod(file.path, 0o600) == 0)
        #expect(try String(contentsOf: file, encoding: .utf8) == raw)
    }

    @Test func usesCuaHomeElseDotCua() {
        #expect(HomeGrants.cuaHome(["CUA_HOME": "/x/y"]).path == "/x/y")
        #expect(HomeGrants.cuaHome(["HOME": "/Users/z"]).path == "/Users/z/.cua")
    }
}
