@preconcurrency import NIOCore
@preconcurrency import NIOConcurrencyHelpers
@preconcurrency import NIOEmbedded
@preconcurrency import NIOPosix
@preconcurrency import NIOSSH
import Testing

@testable import lume

private enum SSHClientFutureTestError: Error {
    case handlerLookupFailed
}

@Test("SSH client teardown is safe on a NIO event loop")
func clientTeardownIsSafeOnEventLoop() async throws {
    let client = NIOLockedValueBox<SSHClient?>(SSHClient(host: "127.0.0.1"))

    try await MultiThreadedEventLoopGroup.singleton.next().submit {
        client.withLockedValue { $0 = nil }
    }.get()

    #expect(client.withLockedValue { $0 == nil })
}

@Test("SSH child promise is not created when handler lookup fails")
func childPromiseIsCreatedAfterHandlerLookup() throws {
    let eventLoop = EmbeddedEventLoop()
    let handlerFuture = eventLoop.makeFailedFuture(
        SSHClientFutureTestError.handlerLookupFailed
    ) as EventLoopFuture<NIOSSHHandler>
    let initializerCalled = NIOLockedValueBox(false)

    let childFuture = SSHClient.makeChildChannelFuture(
        handlerFuture: handlerFuture,
        eventLoop: eventLoop
    ) { _, promise in
        initializerCalled.withLockedValue { $0 = true }
        promise.fail(SSHClientFutureTestError.handlerLookupFailed)
    }

    #expect(throws: SSHClientFutureTestError.self) {
        try childFuture.wait()
    }
    #expect(!initializerCalled.withLockedValue { $0 })
}

@Test("SSH command escaping preserves spaces, empty strings, and special characters")
func sshCommandEscaping() {
    // Basic tokens that require no escaping
    #expect(SSH.shellEscape("echo") == "echo")
    #expect(SSH.shellEscape("arg_123-45.txt") == "arg_123-45.txt")

    // Empty string
    #expect(SSH.shellEscape("") == "''")

    // Arguments with spaces
    #expect(SSH.shellEscape("two words") == "'two words'")

    // Arguments with single quotes
    #expect(SSH.shellEscape("don't") == "'don'\\''t'")
}

@Test("A single lume ssh command argument reaches the remote shell unchanged")
func sshSingleArgumentPassthrough() throws {
    #expect(SSH.formatRemoteCommand(["ls -la"]) == "ls -la")
    #expect(SSH.formatRemoteCommand(["cd /app && npm test"]) == "cd /app && npm test")

    // The shape cua-vmm's LumeSshExec sends: one argument holding
    // `/bin/sh -c '<wrapper>'`, already quoted for the remote shell.
    let wrapper = """
        e=$(mktemp -t cua-exec) || exit 125; ( /bin/sh -c 'echo hi'\\''s' ) 2>"$e"; rc=$?; \
        printf '\\036CUA-EXEC-1\\036%d\\036' "$rc"; base64 < "$e"; rm -f "$e"; exit "$rc"
        """
    let quoted = "'" + wrapper.replacingOccurrences(of: "'", with: "'\\''") + "'"
    let cuaVmmCommand = "/bin/sh -c \(quoted)"
    #expect(SSH.formatRemoteCommand([cuaVmmCommand]) == cuaVmmCommand)

    let parsed = try SSH.parse(["guest", "--timeout", "0", cuaVmmCommand])
    #expect(SSH.formatRemoteCommand(parsed.command) == cuaVmmCommand)
}

@Test("Several lume ssh command arguments keep their boundaries (#3879)")
func sshMultipleArgumentsKeepBoundaries() throws {
    let testArgs = try SSH.parse(["guest", "--", "/usr/bin/test", "two words", "=", "two words"])
    #expect(
        SSH.formatRemoteCommand(testArgs.command)
            == "/usr/bin/test 'two words' = 'two words'")

    let bashArgs = try SSH.parse([
        "guest", "--", "/bin/bash", "-c", "test \"$1\" = \"two words\"", "argv0", "two words",
    ])
    #expect(
        SSH.formatRemoteCommand(bashArgs.command)
            == "/bin/bash -c 'test \"$1\" = \"two words\"' argv0 'two words'")

    #expect(SSH.formatRemoteCommand(["printf", "%s|", "", "a'b", "$HOME"]) == "printf '%s|' '' 'a'\\''b' '$HOME'")
}

@Test("SSH selects only explicit guest mappings, not generic SSH defaults")
func sshGuestConfiguration() {
    let client = OpenSSH(name: "guest", address: "192.0.2.4")
    #expect(client.matches("user linux\nhostname guest.local\n"))
    #expect(client.matches("hostname 192.0.2.4\n"))
    #expect(client.matches("hostkeyalias guest\n"))
    #expect(!client.matches("hostname guest\nidentityfile ~/.ssh/id_ed25519\n"))
    #expect(!client.matches("hostname guest.local.example\nhostkeyalias guest2\n"))
    #expect(!client.matches("hostname 192.0.2.40\n"))
}

@Test("SSH key arguments retain the VM alias, address, host checks and command boundaries")
func sshKeyArguments() throws {
    let client = OpenSSH(name: "guest", address: "192.0.2.4")
    let parsed = try SSH.parse(["guest", "-u", "linux", "-i", "/dev/null", "--", "echo", "two words"])
    #expect(parsed.password == nil)
    let args = try client.arguments(
        user: parsed.user, identityFile: parsed.identityFile, command: parsed.command)
    #expect(args == [
        "-o", "HostName=192.0.2.4", "-o", "PreferredAuthentications=publickey",
        "-l", "linux", "-i", "/dev/null", "-o", "IdentitiesOnly=yes",
        "--", "guest", "echo 'two words'",
    ])
    let agent = try SSH.parse(["guest", "--ssh-agent"])
    #expect(agent.sshAgent)
    let interactive = try client.arguments(user: agent.user, identityFile: nil, command: [])
    #expect(interactive.suffix(2) == ["--", "guest"])
    #expect(!interactive.contains("-l"))
    #expect(!interactive.contains("-i"))
}

@Test("SSH rejects conflicting credentials, unreadable identities and unsafe aliases")
func sshKeyValidation() throws {
    #expect(throws: Error.self) { try SSH.parse(["guest", "-p", "test", "-i", "file"]) }
    #expect(throws: Error.self) { try SSH.parse(["guest", "--ssh-agent", "--password", "test"]) }
    #expect(throws: Error.self) { try SSH.parse(["guest", "--timeout", "-1"]) }
    let client = OpenSSH(name: "guest", address: "192.0.2.4")
    #expect(throws: Error.self) {
        try client.arguments(user: nil, identityFile: "/dev/null/missing", command: [])
    }
    for name in ["", "-V", "unexpected host", "host;echo", "a@b"] {
        #expect(!OpenSSH(name: name, address: "192.0.2.4").validAlias)
    }
}

@Test("SSH preserves password defaults and gives explicit credentials precedence")
func sshAuthenticationSelection() throws {
    let guest = try SSH.parse(["guest"])
    #expect(!guest.useOpenSSH(configured: false))
    #expect(guest.useOpenSSH(configured: true))
    let password = try SSH.parse(["guest", "-p", "test"])
    #expect(!password.useOpenSSH(configured: true))
    let key = try SSH.parse(["guest", "-i", "file"])
    #expect(key.useOpenSSH(configured: false))
    let agent = try SSH.parse(["guest", "--ssh-agent"])
    #expect(agent.useOpenSSH(configured: false))
}
