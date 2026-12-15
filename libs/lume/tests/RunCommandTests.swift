import Testing

@testable import lume

@MainActor
@Test("run parses repeated additional disk options")
func runCommandParsesAdditionalDisks() throws {
    let root = try Lume.parseAsRoot([
        "run",
        "test-vm",
        "--disk",
        "scratch.img",
        "--disk=cache.img",
    ])
    let command = try #require(root as? Run)

    #expect(command.name == "test-vm")
    #expect(command.additionalDisks == ["scratch.img", "cache.img"])
}

@MainActor
@Test("run parses the root disk stack and caching options")
func runCommandParsesRootDiskOptions() throws {
    let root = try Lume.parseAsRoot([
        "run",
        "test-vm",
        "--root-disk-stack=golden/disk.img+vm-root.asif",
        "--root-disk-caching",
        "cached",
    ])
    let command = try #require(root as? Run)

    #expect(command.rootDiskStack == "golden/disk.img+vm-root.asif")
    #expect(command.rootDiskCaching == .cached)
}

@MainActor
@Test("run defaults to the VM's disk image with automatic caching")
func runCommandDefaultsRootDisk() throws {
    let command = try #require(try Lume.parseAsRoot(["run", "test-vm"]) as? Run)

    #expect(command.rootDiskStack == nil)
    #expect(command.rootDiskCaching == .automatic)
}

@MainActor
@Test("run refuses a root disk stack together with an NBD root")
func runCommandRejectsRootDiskStackWithNBDRoot() throws {
    #expect(throws: (any Error).self) {
        _ = try Lume.parseAsRoot([
            "run",
            "test-vm",
            "--root-disk-stack=golden/disk.img+vm-root.asif",
            "--nbd-root=nbd+unix:///root?socket=/tmp/root.sock",
        ])
    }
}

@MainActor
@Test("run refuses a root disk stack with no layer")
func runCommandRejectsRootDiskStackWithoutLayer() throws {
    #expect(throws: (any Error).self) {
        _ = try Lume.parseAsRoot(["run", "test-vm", "--root-disk-stack=golden/disk.img"])
    }
}
