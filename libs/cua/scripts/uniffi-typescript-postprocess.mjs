/**
 * Post-processing of the UniFFI TypeScript binding (src/native/cua_sdk.ts).
 *
 * A record is a plain object and an enum variant keeps its values in `inner`,
 * so `console.log` of the options of a create call would log its token. The
 * records and variants of uniffi-secret-fields.mjs get Node's inspect hook,
 * which shows the same fields with the secret ones masked, also inside
 * another value.
 *
 * Only what is printed changes. The fields keep their values, and there is no
 * `toJSON`: programs send records on as JSON (a viewer link to a browser). The
 * hook is not enumerable, so equality, `Object.keys` and copies do not see it;
 * a copy (`{ ...record }`) or an object literal is the caller's own and prints
 * as it is.
 *
 * A record or field that is gone fails generation.
 */

import { SECRET_FIELDS } from "./uniffi-secret-fields.mjs"

const ANCHOR = /^\/\/ Public interface members begin here\.\n/m

const HELPER = `// Masks secrets when a value is printed (cua post-process,
// libs/cua/scripts/uniffi-typescript-postprocess.mjs).
const uniffiSecretFields = {
${Object.entries(SECRET_FIELDS)
  .map(([name, fields]) => `    ${JSON.stringify(name)}: ${JSON.stringify(fields).replaceAll(",", ", ")},`)
  .join("\n")}
};

// Whether the field is set, and a map's keys, never a value.
function uniffiMasked(value: any): any {
    if (value instanceof Map) return new Map([...value.keys()].map((key) => [key, "***"]));
    if (Array.isArray(value)) return value.map(() => "***");
    return value ? "***" : value;
}

function uniffiHideSecrets<T extends object>(name: keyof typeof uniffiSecretFields, value: T): T {
    const show = (fields: any) => {
        const shown = { ...fields };
        for (const field of uniffiSecretFields[name]) shown[field] = uniffiMasked(shown[field]);
        return shown;
    };
    return Object.defineProperty(value, Symbol.for("nodejs.util.inspect.custom"), {
        value(this: any) {
            return this instanceof UniffiEnum
                ? { tag: (this as any).tag, inner: show((this as any).inner) }
                : show(this);
        },
    });
}

`

/** Replaces the one match of `pattern` in `source`. */
function rewrite(source, pattern, replacement, what) {
  const matches = source.match(new RegExp(pattern, "gm"))?.length ?? 0
  if (matches !== 1) throw new Error(`the generated TypeScript binding has ${matches} of ${what}, expected 1`)
  return source.replace(pattern, replacement)
}

/** Rewrites the text from `start` up to and including `end`. */
function within(source, start, end, what, edit) {
  const from = source.indexOf(start)
  const to = source.indexOf(end, from)
  if (from < 0 || to < 0) throw new Error(`the generated TypeScript binding has no ${what}`)
  return source.slice(0, from) + edit(source.slice(from, to + end.length)) + source.slice(to + end.length)
}

function requireFields(name, declared, secrets) {
  for (const secret of secrets) {
    if (!declared.includes(secret)) throw new Error(`TypeScript ${name} has no field ${secret}`)
  }
}

function hideInRecord(source, name, secrets) {
  let output = within(source, `\nexport type ${name} = {\n`, "\n}\n", `record ${name}`, (type) => {
    requireFields(name, [...type.matchAll(/^ {4}(\w+)\??: /gm)].map((m) => m[1]), secrets)
    return type
  })
  // Built by the caller. The factory freezes what it returns, so the hook
  // goes on a copy, frozen again.
  output = within(output, `\nexport const ${name} = (() => {\n`, "\n})();\n", `factory of ${name}`, (factory) =>
    rewrite(
      factory,
      /^( +)return (uniffiCreateRecord<.*>\(defaults\));$/m,
      (_match, indent, make) =>
        `${indent}const plain = ${make};\n` +
        `${indent}return ((partial) => Object.freeze(uniffiHideSecrets("${name}", { ...plain(partial) }))) as typeof plain;`,
      `the factory call of ${name}`,
    ),
  )
  // Returned by the SDK.
  return within(output, `\nconst FfiConverterType${name} = (() => {\n`, "\n})();\n", `converter of ${name}`, (converter) =>
    rewrite(
      converter,
      /^( +)return \{\n([\s\S]*?)\n\1\};$/m,
      (_match, indent, fields) => `${indent}return uniffiHideSecrets("${name}", {\n${fields}\n${indent}});`,
      `the reader of ${name}`,
    ),
  )
}

function hideInVariant(source, name, secrets) {
  const [outer, variant] = name.split(".")
  return within(source, `\nexport const ${outer} = (() => {\n`, "\n})();\n", `enum ${outer}`, (body) =>
    within(body, `\n    class ${variant}_ extends UniffiEnum `, "\n    }\n", `variant ${name}`, (type) => {
      const inner = type.match(/readonly inner:\s*Readonly<\{(.*)\}>;/)
      if (!inner) throw new Error(`the generated TypeScript binding has no values in ${name}`)
      requireFields(name, [...inner[1].matchAll(/(?:^|; )(\w+)\??: /g)].map((m) => m[1]), secrets)
      return rewrite(
        type,
        /^( +)this\.inner = Object\.freeze\(inner\);$/m,
        (line, indent) => `${line}\n${indent}uniffiHideSecrets("${name}", this);`,
        `the constructor of ${name}`,
      )
    }),
  )
}

export function postprocessTypeScript(source) {
  const output = rewrite(source, ANCHOR, (anchor) => HELPER + anchor, "the public interface marker")
  return Object.entries(SECRET_FIELDS).reduce(
    (text, [name, secrets]) => (name.includes(".") ? hideInVariant : hideInRecord)(text, name, secrets),
    output,
  )
}
