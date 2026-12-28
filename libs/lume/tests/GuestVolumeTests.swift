import Darwin
import Foundation
import Testing

@testable import lume

/// A directory standing in for a mounted guest volume, and a host file and
/// directory that links on it name.
struct GuestVolumeTests {
    private final class Fixture {
        let base: URL
        let volume: URL
        let host: URL
        var hostFile: URL { host.appendingPathComponent("file.plist") }

        init() throws {
            base = FileManager.default.temporaryDirectory
                .appendingPathComponent("lume-guest-volume-\(UUID().uuidString)")
            volume = base.appendingPathComponent("volume")
            host = base.appendingPathComponent("host")
            for directory in [volume, host] {
                try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            }
            try writePlist(["host": "keep"], to: hostFile)
            try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: hostFile.path)
        }

        deinit { try? FileManager.default.removeItem(at: base) }

        func path(_ relative: String) -> URL { volume.appendingPathComponent(relative) }

        func writePlist(_ plist: [String: Any], to url: URL) throws {
            try FileManager.default.createDirectory(
                at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0).write(to: url)
        }

        func link(_ relative: String, to target: URL) throws {
            let url = path(relative)
            try FileManager.default.createDirectory(
                at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            try? FileManager.default.removeItem(at: url)
            try FileManager.default.createSymbolicLink(at: url, withDestinationURL: target)
        }

        /// What a freshly installed Data volume has.
        func makeDataVolume() throws {
            let node = "private/var/db/dslocal/nodes/Default"
            try writePlist(["uid": ["0"]], to: path("\(node)/users/root.plist"))
            for group in ["admin", "staff"] {
                try writePlist(["users": ["root"]], to: path("\(node)/groups/\(group).plist"))
            }
        }

        func requireHostUntouched() throws {
            let plist = try PropertyListSerialization.propertyList(
                from: Data(contentsOf: hostFile), format: nil) as? [String: String]
            #expect(plist == ["host": "keep"])
            let attributes = try FileManager.default.attributesOfItem(atPath: hostFile.path)
            #expect(attributes[.posixPermissions] as? Int == 0o600)
            #expect(try FileManager.default.contentsOfDirectory(atPath: host.path) == ["file.plist"])
        }
    }

    private let fixture: Fixture
    init() throws { fixture = try Fixture() }

    @Test("reads, writes, lists and creates inside the volume")
    func ordinaryFiles() throws {
        let volume = try GuestVolume(at: fixture.volume)
        #expect(try !volume.exists("a/b/file"))
        #expect(try volume.list("a/b").isEmpty)
        try volume.createDirectory("a/b", mode: 0o750)
        #expect(try volume.permissions("a/b") == 0o750)
        // An existing directory keeps its mode.
        try volume.createDirectory("a/b", mode: 0o755)
        #expect(try volume.permissions("a/b") == 0o750)
        try volume.write(Data("first, longer".utf8), to: "a/b/file", mode: 0o400)
        #expect(try volume.permissions("a/b/file") == 0o400)

        // In place, also when the file is read-only.
        let inode = try inode("a/b/file")
        try volume.write(Data("second".utf8), to: "a/b/file", mode: 0o600)
        #expect(try volume.read("a/b/file") == Data("second".utf8))
        #expect(try self.inode("a/b/file") == inode)
        #expect(try volume.list("a/b") == ["file"])
        #expect(throws: GuestVolume.VolumeError.self) { try volume.read("../host/file.plist") }
    }

    private func inode(_ path: String) throws -> Int {
        let attributes = try FileManager.default.attributesOfItem(atPath: fixture.path(path).path)
        return try #require(attributes[.systemFileNumber] as? Int)
    }

    @Test("no operation goes through a link, last or in the middle")
    func links() throws {
        try fixture.link("file", to: fixture.hostFile)
        try fixture.link("directory", to: fixture.host)
        try fixture.link("dangling", to: fixture.host.appendingPathComponent("created"))
        let volume = try GuestVolume(at: fixture.volume)

        for path in ["file", "directory", "dangling", "directory/file.plist", "directory/new"] {
            #expect(throws: GuestVolume.VolumeError.unsafePath(path)) { try volume.read(path) }
            #expect(throws: GuestVolume.VolumeError.self) { try volume.exists(path) }
            #expect(throws: GuestVolume.VolumeError.self) { try volume.write(Data("x".utf8), to: path, mode: 0o644) }
            #expect(throws: GuestVolume.VolumeError.self) { try volume.createDirectory(path, mode: 0o777) }
            #expect(throws: GuestVolume.VolumeError.self) { try volume.setPermissions(path, 0o777) }
            #expect(throws: GuestVolume.VolumeError.self) { try volume.list(path) }
        }
        try fixture.requireHostUntouched()
    }

    @Test("a FIFO is refused without waiting for it")
    func fifo() throws {
        #expect(mkfifo(fixture.path("fifo").path, 0o644) == 0)
        let volume = try GuestVolume(at: fixture.volume)
        #expect(throws: GuestVolume.VolumeError.self) { try volume.read("fifo") }
        #expect(throws: GuestVolume.VolumeError.self) { try volume.write(Data(), to: "fifo", mode: 0o644) }
    }

