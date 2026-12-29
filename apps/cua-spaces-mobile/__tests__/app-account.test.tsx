// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import AsyncStorage from "@react-native-async-storage/async-storage";
import { act, render, waitFor } from "@testing-library/react-native";
import * as Notifications from "expo-notifications";

import { session } from "../src/auth/session";
import { AppProvider, useApp } from "../src/state/app";
import { useStores } from "../src/state/stores";
import { fakeSealer } from "./helpers/store";

jest.mock("expo-auth-session", () => ({
  fetchDiscoveryAsync: async () => ({}),
  revokeAsync: async () => true,
  refreshAsync: () => Promise.reject(new TypeError("Network request failed")),
  TokenTypeHint: { RefreshToken: "refresh_token" },
  ResponseType: { Code: "code" },
}));
jest.mock("../modules/cua-core/src", () => {
  const sealer = () => require("./helpers/store").fakeSealer; // asked for when used: that file loads this one
  return {
    native: {
      available: true,
      call: () => {
        throw new Error("not linked");
      },
      methods: () => "[]",
      deviceKey: () => ({ id: "dev_0123456789abcdef01234567", publicKey: "pk" }),
      deviceSign: () => "sig",
      storeSeal: (p: string, a: string) => sealer().seal(p, a),
      storeOpen: (v: string, a: string) => sealer().open(v, a),
      storeReset: () => sealer().reset(),
    },
  };
});
const mockUnregister = jest.fn(async () => {});
jest.mock("../src/data/live/backend", () => {
  const { createDemoBackend } = require("../src/data/demo/backend");
  return { createLiveBackend: () => ({ ...createDemoBackend(), kind: "live", push: { register: jest.fn(), unregister: () => mockUnregister() } }) };
});

type Saver = { save(t: { accessToken: string; refreshToken: string | null; expiresAt: number } | null): Promise<void> };
const tokenOf = (sub: string) => `h.${Buffer.from(JSON.stringify({ sub, email: `${sub}@example.test` })).toString("base64url")}.s`;
const signInAs = (sub: string, expiresAt = 9_999_999_999) =>
  act(() => (session as unknown as Saver).save({ accessToken: tokenOf(sub), refreshToken: "r", expiresAt }));
const slot = (name: string) => `cua.sealed.v1:live:${name}`;

let app!: ReturnType<typeof useApp>;
let stores: ReturnType<typeof useStores> = null;
function Screen() {
  app = useApp();
  stores = useStores();
  return null;
}
const start = () =>
  render(
    <AppProvider>
      <Screen />
    </AppProvider>,
  );

let sessions: string[] = [];
const relay = jest.fn();
const realFetch = globalThis.fetch;
beforeEach(async () => {
  sessions = [];
  relay.mockReset().mockImplementation(async () => {
    sessions.push(`s${sessions.length + 1}`);
    return new Response(JSON.stringify({ session: sessions.at(-1), expires_at: 9_999_999_999 }));
  });
  globalThis.fetch = relay as never;
  await AsyncStorage.clear();
  await (session as unknown as Saver).save(null);
});
afterEach(() => {
  globalThis.fetch = realFetch;
});

