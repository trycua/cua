// SPDX-License-Identifier: MIT

import Darwin
import Foundation

/// The tar.gz a GCS image is. A VM directory also holds the guest's saved
/// memory, screen passwords, run records and backups of its disk. None of that
/// may be published, or accepted from a publisher, so only `files` are ever
/// packed or unpacked.
enum VMImageArchive {
    static let files = ["config.json", "nvram.bin", "disk.img"]

    private static let tar = URL(fileURLWithPath: "/usr/bin/tar")
    /// Extended attributes and ACLs describe this host, not the VM.
    private static let contentOnly = [
        "--no-mac-metadata", "--no-xattrs", "--no-acls", "--no-fflags",
    ]

    /// Packs the image files of `vm`, each a regular file, at the archive's top.
    static func create(from vm: URL, at archive: URL) throws {
        for name in files { try requireRegularFile(vm.appendingPathComponent(name)) }
        let owner = ["--numeric-owner", "--uid", "0", "--gid", "0"]
        guard try run(["-czf", archive.path] + contentOnly + owner + ["-C", vm.path] + files) else {
            throw GCSRegistryError.archiveCreationFailed(vm.path)
        }
    }

    /// Unpacks the image files into the empty `directory` and returns where they
    /// are: at its top, or in the one directory earlier versions packed. Those
    /// versions packed the whole VM directory; its other files stay behind.
    static func extract(_ archive: URL, to directory: URL) throws -> URL {
        // tar's `*` also matches `/`: refuse deeper paths and longer names.
        let excluded = ["*/*/*"] + files.map { "*[!/]\($0)" }
        let filters =
            excluded.flatMap { ["--exclude", $0] } + files.flatMap { ["--include", "*\($0)"] }
        guard try run(["-xzf", archive.path, "-C", directory.path] + contentOnly + filters) else {
            throw GCSRegistryError.extractionFailed(archive.lastPathComponent)
        }
        try GCSImageRegistry.requireOrdinaryFiles(in: directory)
        let vm = try GCSImageRegistry.vmDirectory(in: directory)
        for name in try FileManager.default.contentsOfDirectory(atPath: vm.path) {
            guard files.contains(name) else { throw GCSRegistryError.unsupportedFile(name) }
            try requireRegularFile(vm.appendingPathComponent(name), ownedOnlyHere: true)
        }
        return vm
    }

    /// `ownedOnlyHere` also refuses a hard link: an archive could link a name to
    /// a file that already is on this host.
    private static func requireRegularFile(_ file: URL, ownedOnlyHere: Bool = false) throws {
        var info = stat()
        guard lstat(file.path, &info) == 0 else {
            throw GCSRegistryError.missingFile(file.lastPathComponent)
        }
        guard info.st_mode & S_IFMT == S_IFREG, !ownedOnlyHere || info.st_nlink == 1 else {
            throw GCSRegistryError.unsupportedFile(file.lastPathComponent)
        }
    }

    private static func run(_ arguments: [String]) throws -> Bool {
        let process = Process()
        process.executableURL = tar
        process.arguments = arguments
        try process.run()
        process.waitUntilExit()
        return process.terminationStatus == 0
    }
}
