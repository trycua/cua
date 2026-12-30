// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

const mockRevoke = jest.fn(async (..._a: unknown[]) => true);
const mockRefresh = jest.fn();
jest.mock("expo-auth-session", () => ({
  fetchDiscoveryAsync: async () => ({ revocationEndpoint: "https://auth.test/revoke", tokenEndpoint: "https://auth.test/token" }),
  revokeAsync: (...a: unknown[]) => mockRevoke(...a),
  refreshAsync: (...a: unknown[]) => mockRefresh(...a),
  TokenTypeHint: { RefreshToken: "refresh_token" },
  ResponseType: { Code: "code" },
}));

type Session = typeof import("../src/auth/session").session;
type Tokens = { accessToken: string; refreshToken: string | null; expiresAt: number };
type Saver = { save(t: Tokens | null): Promise<void> };

const KEY = "ai.cua.session.v1";
const EXPIRED = 1;

/** A new launch of the app: a session that has read nothing yet, over its own Keychain. */
function launch() {
  let session!: Session;
  let keychain!: { getItemAsync: jest.Mock; setItemAsync: jest.Mock; deleteItemAsync: jest.Mock };
  jest.isolateModules(() => {
    keychain = require("expo-secure-store");
    session = require("../src/auth/session").session;
  });
  return { session, keychain, save: (t: Tokens | null) => (session as unknown as Saver).save(t) };
}
const settle = async () => {
  for (let i = 0; i < 50; i++) await Promise.resolve();
};

beforeEach(() => {
  mockRevoke.mockClear();
  mockRefresh.mockReset();
});

describe("a session that ends while something of it is still under way", () => {
  it("a token refresh that finishes after signing out does not sign the account back in, and its new token is ended", async () => {
    const { session, keychain, save } = launch();
    await save({ accessToken: "a", refreshToken: "r1", expiresAt: EXPIRED });
    let answer!: (v: unknown) => void;
    mockRefresh.mockReturnValue(new Promise((r) => (answer = r)));
    const token = session.accessToken().catch((e: Error) => e);
    await settle();
    await session.signOut();
    answer({ accessToken: "a2", refreshToken: "r2", expiresIn: 3600 });
    await token;
    await settle();
    expect(session.account()).toBeNull();
    expect(await keychain.getItemAsync(KEY)).toBeNull();
    expect(mockRevoke.mock.calls.map((c) => (c[0] as { token: string }).token)).toEqual(["r1", "r2"]);
  });

  it("a refresh whose new token is being saved while the person signs out gives that token to nobody", async () => {
    const { session, keychain, save } = launch();
    await save({ accessToken: "a", refreshToken: "r1", expiresAt: EXPIRED });
    mockRefresh.mockResolvedValue({ accessToken: "a2", refreshToken: "r2", expiresIn: 3600 });
    let write!: () => void;
    keychain.setItemAsync.mockImplementationOnce(() => new Promise<void>((r) => (write = r)));
    const token = session.accessToken().catch((e: Error) => e.message);
    await settle();
    const out = session.signOut();
    await settle();
    write();
    expect(await token).toBe("Not signed in.");
    await out;
  });

  it("Keychain writes land in the order they were asked for: signing out during a slow save leaves nothing behind", async () => {
    const { session, keychain, save } = launch();
    const real = keychain.setItemAsync.getMockImplementation()!;
    let write!: () => void;
    keychain.setItemAsync.mockImplementationOnce((k: string, v: string) => new Promise<void>((r) => (write = () => void real(k, v).then(r))));
    const saving = save({ accessToken: "a", refreshToken: null, expiresAt: 9_999_999_999 });
    await settle();
    const out = session.signOut();
    await settle();
    write();
    await Promise.all([saving, out]);
    expect(await keychain.getItemAsync(KEY)).toBeNull();
  });
});

describe("reading the session at launch", () => {
  it("everyone who asks while the Keychain is being read gets the same answer, not signed out", async () => {
    const { session, keychain } = launch();
    let read!: (v: string) => void;
    keychain.getItemAsync.mockImplementationOnce(() => new Promise((r) => (read = r)));
    const both = Promise.all([session.load(), session.load()]);
    await settle();
    read(JSON.stringify({ accessToken: "a", refreshToken: null, expiresAt: 9_999_999_999 }));
    expect(await both).toEqual([true, true]);
  });

  it("a Keychain that cannot be read yet is not signed out: it says so, and the next read finds the session", async () => {
    const { session, keychain, save } = launch();
    await save({ accessToken: "a", refreshToken: null, expiresAt: 9_999_999_999 });
    const saved = await keychain.getItemAsync(KEY);
    const next = launch();
    next.keychain.getItemAsync.mockRejectedValueOnce(new Error("the Keychain is locked")).mockResolvedValue(saved);
    await expect(next.session.load()).rejects.toThrow("locked");
    expect(await next.session.load()).toBe(true);
    expect(session.account()).not.toBeNull();
  });
});

describe("a refresh token the provider no longer takes", () => {
  it("ends the session once, instead of asking again on every call", async () => {
    const { session, save } = launch();
    await save({ accessToken: "a", refreshToken: "dead", expiresAt: EXPIRED });
    const heard: boolean[] = [];
    session.subscribe((v) => heard.push(v));
    mockRefresh.mockRejectedValue(Object.assign(new Error("Token is not active"), { code: "invalid_grant" }));
    await expect(session.accessToken()).rejects.toThrow("Your session ended. Sign in again.");
    expect(heard).toEqual([false]);
    await expect(session.accessToken()).rejects.toThrow("Not signed in.");
    expect(mockRefresh).toHaveBeenCalledTimes(1);
  });

  it("a lost connection does not end it", async () => {
    const { session, save } = launch();
    await save({ accessToken: "a", refreshToken: "r", expiresAt: EXPIRED });
    mockRefresh.mockRejectedValue(new TypeError("Network request failed"));
    await expect(session.accessToken()).rejects.toThrow("Network request failed");
    expect(await session.load()).toBe(true);
  });
});
