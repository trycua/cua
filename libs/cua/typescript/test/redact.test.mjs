// What the SDK's records show when they are logged.
import assert from "node:assert/strict"
import { test } from "node:test"
import { inspect } from "node:util"

import { SandboxCreateOptions, registrySecret } from "../dist/index.js"

test("a registry password is not shown by a log line or JSON", () => {
  const secret = registrySecret.basic("bot", "hunter2", "ghcr.io")
  const options = SandboxCreateOptions.create({ registrySecret: secret })
  const shown = inspect(options, { depth: 9 }) + inspect(secret) + JSON.stringify(secret) + String(secret)
  assert.doesNotMatch(shown, /hunter2/)
  assert.match(shown, /ghcr\.io/)
  assert.equal(secret.inner.password, "hunter2")
})
