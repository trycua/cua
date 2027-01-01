/**
 * The fields of the SDK's records that hold a secret, for the generated
 * Kotlin and TypeScript bindings (uniffi-*-postprocess.mjs).
 *
 * The same records and fields as the Python binding's
 * (python/src/cua/_redact.py), which scripts/tests/ checks.
 */

// Class -> the fields that hold a secret, or a collection whose values may.
export const SECRET_FIELDS = {
  "AgentMcpServer": ["env"],
  "AgentRunMcpServer": ["headers", "env"],
  "AgentRunOptions": ["env"],
  "BuildImageConfig": ["env"],
  "BuildOptions": ["buildArgs"],
  "BuildStep.Env": ["vars"],
  "CloudTarget": ["token"],
  "Container": ["env"],
  "DeviceEnrollment": ["code"],
  "DriveStorageUpdate": ["secretAccessKey"],
  "HttpHeader": ["value"],
  "HttpResponse": ["headers"],
  "ImageBuild": ["env"],
  "McpConfig": ["headers"],
  "MediaBridge": ["wsUrl", "ticket", "openMediaResponseJson"],
  "PairingCode": ["code", "url", "installSh", "installPowershell"],
  "PersistentAgentOptions": ["env"],
  "PoolCreateOptions": ["env"],
  "PublicUrl": ["url"],
  "RegistrySecret.Basic": ["password"],
  "SandboxCreateOptions": ["token", "env"],
  "ServiceEndpoint": ["headers"],
  "Share": ["url"],
  "SpaceAgentOptions": ["env"],
  "SpaceCreateOptions": ["env"],
  "SpaceServiceDef": ["env"],
  "SpaceStreamTicket": ["wsUrl", "ticket"],
  "SpacesdCommand": ["env"],
  "SpacesdHttpHeader": ["value"],
  "SpacesdHttpRequest": ["headers"],
  "SpacesdHttpResponse": ["headers"],
  "ViewerLink": ["url"],
}
