import Foundation
import Testing

@testable import lume

/// The `UpdateApplyError` that `body` throws, or nil if it throws none.
private func thrown(_ body: () throws -> Void) -> UpdateApplyError? {
    do {
        try body()
        return nil
    } catch {
        return error as? UpdateApplyError
    }
}

struct UpdateApplyTests {
    /// A throwaway home, temp directory and environment for one update run.
    private struct Sandbox {
        let root: URL
        let home: URL
        let temporary: URL
        let marker: URL
        var environment: [String: String]

        init() throws {
            root = FileManager.default.temporaryDirectory
                .appendingPathComponent("lume-update-tests-\(UUID().uuidString)", isDirectory: true)
            home = root.appendingPathComponent("home", isDirectory: true)
            temporary = root.appendingPathComponent("tmp", isDirectory: true)
            marker = root.appendingPathComponent("installer-ran")
            for directory in [home, temporary] {
                try FileManager.default.createDirectory(
                    at: directory, withIntermediateDirectories: true)
            }
            environment = [
                "HOME": home.path, "PATH": "/usr/bin:/bin", "TEST_MARKER": marker.path,
            ]
        }

        var installerRan: Bool { FileManager.default.fileExists(atPath: marker.path) }

        func leftovers() throws -> [String] {
            try FileManager.default.contentsOfDirectory(atPath: temporary.path)
        }

        func apply(
            version: String = "9.8.7",
            download: (String, URL) throws -> Void
        ) throws {
            try LumeVersionCheck.applyUpdate(
                version: version,
                environment: environment,
                scriptURL: "https://example.invalid/install.sh",
                temporaryDirectory: temporary,
                download: download
            )
        }

        func cleanUp() { try? FileManager.default.removeItem(at: root) }
    }

    /// Installs a `lume` that reports `reported`, as install.sh would.
    private static func installer(reporting reported: String) -> String {
        """
        #!/bin/bash
        set -e
        echo "$LUME_VERSION $LUME_INSTALL_CHANNEL $*" > "$TEST_MARKER"
        bin="${INSTALL_DIR:-$HOME/.local/bin}"
        mkdir -p "$bin"
        printf '#!/bin/sh\\necho "%s"\\n' "\(reported)" > "$bin/lume"
        chmod 755 "$bin/lume"

        """
    }

    private static func write(_ script: String) -> (String, URL) throws -> Void {
        { _, destination in try Data(script.utf8).write(to: destination) }
    }

