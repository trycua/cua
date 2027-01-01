// Printing an SDK value must not print the secrets in it.
import Testing

@testable import Cua

@Suite struct RedactionTests {
    private func printed(_ value: Any) -> [String] {
        [String(describing: value), String(reflecting: value), "\(value)", "\([value])", "\(["k": value])"]
    }

    @Test func secretsAreMaskedHoweverAValueIsPrinted() {
        let secret = "s3cret"
        let pairing = PairingCode(
            id: "pc_1", code: secret, url: "https://cua.example/\(secret)", installSh: "sh \(secret)",
            installPowershell: "iex \(secret)", state: "active", team: nil, createdAt: 1, expiresAt: 2, usedAt: nil, machine: nil)
        let device = RelayDevice(
            id: "dev_1", name: "mac", state: "pending", platform: "macos", createdAt: 1, enrolledUntil: nil, lastSeen: nil,
            current: true)
        let values: [Any] = [
            RegistrySecret.basic(username: "me", password: secret, registry: nil),
            BuildStep.env(vars: ["TOKEN": secret]),
            CloudTarget(provider: "modal", profile: nil, region: nil, zone: nil, project: nil, environment: nil, token: secret),
            DriveStorageUpdate(backend: "s3", s3: nil, accessKeyId: "id", secretAccessKey: secret, dryRun: false),
            HttpHeader(name: "Authorization", value: secret),
            McpConfig(url: "http://127.0.0.1", headers: [HttpHeader(name: "Authorization", value: secret)]),
            ServiceEndpoint(url: "http://127.0.0.1", headers: [HttpHeader(name: "Authorization", value: secret)]),
            SpacesdHttpHeader(name: "Authorization", value: secret),
            MediaBridge(wsUrl: "ws://127.0.0.1/?t=\(secret)", ticket: secret, openMediaResponseJson: "{\"t\":\"\(secret)\"}"),
            Container(image: "db", command: nil, env: ["TOKEN": secret], ports: [], name: nil),
            AgentMcpServer(name: "m", command: "c", args: [], env: ["TOKEN": secret]),
            pairing,
            DeviceEnrollment(device: device, enrolled: false, code: secret),
            PublicUrl(id: "1", url: "https://\(secret).example", expiresAtUnix: 1, service: "web", providerDetails: [:]),
            Share(
                id: "share-1", url: "https://cua.sh/s/\(secret)", name: "demo", access: .`public`, kind: "port",
                target: "port 3000", owner: "acct", createdAtUnix: 1, expiresAtUnix: 2, notices: [], tcpConnectWith: nil,
                tcpAddress: nil, route: nil, routeLine: nil, allow: [], waiting: nil, waitingText: nil),
            ViewerLink(url: "https://viewer.example/?t=\(secret)", expiresAtUnix: 1),
            BuildOptions(buildArgs: ["NPM_TOKEN": secret]),
        ]
        for value in values {
            for text in printed(value) {
                #expect(!text.contains(secret), "\(type(of: value))")
                #expect(text.contains("***"), "\(type(of: value))")
            }
        }
    }

    @Test func everythingElseIsStillPrinted() {
        var command = SpacesdCommand("make", ["-j", "test"])
        command.env = ["TOKEN": "s3cret"]
        #expect("\(command)".hasPrefix("SpacesdCommand(program: \"make\", args: [\"-j\", \"test\"], env: [\"TOKEN\": ***], cwd: nil"))
        #expect(command.env == ["TOKEN": "s3cret"])
        #expect("\(RegistrySecret.basic(username: "me", password: "s3cret", registry: nil))"
            == "RegistrySecret.basic(username: \"me\", password: ***, registry: nil)")
        #expect("\(BuildStep.env(vars: ["A": "b"]))" == "BuildStep.env(vars: [\"A\": ***])")
        #expect("\(BuildStep.runExec(argv: ["ls"]))" == "BuildStep.runExec(argv: [\"ls\"])")
        #expect("\(CloudTarget(provider: "aws", profile: nil, region: nil, zone: nil, project: nil, environment: nil, token: nil))".contains("token: nil"))
    }
}
