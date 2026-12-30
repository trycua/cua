// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { config } from "../auth/config";
import { session } from "../auth/session";
import { createDemoBackend } from "../data/demo/backend";
import { createLiveBackend } from "../data/live/backend";
import { DeviceManager, type EnrollState } from "../data/live/enroll";
import { RelayClient } from "../data/live/relay";
import type { Backend } from "../data/types";
import { forgetPush, forgetPushRegistration, withdrawPush } from "../notifications/push";
import { createSealedStore } from "../store/sealed";
import { settleAccount } from "./account";
import { BackendProvider, clearThreadMemory } from "./backend";
import { StoresProvider } from "./outbox";
import { usePrefs } from "./prefs";

export type Stage = "booting" | "signed-out" | "enrolling" | "ready";

interface AppState {
  stage: Stage;
  backend: Backend | null;
  enroll: EnrollState | null;
  account: { email: string | null; name: string | null } | null;
  /** This phone's relay device id (`dev_...`), for push registration. */
  deviceId(): string | null;
  signIn(): Promise<void>;
  signOut(): Promise<void>;
  recheckEnrollment(): Promise<void>;
  /** Why the last sign-in did not finish, in words. */
  signInError: string | null;
  signingIn: boolean;
}

const Ctx = createContext<AppState | null>(null);
/** Signing out waits this long for the relay to stop pushing here, and no longer. */
const WITHDRAW_MS = 4_000;
/** How soon a Keychain that could not be read is asked again. */
const SESSION_AGAIN_MS = 1_000;

export const useApp = () => {
  const c = useContext(Ctx);
  if (!c) throw new Error("useApp outside AppProvider");
  return c;
};

export function AppProvider({ children }: { children: ReactNode }) {
  const ready = usePrefs((p) => p.ready);
  const sampleOffline = usePrefs((p) => p.sampleOffline);
  const sample = config.sample;
  const [signedIn, setSignedIn] = useState<boolean | null>(null);
  const [enroll, setEnroll] = useState<EnrollState | null>(null);
  const [signInError, setSignInError] = useState<string | null>(null);
  const [signingIn, setSigningIn] = useState(false);

  /** One per account on this phone: the backend and the store of an account that left are never the next one's. */
  const [turn, setTurn] = useState(0);
  /** Set while signing out: an enrollment answer that arrives now belongs to an account that is leaving. */
  const leaving = useRef(false);

  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const read = () => {
      session.load().then(setSignedIn, () => {
        timer = setTimeout(read, SESSION_AGAIN_MS);
      });
    };
    usePrefs.getState().hydrate();
    read();
    const off = session.subscribe(setSignedIn);
    return () => {
      off();
      if (timer) clearTimeout(timer);
    };
  }, []);

  const relay = useMemo(() => new RelayClient(config.relayUrl), []);
  const device = useMemo(() => new DeviceManager(relay, () => session.accessToken()), [relay]);

  // A new Space for a sample task takes a moment, so the "starting" screen is seen.
  const demo = useMemo(() => createDemoBackend({ createMs: 5000 }), []);
  // The id the relay knows this phone by; a sample build has a made up one (it never reaches a relay).
  const deviceId = useCallback(() => (sample ? "dev_sample0000000000000000" : device.id()), [sample, device]);
  const me = useCallback(() => session.subject(), []);
  const live = useMemo(
    () => createLiveBackend({ relay, token: () => session.accessToken(), deviceSession: () => device.session(), me, deviceId }),
    [relay, device, me, deviceId, turn],
  );
  // What stays on this phone between launches (the outbox, cached threads and Spaces) is sealed with a key in the
  // Keychain. A sample build keeps nothing unless asked to, so made up data is never mistaken for saved data.
  const store = useMemo(
    () => createSealedStore({ namespace: sample ? "sample" : "live", sealer: sample && !config.samplePersist ? null : undefined }),
    [sample, turn],
  );

  // The sample build's "pretend offline" switch (Settings) is kept across launches, so the restart checks can use it.
  useEffect(() => {
    if (ready) demo.sample?.setOffline(sampleOffline);
  }, [ready, sampleOffline, demo]);

  const settle = useCallback(
    () =>
      settleAccount({ subject: session.subject(), device, store, forgetRegistration: () => void forgetPushRegistration() }).catch(
        (e): EnrollState => ({ state: "refused", message: e instanceof Error ? e.message : String(e) }),
      ),
    [device, store],
  );

  // The enrollment check runs once per sign-in. When the session ends, by Sign out or because the provider ended it,
  // everything that was this account's ends with it, before anyone else can sign in.
  useEffect(() => {
    if (!signedIn || sample) return;
    let alive = true;
    leaving.current = false;
    void settle().then((s) => {
      if (alive && !leaving.current) setEnroll(s);
    });
    return () => {
      alive = false;
      store.close();
      device.reset();
      clearThreadMemory();
      void forgetPush();
      setEnroll(null);
      setTurn((n) => n + 1);
    };
  }, [signedIn, sample, device, store, settle]);

  const signIn = useCallback(async () => {
    setSigningIn(true);
    setSignInError(null);
    try {
      await session.signIn();
    } catch (e) {
      const err = e as { cancelled?: boolean; message?: string };
      if (!err.cancelled) setSignInError(err.message ?? "Sign-in did not finish.");
    } finally {
      setSigningIn(false);
    }
  }, []);
  const signOut = useCallback(async () => {
    if (leaving.current) return;
    leaving.current = true;
    setEnroll(null);
    // Nothing of this account stays on the phone: what is still being written stops, the sealed copies go and so does their key.
    store.close();
    await store.clear();
    // The relay is told to stop pushing here while there is still a token to tell it with.
    await Promise.race([withdrawPush(live), new Promise<void>((r) => setTimeout(r, WITHDRAW_MS))]);
    await session.signOut();
  }, [store, live]);
  const recheckEnrollment = useCallback(async () => {
    if (enroll?.state === "pending") {
      const c = await device.check();
      // The account left while the relay was asked: the answer says nothing about whoever is signed in now.
      if (store.closed) return;
      // The relay says the code once: while the phone still waits (or cannot ask) the code stays on screen.
      if (c.state === "pending" || (c.state === "refused" && c.offline)) return;
    }
    // Approved, or never registered because the relay was out of reach: the whole check runs again.
    const s = await settle();
    if (!store.closed) setEnroll((was) => (was === null ? was : s));
  }, [device, enroll, settle, store]);

  let stage: Stage = "booting";
  let backend: Backend | null = null;
  if (ready && signedIn !== null) {
    if (sample) {
      stage = "ready";
      backend = demo;
    } else if (!signedIn) stage = "signed-out";
    else if (!enroll) stage = "booting";
    else if (enroll.state === "enrolled") {
      stage = "ready";
      backend = live;
    } else stage = "enrolling";
  }
  const value: AppState = {
    stage,
    backend,
    enroll,
    account: signedIn ? session.account() : null,
    deviceId,
    signIn,
    signOut,
    recheckEnrollment,
    signInError,
    signingIn,
  };
  return (
    <Ctx.Provider value={value}>
      {backend ? (
        <BackendProvider backend={backend}>
          <StoresProvider store={store} me={me}>
            {children}
          </StoresProvider>
        </BackendProvider>
      ) : (
        children
      )}
    </Ctx.Provider>
  );
}
