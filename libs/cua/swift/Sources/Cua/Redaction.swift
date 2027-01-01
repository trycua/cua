// Keeps secrets out of printed SDK values.
//
// Swift prints every stored property of a struct, so logging the options of a
// create call would log its token. These types print the same fields with the
// secret ones masked, also inside another value. The properties themselves
// keep their values, and `dump` still shows them. The Python package masks the
// same fields (python/src/cua/_redact.py).
import CuaSDK

private func masked(_ value: Any) -> String {
    let mirror = Mirror(reflecting: value)
    switch mirror.displayStyle {
    case .optional:
        return mirror.children.first.map { masked($0.value) } ?? "nil"
    case .dictionary:
        guard let map = value as? [String: String], !map.isEmpty else { return "[:]" }
        return "[" + map.keys.sorted().map { "\(String(reflecting: $0)): ***" }.joined(separator: ", ") + "]"
    default:
        return (value as? String)?.isEmpty == true ? "\"\"" : "***"
    }
}

private func fields(_ mirror: Mirror, hiding secrets: Set<String>) -> String {
    mirror.children.map { child in
        let label = child.label ?? "_"
        return "\(label): \(secrets.contains(label) ? masked(child.value) : String(reflecting: child.value))"
    }.joined(separator: ", ")
}

/// `value` as Swift prints it, with the properties (or associated values)
/// named in `secrets` masked. The Spaces app binding (libs/spaces-app-swift)
/// prints its own values with it.
@_spi(Redaction) public func redacted(_ value: Any, _ secrets: Set<String>) -> String {
    let mirror = Mirror(reflecting: value)
    let type = String(describing: mirror.subjectType)
    guard mirror.displayStyle == .enum else { return "\(type)(\(fields(mirror, hiding: secrets)))" }
    // An enum case is one child, labelled with the case and holding its associated values.
    guard let child = mirror.children.first, let name = child.label else { return type }
    return "\(type).\(name)(\(fields(Mirror(reflecting: child.value), hiding: secrets)))"
}

extension AgentMcpServer: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["env"]) }
    public var debugDescription: String { description }
}

extension AgentRunMcpServer: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["headers", "env"]) }
    public var debugDescription: String { description }
}

extension AgentRunOptions: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["env"]) }
    public var debugDescription: String { description }
}

extension BuildImageConfig: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["env"]) }
    public var debugDescription: String { description }
}

extension BuildOptions: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["buildArgs"]) }
    public var debugDescription: String { description }
}

extension BuildStep: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["vars"]) }
    public var debugDescription: String { description }
}

extension CloudTarget: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["token"]) }
    public var debugDescription: String { description }
}

extension Container: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["env"]) }
    public var debugDescription: String { description }
}

extension DeviceEnrollment: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["code"]) }
    public var debugDescription: String { description }
}

extension DriveStorageUpdate: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["secretAccessKey"]) }
    public var debugDescription: String { description }
}

extension HttpHeader: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["value"]) }
    public var debugDescription: String { description }
}

extension ImageBuild: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["env"]) }
    public var debugDescription: String { description }
}

extension MediaBridge: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["wsUrl", "ticket", "openMediaResponseJson"]) }
    public var debugDescription: String { description }
}

extension PairingCode: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["code", "url", "installSh", "installPowershell"]) }
    public var debugDescription: String { description }
}

extension PersistentAgentOptions: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["env"]) }
    public var debugDescription: String { description }
}

extension PoolCreateOptions: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["env"]) }
    public var debugDescription: String { description }
}

extension PublicUrl: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["url"]) }
    public var debugDescription: String { description }
}

extension RegistrySecret: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["password"]) }
    public var debugDescription: String { description }
}

extension SandboxCreateOptions: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["token", "env"]) }
    public var debugDescription: String { description }
}

extension Share: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["url"]) }
    public var debugDescription: String { description }
}

extension SpaceAgentOptions: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["env"]) }
    public var debugDescription: String { description }
}

extension SpaceCreateOptions: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["env"]) }
    public var debugDescription: String { description }
}

extension SpaceServiceDef: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["env"]) }
    public var debugDescription: String { description }
}

extension SpaceStreamTicket: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["wsUrl", "ticket"]) }
    public var debugDescription: String { description }
}

extension SpacesdCommand: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["env"]) }
    public var debugDescription: String { description }
}

extension SpacesdHttpHeader: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["value"]) }
    public var debugDescription: String { description }
}

extension ViewerLink: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["url"]) }
    public var debugDescription: String { description }
}
