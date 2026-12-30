import Foundation
import Testing

@testable import lume

@Suite("System SSH output capture")
struct SystemSSHOutputTests {
  private func command(_ script: String, arguments: [String] = []) -> Process {
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/bin/sh")
    process.arguments = arguments.isEmpty ? ["-c", script] : ["-c", script, "sh"] + arguments
    return process
  }

  private func makeMarkerPath() throws -> (directory: URL, path: String) {
    let directory = FileManager.default.temporaryDirectory
      .appendingPathComponent("cua-ssh-test-\(UUID().uuidString)", isDirectory: true)
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    return (directory, directory.appendingPathComponent("ready").path)
  }

  private func waitForMarker(
    at path: String,
    whileRunning process: Process,
    timeout: TimeInterval = 10
  ) {
    let deadline = Date().addingTimeInterval(timeout)
    while !FileManager.default.fileExists(atPath: path)
      && process.isRunning
      && Date() < deadline
    {
      Thread.sleep(forTimeInterval: 0.01)
    }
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

  @Test("A byte that is not UTF-8 does not cost the rest of the output")
  func invalidUTF8() throws {
    let process = command("printf 'before\\377after'; printf 'bad\\377error' >&2; exit 3")
    let result = try SystemSSHClient.runCommand(process, timeout: 5)
    #expect(result.exitCode == 3)
    #expect(result.output == "before\u{FFFD}afterbad\u{FFFD}error")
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

  /// `SSHError.timeout`, not a result that looks like the command's own.
  private func expectTimeout(_ body: () throws -> SSHResult) {
    do {
      let result = try body()
      Issue.record("Expected SSHError.timeout, got exit code \(result.exitCode)")
    } catch SSHError.timeout {
    } catch {
      Issue.record("Expected SSHError.timeout, got \(error)")
    }
  }

  @Test("Timeout stops a running command and is reported as a timeout")
  func timeout() throws {
    let marker = try makeMarkerPath()
    defer { try? FileManager.default.removeItem(at: marker.directory) }

    let process = command("printf before; : > \"$1\"; exec sleep 30", arguments: [marker.path])
    expectTimeout {
      try SystemSSHClient.runCommand(process, timeout: 0.2) {
        waitForMarker(at: marker.path, whileRunning: process)
      }
    }
    #expect(FileManager.default.fileExists(atPath: marker.path))
    #expect(!process.isRunning)
  }

  @Test("Concurrent interleaved stdout and stderr both drain past pipe capacity")
  func interleavedStreams() throws {
    let chunkSize = 4096
    let iterations = 32
    let expectedCount = chunkSize * iterations
    let process = command(
      """
      chunk_out=$(head -c \(chunkSize) /dev/zero | tr '\\000' a)
      chunk_err=$(head -c \(chunkSize) /dev/zero | tr '\\000' b)
      i=0
      while [ "$i" -lt \(iterations) ]; do
        printf '%s' "$chunk_out"
        printf '%s' "$chunk_err" >&2
        i=$((i + 1))
      done
      exit 3
      """)
    let result = try SystemSSHClient.runCommand(process, timeout: 10)
    #expect(result.exitCode == 3)
    #expect(result.output.utf8.count == expectedCount * 2)
    let hasExpectedBytes =
      result.output
      == String(repeating: "a", count: expectedCount) + String(repeating: "b", count: expectedCount)
    #expect(hasExpectedBytes)
  }

  @Test("Early stdout close still drains large stderr output")
  func earlyStdoutCloseDrainsStderr() throws {
    let byteCount = 131_072
    let process = command(
      """
      printf 'head'
      exec >&-
      head -c \(byteCount) /dev/zero | tr '\\000' e >&2
      exit 5
      """)
    let result = try SystemSSHClient.runCommand(process, timeout: 10)
    #expect(result.exitCode == 5)
    #expect(result.output.utf8.count == 4 + byteCount)
    let hasExpectedBytes = result.output == "head" + String(repeating: "e", count: byteCount)
    #expect(hasExpectedBytes)
  }

  @Test("SIGTERM-ignoring command escalates to SIGKILL on timeout")
  func sigtermIgnoredEscalatesToSigkill() throws {
    let marker = try makeMarkerPath()
    defer { try? FileManager.default.removeItem(at: marker.directory) }

    let process = command(
      "trap '' TERM; printf stubborn; : > \"$1\"; exec sleep 30",
      arguments: [marker.path]
    )
    var armedAt = Date()
    expectTimeout {
      try SystemSSHClient.runCommand(process, timeout: 0.2, killGracePeriod: 0.2) {
        waitForMarker(at: marker.path, whileRunning: process)
        armedAt = Date()
      }
    }
    let elapsed = Date().timeIntervalSince(armedAt)
    #expect(FileManager.default.fileExists(atPath: marker.path))
    #expect(!process.isRunning)
    #expect(process.terminationReason == .uncaughtSignal)
    #expect(elapsed < 10)
  }

  @Test("Timeout returns even when a grandchild keeps pipe descriptors open")
  func timeoutWithGrandchildHoldingPipe() throws {
    let marker = try makeMarkerPath()
    defer { try? FileManager.default.removeItem(at: marker.directory) }

    let process = command(
      "printf before; (trap '' TERM HUP; : > \"$1\"; exec sleep 8) & exec sleep 30",
      arguments: [marker.path]
    )
    var armedAt = Date()
    expectTimeout {
      try SystemSSHClient.runCommand(process, timeout: 0.2) {
        waitForMarker(at: marker.path, whileRunning: process)
        armedAt = Date()
      }
    }
    let elapsed = Date().timeIntervalSince(armedAt)
    #expect(FileManager.default.fileExists(atPath: marker.path))
    #expect(!process.isRunning)
    #expect(elapsed < 4)
  }

  @Test("A command's own output survives a grandchild that keeps the pipe open")
  func grandchildOutlivesCommand() throws {
    let process = command("printf before; sleep 4 & exit 6")
    let startedAt = Date()
    let result = try SystemSSHClient.runCommand(
      process, timeout: 0.5, outputDrainGracePeriod: 0.2)
    #expect(result.exitCode == 6)
    #expect(result.output == "before")
    #expect(Date().timeIntervalSince(startedAt) < 3)
  }

  @Test("Endless output stops the command at the limit", arguments: ["", " >&2"], [0.0, 30.0])
  func outputLimit(destination: String, timeout: TimeInterval) throws {
    let process = command("exec yes\(destination)")
    let startedAt = Date()
    do {
      _ = try SystemSSHClient.runCommand(process, timeout: timeout, maxOutputBytes: 1 << 20)
      Issue.record("Expected the output limit to fail the command")
    } catch SSHError.commandFailed(let exitCode, let message) {
      #expect(exitCode == -1)
      #expect(message.contains("exceeded 1048576 bytes"))
    }
    #expect(!process.isRunning)
    #expect(Date().timeIntervalSince(startedAt) < 15)
  }

  @Test("The limit counts stdout and stderr together and allows exactly that much")
  func outputLimitIsShared() throws {
    let script = "head -c 1000 /dev/zero | tr '\\000' x; head -c 1000 /dev/zero | tr '\\000' y >&2"
    let result = try SystemSSHClient.runCommand(command(script), timeout: 10, maxOutputBytes: 2000)
    #expect(result.output.utf8.count == 2000)
    #expect(throws: SSHError.self) {
      try SystemSSHClient.runCommand(command(script), timeout: 10, maxOutputBytes: 1999)
    }
  }

  @Test(
    "Zero, negative, and non-finite timeouts complete cleanly",
    arguments: [0.0, -1.0, Double.infinity, -Double.infinity, Double.nan]
  )
  func nonFiniteAndDisabledTimeouts(timeout: TimeInterval) throws {
    let process = command("printf ok; exit 0")
    let watchdog = DispatchWorkItem {
      if process.isRunning { process.terminate() }
    }
    DispatchQueue.global().asyncAfter(deadline: .now() + 5, execute: watchdog)
    defer { watchdog.cancel() }

    let result = try SystemSSHClient.runCommand(process, timeout: timeout)
    #expect(result.exitCode == 0)
    #expect(result.output == "ok")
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
