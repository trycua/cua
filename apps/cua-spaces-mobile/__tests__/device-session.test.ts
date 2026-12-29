// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import { DeviceManager } from "../src/data/live/enroll";
import { RelayClient } from "../src/data/live/relay";
import { testSigner } from "./helpers/signer";

describe("the device session", () => {
  const manager = (answer: () => Promise<Response>) =>
    new DeviceManager(
      new RelayClient("https://relay.test", answer),
      async () => "tok",
      () => testSigner(),
      "Ada's iPhone",
      () => 1_700_000_000,
      "ios",
    );
  const body = (s: string) => new Response(JSON.stringify({ session: s, expires_at: 9_999_999_999 }));

  it("of the account that left is not the next one's", async () => {
    let n = 0;
    const m = manager(async () => body(`s${++n}`));
    expect(await m.session()).toBe("s1");
    m.reset();
    expect(await m.session()).toBe("s2");
  });

  it("is not kept when it arrives after the account left", async () => {
    let give!: (r: Response) => void;
    let n = 0;
    const m = manager(() => (++n === 1 ? new Promise((r) => (give = r)) : Promise.resolve(body("next"))));
    const late = m.session();
    await new Promise((r) => setTimeout(r, 0));
    m.reset();
    give(body("late"));
    expect(await late).toBeNull();
    expect(await m.session()).toBe("next");
  });

  it("tells a lost connection from a refusal", async () => {
    const lost = manager(async () => {
      throw new TypeError("Network request failed");
    });
    expect(await lost.check()).toMatchObject({ state: "refused", offline: true });
    const refused = manager(async () => new Response(JSON.stringify({ error: "removed" }), { status: 403 }));
    expect(await refused.check()).not.toHaveProperty("offline");
  });
});
