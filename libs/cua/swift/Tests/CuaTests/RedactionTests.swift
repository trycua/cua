// Printing an SDK value must not print the secrets in it.
import Testing

@testable import Cua

@Suite struct RedactionTests {
    private func printed(_ value: Any) -> [String] {
        [String(describing: value), String(reflecting: value), "\(value)", "\([value])", "\(["k": value])"]
    }

    @Test func secretsAreMaskedHoweverAValueIsPrinted() {
        let secret = "s3cret"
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
