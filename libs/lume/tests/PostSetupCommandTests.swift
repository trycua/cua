import Foundation
import NIOConcurrencyHelpers
import Testing

@testable import lume

@Suite("Post-setup commands")
struct PostSetupCommandTests {
  private static let secret = "tok-secret"
  private static let commands = [
    "echo first", "export TOKEN=\(secret); sudo configure", "echo third",
  ]

  /// Runs `commands`, answering the second one with `second`. Returns the
  /// error, everything logged, and how many commands ran.
  private func run(second: @escaping @Sendable () throws -> SSHResult) async -> (
    error: Error?, log: String, count: Int
  ) {
    let log = NIOLockedValueBox("")
    let count = NIOLockedValueBox(0)
    let answer: @Sendable () throws -> SSHResult = {
      let number = count.withLockedValue {
        $0 += 1
        return $0
      }
      return number == 2 ? try second() : SSHResult(exitCode: 0, output: Self.secret)
    }
    let runner = HealthCheckRunner(
      sshExecutor: FallbackSSHExecutor(
        executeNIO: { _, _, _, _, _, _, _ in try answer() },
        executeSystem: { _, _, _, _, _, _, _ in try answer() }),
      commandDelayNanoseconds: 0,
      logCommand: { message, metadata in log.withLockedValue { $0 += "\(message) \(metadata)\n" } })

    var thrown: Error?
    do {
      try await runner.runPostSshCommands(
        commands: Self.commands, vmIP: "192.168.64.9", user: "lume", password: "pw-secret")
    } catch {
      thrown = error
    }
    return (thrown, log.withLockedValue { $0 }, count.withLockedValue { $0 })
  }

  private func expectNoSecrets(_ text: String) {
    for part in ["secret", "TOKEN", "configure", "echo"] {
      #expect(!text.contains(part), "found \(part) in: \(text)")
    }
  }

  @Test("a non-zero exit fails setup at that command, naming only its position and status")
  func nonZeroExit() async {
    let result = await run { SSHResult(exitCode: 3, output: "bad \(Self.secret)") }
    #expect(
      result.error as? PostSetupCommandError
        == PostSetupCommandError(index: 2, count: 3, reason: "exit code 3"))
    #expect(result.count == 2)
    #expect(result.log.contains("2/3"))
    #expect(result.log.contains("\"exitCode\": \"3\""))
    expectNoSecrets(result.log + (result.error?.localizedDescription ?? ""))
  }

  @Test("an SSH error fails setup without repeating its message")
  func sshError() async {
    let result = await run {
      throw SSHError.commandFailed(exitCode: 7, message: "export TOKEN=\(Self.secret)")
    }
    #expect(
      result.error as? PostSetupCommandError
        == PostSetupCommandError(index: 2, count: 3, reason: "exit code 7"))
    expectNoSecrets(result.log + (result.error?.localizedDescription ?? ""))
  }

  @Test("cancellation stays a cancellation")
  func cancellation() async {
    let result = await run { throw CancellationError() }
    #expect(result.error is CancellationError)
  }

  @Test("successful commands all run, and their text and output are not logged")
  func success() async {
    let result = await run { SSHResult(exitCode: 0, output: Self.secret) }
    #expect(result.error == nil)
    #expect(result.count == 3)
    expectNoSecrets(result.log)
  }
}
