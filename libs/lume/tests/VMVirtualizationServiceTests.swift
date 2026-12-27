import Foundation
import Testing
import Virtualization
@testable import lume

@MainActor
@Test("macOS automount directories keep a live-update placeholder and disambiguate names")
func testSharedDirectoryGrouping() throws {
    let tag = VZVirtioFileSystemDeviceConfiguration.macOSGuestAutomountTag
    let sharedDirectories = [
        SharedDirectory(hostPath: "/tmp/first/Shared", tag: tag, readOnly: false),
        SharedDirectory(hostPath: "/tmp/second/Shared", tag: tag, readOnly: true),
    ]

    let devices = BaseVirtualizationService.createDirectorySharingDevices(
        sharedDirectories: sharedDirectories,
        withLiveUpdatePlaceholder: true
    )
    let device = try #require(devices.first as? VZVirtioFileSystemDeviceConfiguration)
    let share = try #require(device.share as? VZMultipleDirectoryShare)

    #expect(devices.count == 1)
    #expect(device.tag == tag)
    let names = Swift.Set<String>(share.directories.keys)
    #expect(names == Swift.Set([".lume-live-share", "Shared", "Shared (2)"]))
    #expect(share.directories[".lume-live-share"]?.isReadOnly == true)
    #expect(share.directories[".lume-live-share"]?.url.path == "/var/empty")
    #expect(share.directories["Shared"]?.isReadOnly == false)
    #expect(share.directories["Shared (2)"]?.isReadOnly == true)
}

@MainActor
@Test("Only live macOS automount shares receive the placeholder")
func testLiveSharePlaceholderScope() throws {
    let tag = VZVirtioFileSystemDeviceConfiguration.macOSGuestAutomountTag
    let automountShare = try #require(
        BaseVirtualizationService.createDirectoryShare(
            [],
            withLiveUpdatePlaceholder: true
        ) as? VZMultipleDirectoryShare
    )
    let regularShare = try #require(
        BaseVirtualizationService.createDirectoryShare([]) as? VZMultipleDirectoryShare
    )

    #expect(Swift.Set(automountShare.directories.keys) == [".lume-live-share"])
    #expect(regularShare.directories.isEmpty)

    let regularDevices = BaseVirtualizationService.createDirectorySharingDevices(
        sharedDirectories: [
            SharedDirectory(hostPath: "/tmp/regular", tag: tag, readOnly: false)
        ]
    )
    let regularDevice = try #require(
        regularDevices.first as? VZVirtioFileSystemDeviceConfiguration
    )
    let regularDeviceShare = try #require(regularDevice.share as? VZMultipleDirectoryShare)
    #expect(regularDeviceShare.directories[".lume-live-share"] == nil)
}

@MainActor
private func withTemporaryDiskImages(
    _ specs: [(name: String, readOnlyOnDisk: Bool)],
    body: ([Path]) throws -> Void
) throws {
    let directory = FileManager.default.temporaryDirectory
        .appendingPathComponent("lume-vm-service-tests-\(UUID().uuidString)", isDirectory: true)
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    defer {
        for spec in specs where spec.readOnlyOnDisk {
            let fileURL = directory.appendingPathComponent(spec.name, isDirectory: false)
            try? FileManager.default.setAttributes(
                [.posixPermissions: 0o644],
                ofItemAtPath: fileURL.path
            )
        }
        try? FileManager.default.removeItem(at: directory)
    }

    let sector = Data(repeating: 0, count: 512)
    let paths = try specs.map { spec -> Path in
        let fileURL = directory.appendingPathComponent(spec.name, isDirectory: false)
        try sector.write(to: fileURL)
        if spec.readOnlyOnDisk {
            try FileManager.default.setAttributes(
                [.posixPermissions: 0o444],
                ofItemAtPath: fileURL.path
            )
        }
        return Path(fileURL)
    }
    try body(paths)
}

private func canonicalFileURL(_ url: URL) -> URL {
    url.resolvingSymlinksInPath().standardizedFileURL
}

@MainActor
private func expectDiskAttachment(
    _ device: VZStorageDeviceConfiguration,
    expectedPath: Path,
    readOnly: Bool,
    cachingMode: VZDiskImageCachingMode = .cached,
    synchronizationMode: VZDiskImageSynchronizationMode = .fsync
) throws {
    let attachment = try #require(device.attachment as? VZDiskImageStorageDeviceAttachment)
    #expect(canonicalFileURL(attachment.url) == canonicalFileURL(expectedPath.url))
    #expect(attachment.isReadOnly == readOnly)
    #expect(attachment.cachingMode == cachingMode)
    #expect(attachment.synchronizationMode == synchronizationMode)
}

