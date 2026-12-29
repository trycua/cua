// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// The Content-Security-Policy on every `cua-spaces://app` response.
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { afterEach, describe, expect, it, vi } from "vitest";

type Handler = (request: Request) => Promise<Response>;
const electron = vi.hoisted(() => ({ handler: null as null | ((request: Request) => Promise<Response>) }));
vi.mock("electron", async () => {
  const { fileURLToPath } = await import("node:url");
  return {
    app: { isPackaged: false, getAppPath: () => fileURLToPath(new URL("..", import.meta.url)) },
    net: { fetch: () => Promise.reject(new Error("no network in this test")) },
    protocol: { handle: (_scheme: string, handler: Handler) => void (electron.handler = handler) },
  };
});

import { setCrashSettings } from "../src/crash-reporting";
import { APP_ORIGIN, contentSecurityPolicy, handleAppProtocol, THEME_SCRIPT_HASH } from "../src/protocol";

const DSN = "https://key@o1.ingest.example.com/2";
const LOOPBACK = ["'self'", "http://127.0.0.1:*", "ws://127.0.0.1:*"];

/** Each directive's sources, by name. */
const parse = (csp: string): Record<string, string[]> =>
  Object.fromEntries(
    csp.split("; ").map((d) => {
      const [name, ...sources] = d.split(" ");
      return [name, sources];
    }),
  );

/** The inline scripts of an HTML file, with line endings as a browser hashes them. */
const inlineScripts = (file: string) =>
  [
    ...readFileSync(new URL(file, import.meta.url), "utf8")
      .replace(/\r\n?/g, "\n")
      .matchAll(/<script>([\s\S]*?)<\/script>/g),
  ].map((m) => m[1]!);

afterEach(() => {
  setCrashSettings(null);
  vi.unstubAllEnvs();
});

describe("the content security policy", () => {
  it("is exactly this without a dev server", () => {
    expect(parse(contentSecurityPolicy(null, ""))).toEqual({
      "default-src": ["'self'"],
      "script-src": ["'self'", `'${THEME_SCRIPT_HASH}'`, "'wasm-unsafe-eval'"],
      "style-src": ["'self'", "'unsafe-inline'"],
      "img-src": ["'self'", "cua-spaces:", "data:", "blob:", "https:"],
      "media-src": ["'self'", "cua-spaces:", "blob:"],
      "font-src": ["'self'", "cua-spaces:", "data:"],
      "connect-src": LOOPBACK,
      "worker-src": ["'self'", "blob:"],
      "frame-src": ["'none'"],
      "object-src": ["'none'"],
      "base-uri": ["'self'"],
      "form-action": ["'self'"],
    });
  });

  it("allows no inline script but the web UI's theme script, by its hash", () => {
    expect(parse(contentSecurityPolicy(null, DSN))["script-src"]).not.toContain("'unsafe-inline'");
    const hashes = inlineScripts("../../cua-spaces-web/index.html").map((s) => `sha256-${createHash("sha256").update(s).digest("base64")}`);
    expect(hashes).toEqual([THEME_SCRIPT_HASH]);
    expect(inlineScripts("../placeholder/index.html")).toEqual([]);
  });

  it("allows the crash-report host only when there is a DSN", () => {
    expect(parse(contentSecurityPolicy(null, DSN))["connect-src"]).toEqual([...LOOPBACK, "https://o1.ingest.example.com"]);
    for (const bad of ["not a url", "file:///x", "data:,x"]) expect(contentSecurityPolicy(null, bad)).toBe(contentSecurityPolicy(null, ""));
  });

  it("allows Vite's inline preamble and WebSocket only with a dev server", () => {
    const dev = parse(contentSecurityPolicy(new URL("http://localhost:5174"), ""));
    // A hash would make the browser ignore 'unsafe-inline'.
    expect(dev["script-src"]).toEqual(["'self'", "'unsafe-inline'", "'wasm-unsafe-eval'"]);
    expect(dev["connect-src"]).toEqual([...LOOPBACK, "http://localhost:5174", "ws://localhost:5174"]);
  });

  it("is set on the app's responses, with the crash-report host this launch uses", async () => {
    vi.stubEnv("CUA_SPACES_DEV_URL", "");
    setCrashSettings({ dsn: DSN, release: "r", environment: "stable", uiTest: false });
    handleAppProtocol();
    for (const path of ["/", "/spaces", "/missing.js"]) {
      const res = await electron.handler!(new Request(`${APP_ORIGIN}${path}`));
      expect(res.headers.get("content-security-policy"), path).toBe(contentSecurityPolicy(null, DSN));
    }
  });
});
