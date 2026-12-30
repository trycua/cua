import ArgumentParser
import Foundation
import Testing

@testable import lume

@Test("create refuses an invalid CPU count", arguments: ["abc", "0", "-1", "2.5", "4 "])
func createRefusesInvalidCPUCount(value: String) {
    do {
        _ = try Lume.parseAsRoot(["create", "test-vm", "--cpu=\(value)"])
        Issue.record("--cpu '\(value)' was accepted")
    } catch {
        #expect(Lume.message(for: error).contains("Invalid CPU count '\(value)'"))
    }
}

// ArgumentParser itself reports these two as a missing value.
@Test("create refuses an empty CPU count and a separate negative one", arguments: [
    ["--cpu="], ["--cpu", "-1"],
])
func createRefusesUnparsableCPUCount(arguments: [String]) {
    #expect(throws: (any Error).self) {
        try Lume.parseAsRoot(["create", "test-vm"] + arguments)
    }
}

@Test("create keeps a valid CPU count and the default")
func createParsesCPUCount() throws {
    let explicit = try #require(try Lume.parseAsRoot(["create", "test-vm", "--cpu", "6"]) as? Create)
    #expect(explicit.cpu == 6)
    let standard = try #require(try Lume.parseAsRoot(["create", "test-vm"]) as? Create)
    #expect(standard.cpu == 4)
}

@Test("create refuses invalid sizes", arguments: ["--memory", "--disk-size"], ["abc", "0", "0GB", "-1", ""])
func createRefusesInvalidSizes(option: String, value: String) {
    #expect(throws: (any Error).self) {
        try Lume.parseAsRoot(["create", "test-vm", "\(option)=\(value)"])
    }
}

@Test("run refuses a malformed shared directory", arguments: [
    "", " ", ":", ":ro", ":rw", "/tmp:", "/tmp:rx", "/tmp:ro:rw", "/tmp::ro",
])
func runRefusesMalformedSharedDirectory(value: String) {
    // Also with --detach, which must fail before a background process starts.
    for extra in [[], ["--detach"]] {
        do {
            _ = try Lume.parseAsRoot(["run", "test-vm", "--shared-dir", value] + extra)
            Issue.record("--shared-dir '\(value)' was accepted")
        } catch {
            #expect(Lume.message(for: error).contains("Invalid --shared-dir '\(value)'"))
        }
    }
}

@Test("run parses shared directory modes", arguments: [
    ("/tmp/src", false), ("/tmp/src:rw", false), ("/tmp/src:ro", true), ("/tmp/src:RO", true),
])
func runParsesSharedDirectory(value: String, readOnly: Bool) throws {
    let directory = try Run.parseSharedDirectory(value)
    #expect(directory.hostPath == "/tmp/src")
    #expect(directory.readOnly == readOnly)
}

@Test("run refuses an invalid network mode while parsing its arguments")
func runRefusesInvalidNetworkMode() {
    do {
        _ = try Lume.parseAsRoot(["run", "test-vm", "--detach", "--network", "bogus"])
        Issue.record("--network bogus was accepted")
    } catch {
        #expect(Lume.message(for: error).contains("Invalid network mode 'bogus'"))
    }
}
