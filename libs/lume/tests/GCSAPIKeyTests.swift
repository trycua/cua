import ArgumentParser
import Foundation
import Testing

@testable import lume

/// The `ValidationError` that `body` throws, or nil if it throws none.
private func thrown(_ body: () throws -> Void) -> ValidationError? {
    do {
        try body()
        return nil
    } catch {
        return error as? ValidationError
    }
}

struct GCSAPIKeyTests {
    private static let secret = "zq7XK9vWJ4"

    private struct UnexpectedPrompt: Error {}

    private func resolve(
        argument: String? = nil,
        stdin: String? = nil,
        saved: String = "",
        environment: [String: String] = [:],
        isTerminal: Bool = false,
        prompt: () throws -> String = { throw UnexpectedPrompt() }
    ) throws -> String {
        let pipe = Pipe()
        try pipe.fileHandleForWriting.write(contentsOf: Data((stdin ?? "").utf8))
        try pipe.fileHandleForWriting.close()
        return try GCSAPIKey.resolve(
            argument: argument,
            fromStandardInput: stdin != nil,
            saved: saved,
            environment: environment,
            standardInput: pipe.fileHandleForReading,
            isTerminal: isTerminal,
            prompt: prompt
        )
    }

    @Test func statusNeverContainsTheKey() {
        #expect(GCSAPIKey.status("") == "not configured")
        for length in 1...Self.secret.count {
            #expect(GCSAPIKey.status(String(Self.secret.prefix(length))) == "configured")
        }
    }

    @Test func standardInputIsReadWithoutItsNewline() throws {
        #expect(try resolve(stdin: "\(Self.secret)\n", saved: "old") == Self.secret)
        #expect(try resolve(stdin: "\(Self.secret)\r\n") == Self.secret)
        #expect(try resolve(stdin: Self.secret) == Self.secret)
    }

    @Test func standardInputInATerminalPrompts() throws {
        #expect(
            try resolve(stdin: "", saved: "old", isTerminal: true, prompt: { Self.secret })
                == Self.secret)
    }

    @Test func environmentReplacesTheSavedKey() throws {
        let environment = [GCSAPIKey.environmentVariable: Self.secret]
        #expect(try resolve(saved: "old", environment: environment) == Self.secret)
        #expect(try resolve(argument: "arg", environment: environment) == "arg")
        #expect(try resolve(stdin: "piped", environment: environment) == "piped")
    }

    @Test func savedKeyIsKeptWithoutPrompting() throws {
        #expect(try resolve(saved: Self.secret, isTerminal: true) == Self.secret)
        #expect(
            try resolve(saved: Self.secret, environment: [GCSAPIKey.environmentVariable: ""])
                == Self.secret)
    }

    @Test func missingKeyPromptsOnlyInATerminal() throws {
        #expect(try resolve(isTerminal: true, prompt: { Self.secret }) == Self.secret)
        #expect(throws: ValidationError.self) { try resolve() }
    }

    @Test func emptyKeysAreRejected() {
        #expect(throws: ValidationError.self) { try resolve(stdin: "\n", saved: "old") }
        #expect(throws: ValidationError.self) { try resolve(argument: "") }
    }

    @Test func rejectedKeyIsNotQuotedInTheError() {
        let error = thrown {
            _ = try resolve(stdin: "\(Self.secret)\nsecond")
        }
        #expect(error?.message.contains(Self.secret.prefix(3)) == false)
    }

    @Test func argumentIsStillAcceptedButNotWithStandardInput() throws {
        let command = try Lume.parseAsRoot([
            "config", "registry", "gcs", "--api-url", "https://example.com", "--api-key", Self.secret,
        ])
        #expect((command as? Config.Registry.GCS)?.apiKey == Self.secret)
        #expect(throws: (any Error).self) {
            try Lume.parseAsRoot([
                "config", "registry", "gcs", "--api-key", Self.secret, "--api-key-stdin",
            ])
        }
    }

    @Test func helpExplainsTheSafeInputs() {
        let help = Config.Registry.GCS.helpMessage()
        #expect(help.contains("--api-key-stdin"))
        #expect(help.contains(GCSAPIKey.environmentVariable))
        #expect(help.contains("deprecated"))
    }
}
