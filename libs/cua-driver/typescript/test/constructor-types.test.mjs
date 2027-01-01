import assert from "node:assert/strict"
import path from "node:path"
import { test } from "node:test"
import { fileURLToPath } from "node:url"
import ts from "typescript"

const filename = fileURLToPath(new URL("constructor-types.mts", import.meta.url)).replaceAll(
  path.sep,
  "/",
)

/** Type errors in `call`, written by a strict TypeScript user of the built package. */
function typeErrors(call) {
  const source = `import { CuaDriver, DriverOptions } from "@trycua/cua-driver"\n${call}\n`
  const options = {
    noEmit: true,
    strict: true,
    exactOptionalPropertyTypes: true,
    skipLibCheck: true,
    target: ts.ScriptTarget.ES2022,
    module: ts.ModuleKind.NodeNext,
    moduleResolution: ts.ModuleResolutionKind.NodeNext,
  }
  const host = ts.createCompilerHost(options)
  const getSourceFile = host.getSourceFile.bind(host)
  host.getSourceFile = (name, languageVersion, ...rest) =>
    name === filename
      ? ts.createSourceFile(name, source, languageVersion, true)
      : getSourceFile(name, languageVersion, ...rest)
  return ts
    .getPreEmitDiagnostics(ts.createProgram([filename], options, host))
    .map(({ messageText }) => ts.flattenDiagnosticMessageText(messageText, "\n"))
}

test("the constructor calls that the SDK recommends typecheck", () => {
  const calls = [
    "CuaDriver.create()",
    "CuaDriver.create(undefined)",
    "CuaDriver.create({ embedded: true })",
    "CuaDriver.create({ claudeCodeCompatibility: true })",
    "CuaDriver.create(DriverOptions.new({ claudeCodeCompatibility: true }))",
    "CuaDriver.connect()",
    "CuaDriver.connect().daemonStatus()",
    "CuaDriver.create().setPolicy({ rules: [] })",
    "CuaDriver.connectWithPermissionUi(undefined, undefined).setPolicy({ rules: [] })",
    "CuaDriver.connect(undefined)",
    'CuaDriver.connect("/tmp/cua-driver.sock")',
  ]
  assert.deepEqual(typeErrors(calls.join("\n")), [])
})

test("misspelled options and wrong types are still rejected", () => {
  const calls = [
    "CuaDriver.create({ embeded: true })",
    'CuaDriver.create({ embedded: "yes" })',
    "CuaDriver.connect(1)",
  ]
  assert.equal(typeErrors(calls.join("\n")).length, calls.length)
})
