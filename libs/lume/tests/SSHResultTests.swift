import Foundation
import Testing
@testable import lume

struct SSHResultTests {
    @Test func commandOutputDrainsBothStreamsWithoutMixingBytes() throws {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/bin/sh")
        process.arguments = ["-c", "/bin/dd if=/dev/zero bs=65536 count=2 >&2 2>/dev/null; printf '\\377\\000\\012'"]
        let stdout = Pipe()
        let stderr = Pipe()
        process.standardOutput = stdout
        process.standardError = stderr
        try process.run()

        let (output, errors) = SystemSSHClient.readCommandOutput(
            stdout: stdout.fileHandleForReading, stderr: stderr.fileHandleForReading
        )
        process.waitUntilExit()

        #expect(process.terminationStatus == 0)
        #expect(output == Data([0xff, 0x00, 0x0a]))
        #expect(errors == Data(repeating: 0, count: 131_072))
    }

    @Test func cliProducesExactBinaryStdoutAndSeparateStderr() throws {
        let output = Data([0xff, 0x00, 0x80])
        let errors = Data("diagnostic\n".utf8)
        let result = SystemSSHClient.commandResult(exitCode: 0, stdout: output, stderr: errors)
        let stdout = Pipe()
        let stderr = Pipe()

        try SSH.writeCommandResult(result, stdout: stdout.fileHandleForWriting, stderr: stderr.fileHandleForWriting)
        try stdout.fileHandleForWriting.close()
        try stderr.fileHandleForWriting.close()

        #expect(stdout.fileHandleForReading.readDataToEndOfFile() == output)
        #expect(stderr.fileHandleForReading.readDataToEndOfFile() == errors)
    }
}
