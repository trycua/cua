import Foundation
import Testing

@testable import lume

@Suite("System SSH output capture")
struct SystemSSHOutputTests {
  private func command(_ script: String) -> Process {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/bin/sh")
    process.arguments = ["-c", script]
    return process
  }

  @Test("Output is not bounded by pipe capacity", arguments: [4096, 65536, 65537, 262144])
  func largeOutput(byteCount: Int) throws {
    for destination in ["", " >&2"] {
      let process = command("head -c \(byteCount) /dev/zero | tr '\\000' x\(destination); exit 7")
      let result = try SystemSSHClient.runCommand(process, timeout: 5)
      #expect(result.exitCode == 7)
      #expect(result.output.utf8.count == byteCount)
      let hasExpectedBytes = result.output == String(repeating: "x", count: byteCount)
      #expect(hasExpectedBytes)
    }
  }

  @Test("Both pipes are drained and stdout precedes filtered stderr")
  func bothStreams() throws {
    let process = command(
      """
      head -c 262144 /dev/zero | tr '\\000' x
      head -c 262144 /dev/zero | tr '\\000' y >&2
      exit 9
      """)
    let result = try SystemSSHClient.runCommand(process, timeout: 5)
    #expect(result.exitCode == 9)
    #expect(result.output.utf8.count == 524288)
    let hasExpectedBytes =
      result.output == String(repeating: "x", count: 262144) + String(repeating: "y", count: 262144)
    #expect(hasExpectedBytes)
  }

  @Test("Large output also completes with command timeouts disabled")
  func unlimitedTimeout() throws {
    let process = command(
      "head -c 262144 /dev/zero | tr '\\000' x; head -c 262144 /dev/zero | tr '\\000' y >&2; exit 7"
    )
    // Bound a regression without changing the timeout=0 path under test.
    let watchdog = DispatchWorkItem {
      if process.isRunning { process.terminate() }
    }
    DispatchQueue.global().asyncAfter(deadline: .now() + 5, execute: watchdog)
    defer { watchdog.cancel() }
    let result = try SystemSSHClient.runCommand(process, timeout: 0)
    #expect(result.exitCode == 7)
    #expect(result.output.utf8.count == 524288)
    let hasExpectedBytes =
      result.output == String(repeating: "x", count: 262144) + String(repeating: "y", count: 262144)
    #expect(hasExpectedBytes)
  }

  @Test("Timeout still stops a running command and preserves captured output")
  func timeout() throws {
    let process = command("printf before; exec sleep 30")
    let result = try SystemSSHClient.runCommand(process, timeout: 0.2)
    #expect(result.exitCode != 0)
    #expect(result.output == "before")
    #expect(!process.isRunning)
  }

  @Test("Only stderr warnings and blank lines are filtered")
  func filtering() throws {
    let process = command(
      """
      printf 'out\\n\\n'
      printf 'Warning: Permanently added fixture\\nknown_hosts notice\\n\\nreal error\\n' >&2
      exit 4
      """)
    let result = try SystemSSHClient.runCommand(process, timeout: 5)
    #expect(result.exitCode == 4)
    #expect(result.output == "out\n\nreal error")
  }

  @Test("Launch errors propagate without starting readers")
  func launchFailure() {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/nonexistent/cua-8809-command")
    #expect(throws: (any Error).self) {
      try SystemSSHClient.runCommand(process, timeout: 5)
    }
  }
}