describe("one phone, one account after another", () => {
  it("the next account starts with a backend, a store and saved data that are not the last one's", async () => {
    await start();
    await signInAs("ada");
    await waitFor(() => expect(app.stage).toBe("ready"));
    const hers = app.backend;
    const outbox = stores!.outbox;
    await AsyncStorage.setItem(slot("thread:x"), fakeSealer.seal("Ada's words", "thread:x"));
    // The provider ended her session: nobody pressed Sign out, so nothing was tidied by hand.
    await act(() => (session as unknown as Saver).save(null));
    await waitFor(() => expect(app.stage).toBe("signed-out"));
    // Her alerts carry her agents' words, and an Allow button.
    await waitFor(() => expect(Notifications.dismissAllNotificationsAsync).toHaveBeenCalled());
    await signInAs("ben");
    await waitFor(() => expect(app.stage).toBe("ready"));
    expect(app.backend).not.toBe(hers);
    expect(stores!.outbox).not.toBe(outbox);
    expect(await AsyncStorage.getItem(slot("thread:x"))).toBeNull();
  });

  it("signing out leaves nothing sealed on the phone, even what is saved while it happens", async () => {
    await start();
    await signInAs("ada");
    await waitFor(() => expect(app.stage).toBe("ready"));
    const cache = stores!.cache;
    await act(async () => {
      const out = app.signOut();
      await cache.flush();
      await out;
    });
    await waitFor(() => expect(app.stage).toBe("signed-out"));
    await act(async () => void (await new Promise((r) => setTimeout(r, 50))));
    expect((await AsyncStorage.getAllKeys()).filter((k) => k.startsWith("cua.sealed.v1:"))).toEqual([]);
    expect(session.account()).toBeNull();
  });

  it("opens without a connection on what this account saved, with a token that has run out", async () => {
    const first = await start();
    await signInAs("ada");
    await waitFor(() => expect(app.stage).toBe("ready"));
    await first.unmount();
    await signInAs("ada", 1);
    relay.mockRejectedValue(new TypeError("Network request failed"));
    await start();
    await waitFor(() => expect(app.enroll).not.toBeNull());
    expect(app.enroll).toEqual({ state: "enrolled" });
    expect(app.stage).toBe("ready");
  });

  it("a screen that kept the last account's outbox cannot send through it", async () => {
    await start();
    await signInAs("ada");
    await waitFor(() => expect(app.stage).toBe("ready"));
    const outbox = stores!.outbox;
    await act(() => (session as unknown as Saver).save(null));
    await waitFor(() => expect(app.stage).toBe("signed-out"));
    await expect((await outbox.send({ space: "relay:sample-design-review", text: "late" })).done).rejects.toThrow("Signed out.");
  });

  it("signing out tells the relay to stop pushing here while it still has a token to say it with", async () => {
    await start();
    await signInAs("ada");
    await waitFor(() => expect(app.stage).toBe("ready"));
    const as: (string | null)[] = [];
    mockUnregister.mockImplementation(async () => void as.push(session.account()?.email ?? null));
    await act(() => app.signOut());
    expect(as).toEqual(["ada@example.test"]);
  });
});

describe("starting and waiting", () => {
  it("a Keychain that cannot be read yet is asked again, instead of leaving the app on its first screen", async () => {
    const load = jest.spyOn(session, "load").mockImplementationOnce(() => {
      const no = Promise.reject(new Error("the Keychain is locked"));
      no.catch(() => {});
      return no;
    });
    await start();
    await waitFor(() => expect(app.stage).toBe("signed-out"), { timeout: 3_000 });
    load.mockRestore();
  });

  it("the code to approve this phone stays on screen when it is checked before anyone approved it", async () => {
    relay.mockImplementation(async (url: string) =>
      url.endsWith("/session")
        ? new Response(JSON.stringify({ error: "this device is pending" }), { status: 403 })
        : new Response(JSON.stringify({ device: { id: "dev_0123456789abcdef01234567", name: "x", state: "pending", code_expires: 9 }, code: "4821" })),
    );
    await start();
    await signInAs("ada");
    await waitFor(() => expect(app.enroll).toMatchObject({ state: "pending", code: "4821" }));
    await act(() => app.recheckEnrollment());
    expect(app.enroll).toMatchObject({ state: "pending", code: "4821" });
  });
});

describe("an answer from the relay that comes after the account left", () => {
  const pending = () => new Response(JSON.stringify({ error: "this device is pending" }), { status: 403 });
  const device = (state: string, code?: string) =>
    new Response(JSON.stringify({ device: { id: "dev_0123456789abcdef01234567", name: "x", state, code_expires: 9 }, ...(code ? { code } : {}) }));

  it("does not wipe what the next account saved, or put a refusal over it", async () => {
    relay.mockImplementation(async (url: string) => (url.endsWith("/session") ? pending() : device("pending", "4821")));
    await start();
    await signInAs("ada");
    await waitFor(() => expect(app.enroll).toMatchObject({ state: "pending", code: "4821" }));
    // She checks again, and her session ends while the relay is still being asked.
    let late!: (r: Response) => void;
    relay.mockImplementationOnce(() => new Promise<Response>((r) => (late = r)));
    let checking!: Promise<void>;
    await act(async () => void (checking = app.recheckEnrollment()));
    await act(() => (session as unknown as Saver).save(null));
    await waitFor(() => expect(app.stage).toBe("signed-out"));
    relay.mockImplementation(async () => new Response(JSON.stringify({ session: "s1", expires_at: 9_999_999_999 })));
    await signInAs("ben");
    await waitFor(() => expect(app.stage).toBe("ready"));
    await AsyncStorage.setItem(slot("outbox"), fakeSealer.seal("Ben's unsent message", "outbox"));
    await act(async () => {
      late(new Response(JSON.stringify({ session: "ada", expires_at: 9_999_999_999 })));
      await checking;
    });
    expect(await AsyncStorage.getItem(slot("outbox"))).not.toBeNull();
    expect(app.enroll).toEqual({ state: "enrolled" });
    expect(app.stage).toBe("ready");
  });
});