private func makeStorageContext(
    diskPath: Path,
    mount: Path? = nil,
    usbMassStoragePaths: [Path]? = nil,
    additionalDiskPaths: [Path]? = nil
) -> VMVirtualizationServiceContext {
    VMVirtualizationServiceContext(
        cpuCount: 2,
        memorySize: 2 * 1024 * 1024 * 1024,
        display: "1024x768",
        sharedDirectories: nil,
        mount: mount,
        hardwareModel: nil,
        machineIdentifier: nil,
        macAddress: "02:00:00:00:00:01",
        diskPath: diskPath,
        nvramPath: Path("/tmp/lume-test-nvram"),
        recoveryMode: false,
        usbMassStoragePaths: usbMassStoragePaths,
        additionalDiskPaths: additionalDiskPaths,
        networkMode: .nat
    )
}

@MainActor
@Test("macOS VM storage devices use cached mode with fsync and preserve read-only semantics")
func testDarwinStorageDevicesUseCachedFsync() throws {
    try withTemporaryDiskImages([
        ("disk.img", false),
        ("mount.iso", true),
        ("usb.img", true),
        ("extra.img", false),
    ]) { paths in
        let primary = paths[0]
        let mount = paths[1]
        let usb = paths[2]
        let extra = paths[3]

        do {
            let primaryOnly = try DarwinVirtualizationService.createStorageDevices(
                for: makeStorageContext(diskPath: primary)
            )
            #expect(primaryOnly.count == 1)
            #expect(primaryOnly[0] is VZVirtioBlockDeviceConfiguration)
            try expectDiskAttachment(primaryOnly[0], expectedPath: primary, readOnly: false)
        }

        let allDevices = try DarwinVirtualizationService.createStorageDevices(
            for: makeStorageContext(
                diskPath: primary,
                mount: mount,
                usbMassStoragePaths: [usb],
                additionalDiskPaths: [extra]
            )
        )

        if #available(macOS 15.0, *) {
            #expect(allDevices.count == 4)
            #expect(allDevices[0] is VZVirtioBlockDeviceConfiguration)
            try expectDiskAttachment(allDevices[0], expectedPath: primary, readOnly: false)
            #expect(allDevices[1] is VZVirtioBlockDeviceConfiguration)
            try expectDiskAttachment(allDevices[1], expectedPath: mount, readOnly: true)
            #expect(allDevices[2] is VZUSBMassStorageDeviceConfiguration)
            try expectDiskAttachment(allDevices[2], expectedPath: usb, readOnly: true)
            #expect(allDevices[3] is VZVirtioBlockDeviceConfiguration)
            try expectDiskAttachment(allDevices[3], expectedPath: extra, readOnly: false)
        } else {
            #expect(allDevices.count == 3)
            #expect(allDevices[0] is VZVirtioBlockDeviceConfiguration)
            try expectDiskAttachment(allDevices[0], expectedPath: primary, readOnly: false)
            #expect(allDevices[1] is VZVirtioBlockDeviceConfiguration)
            try expectDiskAttachment(allDevices[1], expectedPath: mount, readOnly: true)
            #expect(allDevices[2] is VZVirtioBlockDeviceConfiguration)
            try expectDiskAttachment(allDevices[2], expectedPath: extra, readOnly: false)
        }
    }
}

@MainActor
@Test("Base storage device helpers default to cached mode with fsync and honor overrides")
func testBaseStorageDeviceDefaultsAndOverrides() throws {
    try withTemporaryDiskImages([
        ("rw.img", false),
        ("ro.img", true),
        ("usb-ro.img", true),
    ]) { paths in
        let rw = paths[0]
        let ro = paths[1]
        let usbRo = paths[2]

        let defaultRW = try BaseVirtualizationService.createStorageDeviceConfiguration(diskPath: rw)
        #expect(defaultRW is VZVirtioBlockDeviceConfiguration)
        try expectDiskAttachment(defaultRW, expectedPath: rw, readOnly: false)

        let defaultRO = try BaseVirtualizationService.createStorageDeviceConfiguration(
            diskPath: ro,
            readOnly: true
        )
        #expect(defaultRO is VZVirtioBlockDeviceConfiguration)
        try expectDiskAttachment(defaultRO, expectedPath: ro, readOnly: true)

        let defaultUSB = try BaseVirtualizationService.createUSBMassStorageDeviceConfiguration(
            diskPath: usbRo,
            readOnly: true
        )
        if #available(macOS 15.0, *) {
            #expect(defaultUSB is VZUSBMassStorageDeviceConfiguration)
        } else {
            #expect(defaultUSB is VZVirtioBlockDeviceConfiguration)
        }
        try expectDiskAttachment(defaultUSB, expectedPath: usbRo, readOnly: true)

        let explicitAutomatic = try BaseVirtualizationService.createStorageDeviceConfiguration(
            diskPath: ro,
            readOnly: true,
            cachingMode: .automatic
        )
        try expectDiskAttachment(
            explicitAutomatic,
            expectedPath: ro,
            readOnly: true,
            cachingMode: .automatic
        )
    }
}