    @Test func successRunsTheInstallerAndConfirmsTheVersion() throws {
        let sandbox = try Sandbox()
        defer { sandbox.cleanUp() }

        try sandbox.apply(download: Self.write(Self.installer(reporting: "9.8.7")))

        #expect(
            try String(contentsOf: sandbox.marker, encoding: .utf8)
                == "9.8.7 update_apply --no-background-service\n")
        #expect(try sandbox.leftovers().isEmpty)
    }

    @Test func versionIsReadFromTheCustomInstallDirectory() throws {
        var sandbox = try Sandbox()
        defer { sandbox.cleanUp() }
        let custom = sandbox.root.appendingPathComponent("custom bin")
        sandbox.environment["INSTALL_DIR"] = custom.path

        try sandbox.apply(download: Self.write(Self.installer(reporting: "9.8.7")))
        #expect(FileManager.default.fileExists(atPath: custom.appendingPathComponent("lume").path))
    }

    @Test func scriptIsPrivateToTheUser() throws {
        let sandbox = try Sandbox()
        defer { sandbox.cleanUp() }
        func mode(_ url: URL) throws -> Int? {
            try FileManager.default.attributesOfItem(atPath: url.path)[.posixPermissions] as? Int
        }

        try sandbox.apply { _, destination in
            #expect(try mode(destination) == 0o600)
            #expect(try mode(destination.deletingLastPathComponent()) == 0o700)
            let handle = try FileHandle(forWritingTo: destination)
            try handle.write(contentsOf: Data(Self.installer(reporting: "9.8.7").utf8))
            try handle.close()
        }
    }

    @Test func failedDownloadNeverRunsAPartialScript() throws {
        let sandbox = try Sandbox()
        defer { sandbox.cleanUp() }
        let failure = UpdateApplyError.downloadFailed(url: "u", curlStatus: 18)

        #expect(throws: failure) {
            try sandbox.apply { _, destination in
                try Data(Self.installer(reporting: "9.8.7").utf8).write(to: destination)
                throw failure
            }
        }
        #expect(!sandbox.installerRan)
        #expect(try sandbox.leftovers().isEmpty)
    }

    @Test(arguments: [
        "",
        "<!DOCTYPE html>\n<html>Sign in to Wi-Fi</html>\n",
        "echo ran > \"$TEST_MARKER\"\n",
        "#!/usr/bin/python3\nprint('hi')\n",
        // Cut off inside a function.
        "#!/bin/bash\necho ran > \"$TEST_MARKER\"\nmain() {\n  echo hi\n",
    ])
    func invalidScriptIsNeverRun(script: String) throws {
        let sandbox = try Sandbox()
        defer { sandbox.cleanUp() }

        let error = thrown {
            try sandbox.apply(download: Self.write(script))
        }
        guard case .invalidInstaller = error else {
            Issue.record("unexpected error: \(String(describing: error))")
            return
        }
        #expect(!sandbox.installerRan)
        #expect(try sandbox.leftovers().isEmpty)
    }

    @Test(arguments: ["#!/bin/sh", "#!/bin/bash -e", "#!/usr/bin/env bash", "#! /bin/bash"])
    func shellScriptHeadersAreAccepted(header: String) throws {
        let sandbox = try Sandbox()
        defer { sandbox.cleanUp() }
        let script = sandbox.root.appendingPathComponent("script")
        try Data("\(header)\ntrue\n".utf8).write(to: script)
        try LumeVersionCheck.validateInstallScript(at: script)
    }

    @Test func installerExitStatusIsPropagated() throws {
        let sandbox = try Sandbox()
        defer { sandbox.cleanUp() }

        let error = thrown {
            try sandbox.apply(download: Self.write("#!/bin/bash\nexit 37\n"))
        }
        #expect(error == .installerFailed(status: 37))
        #expect(error?.exitStatus == 37)
        #expect(try sandbox.leftovers().isEmpty)
    }

    @Test func installerThatInstallsNothingIsAFailure() throws {
        let sandbox = try Sandbox()
        defer { sandbox.cleanUp() }

        let error = thrown {
            try sandbox.apply(download: Self.write("#!/bin/bash\ntrue\n"))
        }
        #expect(error == .versionMismatch(expected: "9.8.7", installed: nil))
        #expect(error?.exitStatus == 1)
    }

    @Test func installerThatLeavesAnotherVersionIsAFailure() throws {
        let sandbox = try Sandbox()
        defer { sandbox.cleanUp() }

        #expect(throws: UpdateApplyError.versionMismatch(expected: "9.8.7", installed: "9.8.70")) {
            try sandbox.apply(download: Self.write(Self.installer(reporting: "9.8.70")))
        }
    }

    // Real curl: port 1 refuses the connection, and the other schemes are not HTTPS.
    @Test(arguments: ["https://127.0.0.1:1/install.sh", "http://127.0.0.1:1/install.sh", "file"])
    func curlFailureIsAnError(url: String) throws {
        let sandbox = try Sandbox()
        defer { sandbox.cleanUp() }
        let local = sandbox.root.appendingPathComponent("local.sh")
        try Data(Self.installer(reporting: "9.8.7").utf8).write(to: local)
        let source = url == "file" ? local.absoluteString : url

        let error = thrown {
            try sandbox.apply { _, destination in
                try LumeVersionCheck.downloadInstallScript(from: source, to: destination)
            }
        }
        guard case .downloadFailed(source, let status) = error else {
            Issue.record("unexpected error: \(String(describing: error))")
            return
        }
        #expect(status != 0)
        #expect(!sandbox.installerRan)
    }
}
