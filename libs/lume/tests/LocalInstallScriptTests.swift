import Foundation
import Testing

/// Runs `scripts/tests/local-install-isolation-test.sh`, which installs and
/// uninstalls `lume-local` into a fake HOME (swift, codesign and launchctl are
/// stubs) and checks that the released Lume's files, LaunchAgent and port are
/// never touched. It lives here so `swift test` runs it in CI.
private let isolationScript = scriptTest("local-install-isolation-test.sh")

/// Runs `install.sh` with a stubbed download and code signature: nothing
/// unverified is installed, and a failed install keeps the previous one.
private let verificationScript = scriptTest("install-verification-test.sh")

/// Runs the steps of `setup-cua.sh` with stubs: passwords stay data and private,
/// and only pinned or verified downloads are installed.
private let guestSetupScript = scriptTest("setup-cua-test.sh")

/// Runs the source build scripts with a stubbed swift and the real codesign: the
/// signed lume launches and may start VMs.
private let localSigningScript = scriptTest("local-signing-test.sh")

private func scriptTest(_ name: String) -> URL {
    URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()  // tests/
        .deletingLastPathComponent()  // libs/lume/
        .appendingPathComponent("scripts/tests/\(name)")
}

@Test(
    "install-local.sh and uninstall-local.sh never touch the released Lume",
    .enabled(if: FileManager.default.isExecutableFile(atPath: isolationScript.path))
)
func localInstallIsolation() throws {
    try run(isolationScript)
}

@Test(
    "install.sh installs only a verified release and keeps the previous one on failure",
    .enabled(if: FileManager.default.isExecutableFile(atPath: verificationScript.path))
)
func installVerification() throws {
    try run(verificationScript)
}

@Test(
    "setup-cua.sh keeps the VM password private and installs only fixed or verified downloads",
    .enabled(if: FileManager.default.isExecutableFile(atPath: guestSetupScript.path))
)
func guestSetup() throws {
    try run(guestSetupScript)
}

@Test(
    "Source builds launch and keep the virtualization entitlement",
    .enabled(if: FileManager.default.isExecutableFile(atPath: localSigningScript.path))
)
func localSigning() throws {
    try run(localSigningScript)
}

private func run(_ script: URL) throws {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/bin/bash")
    process.arguments = [script.path]
    // Keep anything outside the script's own fake HOME from leaking in.
    var environment = ProcessInfo.processInfo.environment
    for name in ["LUME_HOME", "LUME_LOCAL_HOME", "LUME_LOCAL_INSTALL_DIR", "LUME_LOCAL_LOG_DIR", "SUDO_USER"] {
        environment.removeValue(forKey: name)
    }
    process.environment = environment
    let output = Pipe()
    process.standardOutput = output
    process.standardError = output

    try process.run()
    let log = String(decoding: output.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
    process.waitUntilExit()

    #expect(process.terminationStatus == 0, "\(log)")
}
