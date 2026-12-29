/**
 * Post-processing of the UniFFI Kotlin binding (ai/cua/sdk/cua_sdk.kt).
 *
 * UniFFI makes every record a `data class`, whose built-in `toString()`
 * prints every field: logging the options of a create call would log its
 * token. The records below get a `toString()` of the same shape that masks
 * the fields that hold a secret. The fields themselves keep their values.
 *
 * The same records and fields as the Python binding's
 * (python/src/cua/_redact.py), which scripts/tests/test_uniffi_kotlin_postprocess.py
 * checks. A record or field that is gone fails generation.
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

const FIELD = /^ *va[lr] `(\w+)`: ([^=\n]+?)(?: = .*?)?,?$/gm

// What the template shows of a secret field: whether it is set, and a
// map's keys, never a value.
function masked(name, type) {
  const optional = type.endsWith("?")
  const dot = optional ? "?." : "."
  const plain = optional ? type.slice(0, -1) : type
  if (plain === "kotlin.String") return optional ? `\`${name}\`?.let { "***" }` : `"***"`
  if (plain.startsWith("Map<")) return `\`${name}\`${dot}mapValues { "***" }`
  if (plain.startsWith("List<")) return `\`${name}\`${dot}map { "***" }`
  throw new Error(`no mask for the Kotlin type ${type} of ${name}`)
}

function redact(source, name, secrets) {
  const [outer, variant] = name.split(".")
  let from = 0
  let to = source.length
  if (variant) {
    from = source.indexOf(`\nsealed class ${outer} {\n`)
    to = source.indexOf("\n}\n", from)
    if (from < 0 || to < 0) throw new Error(`the generated Kotlin binding has no sealed class ${outer}`)
  }
  const pattern = variant
    ? new RegExp(`\\n    data class ${variant}\\(\\n([\\s\\S]*?)\\) : ${outer}\\(\\)\\n\\n    \\{\\n`)
    : new RegExp(`\\ndata class ${outer} \\(\\n([\\s\\S]*?)\\n\\)[^\\n{]*\\{\\n`)
  const match = pattern.exec(source.slice(from, to))
  if (!match) throw new Error(`the generated Kotlin binding has no data class ${name}`)
  const fields = [...match[1].matchAll(FIELD)].map(([, field, type]) => ({ field, type }))
  for (const secret of secrets) {
    if (!fields.some(({ field }) => field === secret)) throw new Error(`Kotlin ${name} has no field ${secret}`)
  }
  const indent = variant ? "        " : "    "
  const parts = fields.map(({ field, type }, index) => {
    const shown = secrets.includes(field) ? masked(field, type) : `\`${field}\``
    const end = index === fields.length - 1 ? ")" : ", "
    return `${indent}    "${field}=\${${shown}}${end}"`
  })
  const method = [
    `${indent}// Masks secrets (cua post-process, libs/cua/scripts/uniffi-kotlin-postprocess.mjs).`,
    `${indent}override fun toString(): kotlin.String =`,
    [`${indent}    "${variant ?? outer}("`, ...parts].join(" +\n"),
    "",
  ].join("\n")
  const at = from + match.index + match[0].length
  return source.slice(0, at) + method + source.slice(at)
}

export function postprocessKotlin(source) {
  return Object.entries(SECRET_FIELDS).reduce(
    (output, [name, secrets]) => redact(output, name, secrets),
    source,
  )
}
