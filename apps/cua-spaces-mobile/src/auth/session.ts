// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

/**
 * The signed-in session: authorization code with PKCE in the system sign-in
 * sheet (ASWebAuthenticationSession, through expo-auth-session), tokens in
 * the Keychain, a refreshing access token. The shape follows `cua-auth`.
 */

import * as AuthSession from "expo-auth-session";
import * as SecureStore from "expo-secure-store";
import * as WebBrowser from "expo-web-browser";

import { signInFailure } from "../core/views";
import { config } from "./config";

WebBrowser.maybeCompleteAuthSession();

export interface Tokens {
  accessToken: string;
  refreshToken: string | null;
  /** Unix seconds. */
  expiresAt: number;
}

const KEY = "ai.cua.session.v1";
const SKEW_S = 60;

export class SignInError extends Error {
  constructor(
    message: string,
    readonly cancelled = false,
  ) {
    super(message);
    this.name = "SignInError";
  }
}

const now = () => Math.floor(Date.now() / 1000);

/** What the provider answers: the claims the app shows (`sub`, `email`, `name`), unverified (the relay verifies the token). */
export function claimsOf(token: string): Record<string, unknown> {
  try {
    const body = token.split(".")[1]!.replace(/-/g, "+").replace(/_/g, "/");
    const bytes = Uint8Array.from(atob(body.padEnd(body.length + ((4 - (body.length % 4)) % 4), "=")), (c) => c.charCodeAt(0));
    return JSON.parse(new TextDecoder().decode(bytes)) as Record<string, unknown>;
  } catch {
    return {};
  }
}

type Listener = (signedIn: boolean) => void;

class SessionManager {
  private tokens: Tokens | null = null;
  private loaded = false;
  private loading: Promise<boolean> | null = null;
  /** Counts sign-ins and sign-outs: an answer that belongs to an earlier one is never taken. */
  private turn = 0;
  /** Keychain writes go one at a time, in the order they were asked for, so the last one asked for is what stays. */
  private writing: Promise<void> = Promise.resolve();
  private listeners = new Set<Listener>();
  private refreshing: Promise<Tokens> | null = null;

  subscribe(l: Listener): () => void {
    this.listeners.add(l);
    return () => this.listeners.delete(l);
  }
  private emit() {
    for (const l of this.listeners) l(this.tokens !== null);
  }

  /**
   * Whether this phone is signed in. Everyone who asks while the Keychain is being read waits for the same read. A
   * Keychain that cannot be read yet (the phone was not unlocked since it started) rejects: that is not "signed out",
   * and the next call reads again.
   */
  async load(): Promise<boolean> {
    if (this.loaded) return this.tokens !== null;
    this.loading ??= this.read().finally(() => {
      this.loading = null;
    });
    return this.loading;
  }

  private async read(): Promise<boolean> {
    const raw = await SecureStore.getItemAsync(KEY);
    // A sign-in that finished meanwhile is newer than what was read.
    if (!this.loaded) {
      this.loaded = true;
      try {
        this.tokens = raw ? (JSON.parse(raw) as Tokens) : null;
      } catch {
        this.tokens = null;
      }
    }
    return this.tokens !== null;
  }

  private async save(t: Tokens | null) {
    this.tokens = t;
    this.loaded = true;
    this.writing = this.writing.then(async () => {
      try {
        if (t) await SecureStore.setItemAsync(KEY, JSON.stringify(t), { keychainAccessible: SecureStore.AFTER_FIRST_UNLOCK_THIS_DEVICE_ONLY });
        else await SecureStore.deleteItemAsync(KEY);
      } catch {
        /* the session still works for this launch */
      }
    });
    await this.writing;
    this.emit();
  }

  /** Another account (or none) from here on: what the earlier session still has in flight is not taken. */
  private async change(t: Tokens | null) {
    this.turn++;
    this.refreshing = null;
    await this.save(t);
  }

