import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import ts from 'typescript';

const toPosix = (p) => p.replaceAll('\\', '/');
const slugify = (value) =>
  value
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '');

function parseSections(markdown, file) {
  const sections = [];
  let current = null;
  let fence = null;

  for (const line of markdown.split('\n')) {
    if (fence === null) {
      const open = line.match(/^ {0,3}(`{3,}|~{3,})(.*)$/);
      if (open && !(open[1][0] === '`' && open[2].includes('`'))) {
        const info = open[2].trim();
        fence = {
          char: open[1][0],
          length: open[1].length,
          isTs: /^(?:ts|typescript)(?:$|[ \t])/.test(info),
          lines: [],
        };
        continue;
      }
      if (line.startsWith('## ')) {
        current = { heading: line.slice(3), blocks: [] };
        sections.push(current);
      }
    } else {
      const close = line.match(/^ {0,3}(`{3,}|~{3,})[ \t]*$/);
      if (close && close[1][0] === fence.char && close[1].length >= fence.length) {
        if (current && fence.isTs) {
          current.blocks.push(fence.lines.join('\n'));
        }
        fence = null;
        continue;
      }
      fence.lines.push(line);
    }
  }

  assert.equal(fence, null, `${file}: unclosed fenced code block`);
  return sections;
}

const packageRoot = fileURLToPath(new URL('../', import.meta.url));
const repoRoot = path.resolve(packageRoot, '../../..');
const readme = 'libs/cua-driver/typescript/README.md';
const guide = 'docs/content/docs/cua-driver/guides/use-the-sdk.mdx';
const examples = [
  [readme, 'SDK example', 1],
  [readme, 'Daemon-backed MCP hosts', 2],
  [guide, 'Capture the desktop', 1],
  [guide, 'Act on a window and verify it', 1],
  [guide, 'Expose MCP from a desktop app', 1],
];

const sectionsByFile = new Map();
const sources = new Map();
for (const [file, heading, count] of examples) {
  let sections = sectionsByFile.get(file);
  if (!sections) {
    const markdown = readFileSync(path.join(repoRoot, file), 'utf8').replace(/\r\n/g, '\n');
    sections = parseSections(markdown, file);
    sectionsByFile.set(file, sections);
  }
  const matching = sections.filter((section) => section.heading === heading);
  assert.equal(matching.length, 1, `${file}: expected section '${heading}'`);
  const { blocks } = matching[0];
  assert.equal(blocks.length, count, `${file}: TypeScript example count in '${heading}'`);
  const fileSlug = slugify(file);
  const sectionName = slugify(heading);
  assert.ok(fileSlug, `${file}: empty source file slug`);
  assert.ok(sectionName, `${file}: empty heading slug for '${heading}'`);
  for (const [index, source] of blocks.entries()) {
    assert.ok(source.trim(), `${file}: empty TypeScript example in '${heading}'`);
    const filename = toPosix(
      path.join(packageRoot, 'test', `docs-${fileSlug}-${sectionName}-${index + 1}.mts`)
    );
    assert.ok(!sources.has(filename), `${file}: duplicate virtual filename '${filename}'`);
    sources.set(filename, source);
  }
}

const pkg = JSON.parse(readFileSync(path.join(packageRoot, 'package.json'), 'utf8'));
assert.equal(typeof pkg.name, 'string', 'package.json: expected string "name"');
assert.ok(
  pkg.exports && typeof pkg.exports === 'object' && !Array.isArray(pkg.exports),
  'package.json: expected "exports" map'
);
const paths = {};
for (const [subpath, target] of Object.entries(pkg.exports)) {
  assert.ok(
    subpath === '.' || subpath.startsWith('./'),
    `package.json: unexpected export key '${subpath}'`
  );
  assert.ok(
    !subpath.includes('*'),
    `package.json: wildcard export '${subpath}' is not supported`
  );
  const typesTarget = typeof target === 'object' && target !== null ? target.types : undefined;
  assert.equal(
    typeof typesTarget,
    'string',
    `package.json: export '${subpath}' must declare a string "types" target`
  );
  const match = typesTarget.match(/^\.\/dist\/(.+)\.d\.ts$/);
  assert.ok(
    match,
    `package.json: unexpected "types" target '${typesTarget}' for export '${subpath}'`
  );
  const sourcePath = path.join(packageRoot, 'src', `${match[1]}.ts`);
  assert.ok(
    existsSync(sourcePath),
    `package.json: missing source file for export '${subpath}': ${sourcePath}`
  );
  const specifier = subpath === '.' ? pkg.name : `${pkg.name}${subpath.slice(1)}`;
  paths[specifier] = [toPosix(sourcePath)];
}
assert.ok(Object.keys(paths).length > 0, 'package.json: "exports" map is empty');

const options = {
  noEmit: true,
  strict: true,
  skipLibCheck: true,
  target: ts.ScriptTarget.ES2022,
  module: ts.ModuleKind.NodeNext,
  moduleResolution: ts.ModuleResolutionKind.NodeNext,
  // Check the candidate package's public exports without loading a native
  // library or relying on a previously built dist directory.
  paths,
};
const host = ts.createCompilerHost(options);
const getSourceFile = host.getSourceFile.bind(host);
host.getSourceFile = (filename, languageVersion, ...args) => {
  const normalized = toPosix(filename);
  const source = sources.get(normalized);
  return source === undefined
    ? getSourceFile(filename, languageVersion, ...args)
    : ts.createSourceFile(normalized, source, languageVersion, true);
};
const program = ts.createProgram([...sources.keys()], options, host);
const diagnostics = ts.getPreEmitDiagnostics(program);
if (diagnostics.length) {
  console.error(
    ts.formatDiagnostics(diagnostics, {
      getCanonicalFileName: (filename) => filename,
      getCurrentDirectory: () => toPosix(packageRoot),
      getNewLine: () => '\n',
    })
  );
  process.exitCode = 1;
} else {
  console.log(`Typechecked ${sources.size} documentation examples.`);
}
