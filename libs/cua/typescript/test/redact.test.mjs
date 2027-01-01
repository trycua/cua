// What the SDK's records show when they are logged.
import assert from "node:assert/strict"
import { test } from "node:test"
import { format, inspect } from "node:util"

import * as cua from "../dist/index.js"
import { SandboxCreateOptions, registrySecret } from "../dist/index.js"
import native from "../dist/native/cua_sdk.js"
import { SECRET_FIELDS } from "../../scripts/uniffi-secret-fields.mjs"

test("a registry password is not shown by a log line or JSON", () => {
  const secret = registrySecret.basic("bot", "hunter2", "ghcr.io")
  const options = SandboxCreateOptions.create({ registrySecret: secret })
  const shown = inspect(options, { depth: 9 }) + inspect(secret) + JSON.stringify(secret) + String(secret)
  assert.doesNotMatch(shown, /hunter2/)
  assert.match(shown, /ghcr\.io/)
  assert.equal(secret.inner.password, "hunter2")
})

const SECRET = "S3CR-ET00"
const HEADERS = {
  HttpResponse: cua.HttpHeader,
  McpConfig: cua.HttpHeader,
  ServiceEndpoint: cua.HttpHeader,
  SpacesdHttpRequest: cua.SpacesdHttpHeader,
  SpacesdHttpResponse: cua.SpacesdHttpHeader,
}

/** A value for the secret `field` of the record `name`. */
function secretOf(name, field) {
  if (field === "headers" && HEADERS[name]) return [{ name: "authorization", value: SECRET }]
  return ["env", "vars", "buildArgs", "headers"].includes(field) ? new Map([["API_KEY", SECRET]]) : SECRET
}

/** However a program prints it: alone, or inside another value. */
const printed = (value) =>
  [value, [value], { value }, new Map([["value", value]])]
    .map((v) => inspect(v, { depth: 9, showHidden: true }) + format("%o %O", v, v) + String(v))
    .join("\n")

for (const [name, fields] of Object.entries(SECRET_FIELDS)) {
  test(`${name} is printed without its secrets`, () => {
    const [outer, variant] = name.split(".")
    const secrets = Object.fromEntries(fields.map((field) => [field, secretOf(name, field)]))
    const made = variant ? new cua[outer][variant](secrets) : cua[outer].create(secrets)
    const held = variant ? made.inner : made
    const shown = printed(made)
    assert.ok(!shown.includes(SECRET), shown)
    assert.match(shown, /\*\*\*/)
    for (const field of fields) assert.ok(shown.includes(field), `${field} is still listed`)
    for (const field of fields) assert.deepEqual(held[field], secrets[field], "the value itself is kept")
    assert.ok(Object.isFrozen(held))
  })
}

test("a record the SDK returns is printed without its secrets", () => {
  const link = { url: `https://v.example/?t=${SECRET}`, expiresAtUnix: 1n }
  const code = { id: "pc_1", code: SECRET, url: SECRET, installSh: SECRET, state: "active", createdAt: 1n, expiresAt: 2n }
  const command = cua.SpacesdCommand.create({ program: "make", args: [], env: new Map([["API_KEY", SECRET]]), stdin: false })
  for (const [name, value] of Object.entries({ ViewerLink: link, PairingCode: code, SpacesdCommand: command })) {
    const converter = native.converters[`FfiConverterType${name}`]
    const read = converter.lift(converter.lower(value, (size) => new Uint8Array(size)))
    assert.ok(!printed(read).includes(SECRET), name)
    // Nothing but printing sees the mask.
    for (const [field, kept] of Object.entries(value)) assert.deepEqual(read[field], kept)
    assert.ok(!Object.getOwnPropertySymbols({ ...read }).length)
  }
  const pairing = native.converters.FfiConverterTypePairingCode
  const shown = inspect(pairing.lift(pairing.lower(code, (size) => new Uint8Array(size))))
  assert.match(shown, /pc_1/)
  assert.match(shown, /installPowershell: undefined/, "an unset secret reads as unset")
})

test("a record still goes out as JSON, and equals a plain object", () => {
  const link = cua.ViewerLink.create({ url: `https://v.example/?t=${SECRET}`, expiresAtUnix: undefined })
  assert.deepEqual(JSON.parse(JSON.stringify(link)), { url: `https://v.example/?t=${SECRET}` })
  assert.deepEqual(link, { url: `https://v.example/?t=${SECRET}`, expiresAtUnix: undefined })
})

test("a secret inside a nested record is hidden, and a map keeps its keys", () => {
  const options = SandboxCreateOptions.create({
    image: "python:3.12-slim",
    env: new Map([["API_KEY", SECRET]]),
    sidecars: [cua.sidecar("db", { env: { DB_PASSWORD: SECRET } })],
    registrySecret: registrySecret.basic("bot", SECRET),
  })
  const shown = inspect(options, { depth: 9 })
  assert.ok(!shown.includes(SECRET), shown)
  assert.match(shown, /'API_KEY' => '\*\*\*'/)
  assert.match(shown, /'DB_PASSWORD' => '\*\*\*'/)
  assert.match(shown, /python:3\.12-slim/)
  assert.match(shown, /token: undefined/)
})
