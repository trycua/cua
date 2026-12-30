import ArgumentParser
import Foundation

struct Pull: AsyncParsableCommand {
    static let configuration = CommandConfiguration(
        abstract: "Pull a prebuilt or custom macOS image from an OCI-compatible registry"
    )

    @Argument(help: "Image to pull (format: name:tag)")
    var image: String

    @Argument(
        help: "Name for the VM (defaults to image name without tag)", transform: { Optional($0) })
    var name: String?

    @Option(help: "Container registry to pull from. Defaults to ghcr.io")
    var registry: String = "ghcr.io"

    @Option(help: "Organization to pull from. Defaults to trycua")
    var organization: String = "trycua"

    @Option(name: .customLong("storage"), help: "VM storage location to use or direct path to VM location")
    var storage: String?

    @Option(name: .long, help: "Registry username for authentication")
    var username: String?

    @Option(
        name: .long,
        help: "Registry password for authentication. Deprecated: other local users can read it; use --password-stdin")
    var password: String?

    @Flag(
        name: .customLong("password-stdin"),
        help: "Read the registry password as one line from standard input; prompts without echo on a terminal. Requires --username")
    var passwordStdin: Bool = false

    @Flag(name: .long, help: "Force re-download even if image exists")
    var force: Bool = false

    @Flag(name: .long, help: "Enable verbose logging")
    var verbose: Bool = false

    init() {}

    func validate() throws {
        try PasswordInput.validate(password: password, passwordStdin: passwordStdin)
        // Without a username the registry client would ignore the password.
        if passwordStdin && (username ?? "").isEmpty {
            throw ValidationError("--password-stdin requires --username.")
        }
    }

    @MainActor
    func run() async throws {
        if verbose { Logger.setVerbose() }
        let password = try PasswordInput.resolve(password: password, passwordStdin: passwordStdin)

        // Telemetry: the catalog id or `custom`, never the reference.
        TelemetryClient.shared.record(event: TelemetryEvent.pull, properties: [
            "image": TelemetryClient.imageId(
                image, registry: registry, organization: organization)
        ])

        let controller = LumeController()
        try await controller.pullImage(
            image: image,
            name: name,
            registry: registry,
            organization: organization,
            storage: storage,
            username: username,
            password: password,
            force: force
        )
    }
}