  /** Local harness only: a token from the harness's endpoint for the configured account. */
  private async devSignIn(url: string): Promise<void> {
    try {
      const r = await fetch(url, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ sub: config.devAccount }) });
      if (!r.ok) throw new Error(`the harness answered ${r.status}`);
      const t = (await r.json()) as { access_token: string; refresh_token?: string; expires_in?: number };
      await this.change({ accessToken: t.access_token, refreshToken: t.refresh_token ?? null, expiresAt: now() + (t.expires_in ?? 3600) });
    } catch (e) {
      throw new SignInError(signInFailure(String(e instanceof Error ? e.message : e), "offline")?.message ?? "Could not reach the local harness.");
    }
  }

  /** The system sign-in sheet; resolves when signed in, throws a `SignInError` in the core's words otherwise. */
  async signIn(): Promise<void> {
    if (config.devTokenUrl) return this.devSignIn(config.devTokenUrl);
    // Exactly the redirect registered for the phone's client, `ai.cua.spaces:/oauth/callback` (one slash).
    // `makeRedirectUri` builds `ai.cua.spaces://oauth/callback`, which the provider refuses ("Invalid parameter: redirect_uri").
    const redirectUri = `${config.redirectScheme}:/${config.redirectPath}`;
    let discovery: AuthSession.DiscoveryDocument;
    try {
      discovery = await AuthSession.fetchDiscoveryAsync(config.issuer);
    } catch (e) {
      throw new SignInError(signInFailure(String(e), "offline")?.message ?? "Could not reach cua.ai. Check the connection and try again.");
    }
    const request = new AuthSession.AuthRequest({
      clientId: config.clientId,
      redirectUri,
      scopes: config.scope.split(" "),
      usePKCE: true,
      responseType: AuthSession.ResponseType.Code,
    });
    const result = await request.promptAsync(discovery);
    if (result.type === "cancel" || result.type === "dismiss") throw new SignInError("Sign-in was cancelled.", true);
    if (result.type !== "success") {
      const detail = result.type === "error" ? (result.params?.error_description ?? result.params?.error ?? result.error?.message ?? "error") : result.type;
      throw new SignInError(signInFailure(String(detail))?.message ?? `Sign-in did not finish (${detail}).`);
    }
    try {
      const t = await AuthSession.exchangeCodeAsync(
        { clientId: config.clientId, code: result.params.code!, redirectUri, extraParams: { code_verifier: request.codeVerifier ?? "" } },
        discovery,
      );
      await this.change({ accessToken: t.accessToken, refreshToken: t.refreshToken ?? null, expiresAt: t.expiresIn ? now() + t.expiresIn : now() + 300 });
    } catch (e) {
      throw new SignInError(signInFailure(String(e instanceof Error ? e.message : e))?.message ?? "Sign-in did not finish.");
    }
  }

  async signOut(): Promise<void> {
    // The sign-in provider is told the refresh token is dead, so a copy of it that outlives the phone's keychain is useless.
    // Best effort and short: signing out never waits on the network.
    const refresh = this.tokens?.refreshToken ?? null;
    await this.change(null);
    if (refresh) await this.revoke(refresh);
  }

  private async revoke(refresh: string): Promise<void> {
    if (config.devTokenUrl) return;
    try {
      const discovery = await Promise.race([
        AuthSession.fetchDiscoveryAsync(config.issuer),
        new Promise<never>((_, no) => setTimeout(() => no(new Error("slow")), 4000)),
      ]);
      await AuthSession.revokeAsync({ clientId: config.clientId, token: refresh, tokenTypeHint: AuthSession.TokenTypeHint.RefreshToken }, discovery);
    } catch {
      // Offline or the provider has no revocation endpoint: the tokens are already gone from this phone.
    }
  }

  /** A fresh access token, refreshed shortly before it expires; throws when signed out. */
  async accessToken(): Promise<string> {
    await this.load();
    const t = this.tokens;
    if (!t) throw new SignInError("Not signed in.");
    if (t.expiresAt - SKEW_S > now()) return t.accessToken;
    if (!t.refreshToken) {
      await this.change(null);
      throw new SignInError("Your session ended. Sign in again.");
    }
    if (!this.refreshing) {
      const mine = this.refresh(t.refreshToken).finally(() => {
        if (this.refreshing === mine) this.refreshing = null;
      });
      this.refreshing = mine;
    }
    return (await this.refreshing).accessToken;
  }

  private async refresh(refreshToken: string): Promise<Tokens> {
    const turn = this.turn;
    let r: AuthSession.TokenResponse;
    try {
      const discovery = await AuthSession.fetchDiscoveryAsync(config.issuer);
      r = await AuthSession.refreshAsync({ clientId: config.clientId, refreshToken }, discovery);
    } catch (e) {
      // The provider no longer takes the refresh token (expired, or revoked elsewhere): asking again cannot help.
      if ((e as { code?: unknown } | null)?.code === "invalid_grant" && turn === this.turn) {
        await this.change(null);
        throw new SignInError("Your session ended. Sign in again.");
      }
      throw e;
    }
    if (turn !== this.turn) {
      // Signed out (or in again) while the provider answered: these tokens are nobody's here, and must not live on.
      if (r.refreshToken) void this.revoke(r.refreshToken);
      throw new SignInError("Not signed in.");
    }
    const next = { accessToken: r.accessToken, refreshToken: r.refreshToken ?? refreshToken, expiresAt: r.expiresIn ? now() + r.expiresIn : now() + 300 };
    await this.save(next);
    // Signed out (or in again) while the Keychain was written: the token is the earlier account's.
    if (turn !== this.turn) throw new SignInError("Not signed in.");
    return next;
  }

  /** The signed-in account's id (`sub`), known offline too: an expired access token still says whose it is. */
  subject(): string | null {
    const sub = this.tokens ? claimsOf(this.tokens.accessToken).sub : null;
    return typeof sub === "string" && sub ? sub : null;
  }

  account(): { email: string | null; name: string | null } | null {
    if (!this.tokens) return null;
    const c = claimsOf(this.tokens.accessToken);
    return { email: typeof c.email === "string" ? c.email : null, name: typeof c.name === "string" ? c.name : null };
  }
}

export const session = new SessionManager();
