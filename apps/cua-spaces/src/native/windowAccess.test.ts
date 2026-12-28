// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Each window may call only the shell commands its capability file grants
// (src-tauri/capabilities/*.json). This follows each window's page through
// the source, from its root component to every `invoke("<command>")` it can
// reach, and compares the two: a missing grant would break the page (most
// calls ignore errors), an unused one is access the window should not have.

// The webview build has no Node types; tests run in Node.
// @ts-expect-error node:fs is untyped here
import { readdirSync, readFileSync } from "node:fs";
import ts from "typescript";
import { beforeAll, describe, expect, it } from "vitest";

declare const process: { cwd(): string };
const ROOT = process.cwd().replace(/\\/g, "/");

/** Each page's roots as `file#export` (see src/main.tsx) and its windows. */
const PAGES = [
  { windows: ["portal"], roots: ["App.tsx#App", "native/updater.ts#checkForUpdateSilently"] },
  {
    windows: ["main"],
    roots: ["components/desktop/MainWindow.tsx#MainWindow", "state/experiments.ts#declareExperiments"],
  },
  { windows: ["teleport-picker"], roots: ["components/TeleportPicker.tsx#TeleportPicker"] },
  {
    windows: ["space-*", "pip-*"],
    roots: ["viewer/SpaceViewer.tsx#SpaceViewer"],
    // Only for a bridge without `spaceInfo`, which the shell's always has.
    unused: ["list_spaces"],
  },
  { windows: ["win-*", "winone-*"], roots: ["viewer/WindowStream.tsx#WindowStream"] },
];
/** What main.tsx runs in every window. */
const EVERY_PAGE = ["i18n/reportLocale.ts#reportUiLocale"];

/** App commands granted to each window pattern, in snake_case. */
function grants(): Map<string, string[]> {
  const dir = `${ROOT}/src-tauri/capabilities`;
  const out = new Map<string, string[]>();
  for (const name of readdirSync(dir) as string[]) {
    const file = JSON.parse(readFileSync(`${dir}/${name}`, "utf8")) as { windows: string[]; permissions: string[] };
    const commands = file.permissions
      .filter((p) => !p.includes(":"))
      .map((p) => p.replace(/^allow-/, "").replace(/-/g, "_"));
    for (const window of file.windows) out.set(window, [...(out.get(window) ?? []), ...commands]);
  }
  return out;
}

/** Follows declarations through the TypeScript program. */
class Source {
  private readonly program: ts.Program;
  private readonly checker: ts.TypeChecker;
  /** Bridge interface member -> the object members that call the shell for it. */
  private readonly bridgeCalls = new Map<ts.Node, ts.Node[]>();
  private readonly bridgeMembers = new Set<ts.Node>();

  constructor() {
    const config = ts.readConfigFile(`${ROOT}/tsconfig.json`, ts.sys.readFile).config;
    const { fileNames, options } = ts.parseJsonConfigFileContent(config, ts.sys, ROOT);
    this.program = ts.createProgram(fileNames, options);
    this.checker = this.program.getTypeChecker();
    for (const file of this.program.getSourceFiles()) {
      if (file.fileName.startsWith(`${ROOT}/src/native/`) && this.isOurs(file)) this.indexBridges(file);
    }
  }

  private isOurs(file: ts.SourceFile): boolean {
    return !file.isDeclarationFile && !file.fileName.includes("/node_modules/") && !/\.test\.tsx?$/.test(file.fileName);
  }

  /** A bridge object lists every command of its area; a page reaches only the
   * members it uses, so those are followed per member, not with the object. */
  private indexBridges(node: ts.Node): void {
    if (ts.isObjectLiteralExpression(node)) {
      const type = this.checker.getContextualType(node);
      for (const member of node.properties) {
        if (!member.name || !ts.isIdentifier(member.name) || !/\binvoke\b/.test(member.getText())) continue;
        const property = type && this.checker.getPropertyOfType(type.getNonNullableType(), member.name.text);
        for (const declaration of property?.declarations ?? []) {
          if (!ts.isInterfaceDeclaration(declaration.parent)) continue;
          this.bridgeCalls.set(declaration, [...(this.bridgeCalls.get(declaration) ?? []), member]);
          this.bridgeMembers.add(member);
        }
      }
    }
    ts.forEachChild(node, (child) => this.indexBridges(child));
  }

  private root(path: string): ts.Node[] {
    const [file, name] = path.split("#");
    const module = this.checker.getSymbolAtLocation(this.program.getSourceFile(`${ROOT}/src/${file}`)!)!;
    const symbol = this.checker.getExportsOfModule(module).find((s) => s.name === name);
    if (!symbol?.declarations) throw new Error(`${path} is not exported`);
    return symbol.declarations;
  }

  /** The app commands reachable from `roots`, sorted. */
  commands(roots: string[]): string[] {
    const found = new Set<string>();
    const seen = new Set<ts.Node>();
    const queue = roots.flatMap((path) => this.root(path));
    const follow = (symbol: ts.Symbol | undefined) => {
      if (!symbol) return;
      const target = symbol.flags & ts.SymbolFlags.Alias ? this.checker.getAliasedSymbol(symbol) : symbol;
      for (const declaration of target.declarations ?? []) {
        queue.push(...(this.bridgeCalls.get(declaration) ?? []));
        if (!ts.isSourceFile(declaration) && this.isOurs(declaration.getSourceFile())) queue.push(declaration);
      }
    };
    const visit = (node: ts.Node, start: ts.Node) => {
      if (ts.isTypeNode(node) || ts.isInterfaceDeclaration(node) || ts.isTypeAliasDeclaration(node)) return;
      if (node !== start && this.bridgeMembers.has(node)) return;
      if (ts.isCallExpression(node)) {
        const callee = ts.isPropertyAccessExpression(node.expression) ? node.expression.name : node.expression;
        const [command] = node.arguments;
        if (callee.getText() === "invoke" && command && ts.isStringLiteralLike(command)) found.add(command.text);
      }
      if (ts.isIdentifier(node)) {
        follow(this.checker.getSymbolAtLocation(node));
        if (ts.isShorthandPropertyAssignment(node.parent)) {
          follow(this.checker.getShorthandAssignmentValueSymbol(node.parent));
        }
      }
      if (ts.isBindingElement(node) && ts.isObjectBindingPattern(node.parent)) {
        const name = node.propertyName ?? node.name;
        const type = this.checker.getTypeAtLocation(node.parent).getNonNullableType();
        if (ts.isIdentifier(name)) follow(this.checker.getPropertyOfType(type, name.text));
      }
      ts.forEachChild(node, (child) => visit(child, start));
    };
    for (let node = queue.pop(); node; node = queue.pop()) {
      if (seen.has(node)) continue;
      seen.add(node);
      visit(node, node);
    }
    return [...found].filter((command) => !command.startsWith("plugin:")).sort();
  }
}

describe("window access", () => {
  let source: Source;
  const granted = grants();
  beforeAll(() => {
    source = new Source();
  }, 120_000);

  it("covers every capability file", () => {
    expect([...granted.keys()].sort()).toEqual(PAGES.flatMap((p) => p.windows).sort());
  });

  it.each(PAGES)(
    "$windows may call exactly the commands the page uses",
    ({ windows, roots, unused = [] }) => {
      const used = source.commands([...roots, ...EVERY_PAGE]).filter((c) => !unused.includes(c));
      const allowed = new Set(windows.flatMap((w) => granted.get(w) ?? []));
      expect([...allowed].sort()).toEqual(used);
    },
    60_000,
  );
});