    @Test("the patcher prepares an ordinary volume")
    @MainActor
    func patchesOrdinaryVolume() throws {
        try fixture.makeDataVolume()
        // As the installer leaves it: not searchable by its owner.
        let node = fixture.path("private/var/db/dslocal/nodes/Default").path
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: node)
        try MacOSOfflineSetupPatcher().patchMountedDataVolume(at: fixture.volume)

        func plist(_ path: String) throws -> [String: Any] {
            try #require(
                try PropertyListSerialization.propertyList(
                    from: Data(contentsOf: fixture.path(path)), format: nil) as? [String: Any])
        }
        #expect(try plist("private/var/db/dslocal/nodes/Default/users/lume.plist")["uid"] as? [String] == ["501"])
        #expect(
            try plist("private/var/db/dslocal/nodes/Default/groups/admin.plist")["users"] as? [String]
                == ["root", "lume"])
        #expect(try plist("Library/Preferences/com.apple.loginwindow.plist")["autoLoginUser"] as? String == "lume")
        #expect(try plist("private/var/db/com.apple.xpc.launchd/disabled.plist")["com.openssh.sshd"] as? Bool == false)
        #expect(FileManager.default.fileExists(atPath: fixture.path("private/etc/kcpassword").path))
        #expect(FileManager.default.fileExists(atPath: fixture.path("Users/lume/Downloads").path))
    }

    @Test("the patcher leaves the guest's private directories private")
    @MainActor
    func patcherKeepsDirectoryModes() throws {
        try fixture.makeDataVolume()
        let directories = [
            "private/var/db/dslocal/nodes/Default/users", "private/var/db/dslocal/nodes/Default/groups",
            "Users/lume/Library/Preferences", "Users/lume/Documents", "Users/lume",
        ]
        for directory in directories {
            let url = fixture.path(directory)
            try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
            try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: url.path)
        }
        try MacOSOfflineSetupPatcher().patchMountedDataVolume(at: fixture.volume)
        let volume = try GuestVolume(at: fixture.volume)
        for directory in directories {
            #expect(try volume.permissions(directory) == 0o700, "\(directory)")
        }
        #expect(try volume.permissions("Users/lume/Downloads") == 0o755)
    }

    @Test("a lume user the guest already has keeps its UID")
    @MainActor
    func patcherKeepsUID() throws {
        try fixture.makeDataVolume()
        let users = "private/var/db/dslocal/nodes/Default/users"
        try fixture.writePlist(["uid": ["501"]], to: fixture.path("\(users)/other.plist"))
        try fixture.writePlist(
            ["uid": ["502"], "generateduid": ["LUME-UUID"]], to: fixture.path("\(users)/lume.plist"))
        try MacOSOfflineSetupPatcher().patchMountedDataVolume(at: fixture.volume)

        let record = try #require(
            try PropertyListSerialization.propertyList(
                from: Data(contentsOf: fixture.path("\(users)/lume.plist")), format: nil) as? [String: Any])
        #expect(record["uid"] as? [String] == ["502"])
        #expect(record["generateduid"] as? [String] == ["LUME-UUID"])
        #expect(
            try String(contentsOf: fixture.path("Users/lume/.CFUserTextEncoding"), encoding: .utf8)
                == "0x1F6:0x0:0x0\n")
    }

    @Test("the patcher stops at a link and changes nothing on the host",
          arguments: [
              "private/etc/kcpassword",
              "private/etc",
              "private/var/db/.AppleSetupDone",
              "private/var/db/com.apple.xpc.launchd/disabled.plist",
              "private/var/db/dslocal/nodes/Default/users/lume.plist",
              "private/var/db/dslocal/nodes/Default/groups/admin.plist",
              "Users/lume",
              "Users/lume/Library/Preferences/ByHost",
              "Users/lume/.CFUserTextEncoding",
              "Library/Preferences",
              "Library/Preferences/com.apple.loginwindow.plist",
          ])
    @MainActor
    func patcherRefusesLinks(path: String) throws {
        try fixture.makeDataVolume()
        let namesDirectory = ["private/etc", "Users/lume", "Library/Preferences"].contains(path)
            || path.hasSuffix("ByHost")
        try fixture.link(path, to: namesDirectory ? fixture.host : fixture.hostFile)
        #expect(throws: GuestVolume.VolumeError.self) {
            try MacOSOfflineSetupPatcher().patchMountedDataVolume(at: fixture.volume)
        }
        try fixture.requireHostUntouched()
    }

    @Test("a linked SystemVersion.plist is not read from the host")
    @MainActor
    func versionLink() throws {
        let version = fixture.host.appendingPathComponent("file.plist")
        try fixture.writePlist(["ProductBuildVersion": "HOST1", "ProductVersion": "99.0"], to: version)
        try fixture.link("System/Library/CoreServices/SystemVersion.plist", to: version)
        #expect(
            MacOSOfflineSetupPatcher().readGuestOSVersion(dataMountPoint: fixture.volume) == .fallback)
    }
}
