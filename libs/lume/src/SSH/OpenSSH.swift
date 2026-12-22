import ArgumentParser
import Foundation

/// OpenSSH owns key handling, agent access, terminal setup and host verification.
/// Use the VM name for Host matching, but connect to the address reported by Lume.
struct OpenSSH {
    let name: String
    let address: String

    // Only pass simple host aliases to OpenSSH. Config directives such as
    // Match exec may interpolate the alias into a shell command.
    var validAlias: Bool {
        name.wholeMatch(of: /[A-Za-z0-9_\.][A-Za-z0-9_.-]*/) != nil
    }

    // A wildcard User or IdentityFile alone must not change password defaults
    // for every VM. Require a mapping to this guest or an explicit host-key alias.
    func matches(_ configuration: String) -> Bool {
        configuration.split(separator: "\n").contains { line in
            let fields = line.split(separator: " ", maxSplits: 1)
            guard fields.count == 2 else { return false }
            switch fields[0] {
            case "hostkeyalias": return fields[1] == name
            case "hostname": return fields[1] == address || fields[1] == "\(name).local"
            default: return false
            }
        }
    }

    func hasGuestConfiguration() throws -> Bool {
        guard validAlias else { return false }
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/ssh")
        process.arguments = ["-G", "-T", "--", name]
        process.standardInput = FileHandle.nullDevice
        let output = Pipe()
        process.standardOutput = output
        try process.run()
        let data = output.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        guard process.terminationStatus == 0 else {
            throw SSHError.connectionFailed("Cannot read OpenSSH configuration for \(name)")
        }
        return matches(String(decoding: data, as: UTF8.self))
    }

    func arguments(user: String?, identityFile: String?, command: [String]) throws -> [String] {
        guard validAlias else { throw ValidationError("Invalid SSH host alias: \(name)") }
        var args = ["-o", "HostName=\(address)", "-o", "PreferredAuthentications=publickey"]
        if let user { args += ["-l", user] }
        if let identityFile {
            let path = (identityFile as NSString).expandingTildeInPath
            guard FileManager.default.isReadableFile(atPath: path) else {
                throw ValidationError("Cannot read SSH identity file: \(path)")
            }
            args += ["-i", path, "-o", "IdentitiesOnly=yes"]
        }
        args += ["--", name]
        if !command.isEmpty { args.append(SSH.formatRemoteCommand(command)) }
        return args
    }

    func run(arguments: [String], timeout: Int) throws {
        let executable = "/usr/bin/ssh"
        // Replacing the process keeps the terminal, signals and exit status intact.
        if timeout == 0 {
            var argv = ([executable] + arguments).map { strdup($0) }
            defer { argv.forEach { free($0) } }
            argv.append(nil)
            execv(executable, &argv)
            throw SSHError.execFailed
        }

        let process = Process()
        process.executableURL = URL(fileURLWithPath: executable)
        process.arguments = arguments
        let done = DispatchSemaphore(value: 0)
        process.terminationHandler = { _ in done.signal() }
        try process.run()
        if done.wait(timeout: .now() + .seconds(timeout)) == .timedOut {
            if process.isRunning { process.terminate() }
            process.waitUntilExit()
            throw SSHError.timeout
        }
        if process.terminationStatus != 0 { throw ExitCode(process.terminationStatus) }
    }
}
