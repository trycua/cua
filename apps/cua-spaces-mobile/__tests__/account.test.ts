// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import type { EnrollState } from "../src/data/live/enroll";
import { settleAccount } from "../src/state/account";
import { memoryKv, testStore } from "./helpers/store";

const ok: EnrollState = { state: "enrolled" };
const offline: EnrollState = { state: "refused", message: "Network request failed", offline: true };

const setup = (check: EnrollState, enroll: EnrollState = ok) => {
  const store = testStore(memoryKv());
  const device = { check: jest.fn(async () => check), enroll: jest.fn(async () => enroll) };
  const forgetRegistration = jest.fn();
  return { store, device, forgetRegistration, run: (subject: string | null) => settleAccount({ subject, device, store, forgetRegistration }) };
};

describe("whose data is on this phone", () => {
  it("another account finds nothing of the one before", async () => {
    const s = setup(ok);
    await s.run("ada");
    await s.store.set("outbox", "Ada's unsent message");
    expect(await s.run("ben")).toEqual(ok);
    expect(await s.store.get("outbox")).toBeNull();
    expect(s.forgetRegistration).toHaveBeenCalled();
  });

  it("the same account keeps what it had", async () => {
    const s = setup(ok);
    await s.run("ada");
    await s.store.set("outbox", "Ada's unsent message");
    s.forgetRegistration.mockClear();
    await s.run("ada");
    expect(await s.store.get("outbox")).toBe("Ada's unsent message");
    expect(s.forgetRegistration).not.toHaveBeenCalled();
  });

  it("opens without a connection only for the account that was here", async () => {
    const s = setup(offline);
    await s.store.set("owner", "ada");
    expect(await s.run("ada")).toEqual(ok);
    expect(await s.run("ben")).toEqual(offline);
    expect(s.device.enroll).not.toHaveBeenCalled();
  });

  it("a phone the relay refuses is not let in by what is saved", async () => {
    const no: EnrollState = { state: "refused", message: "This phone was removed." };
    const s = setup(no, no);
    await s.store.set("owner", "ada");
    expect(await s.run("ada")).toEqual(no);
  });

  it("throws nothing away while it cannot tell whose it is", async () => {
    jest.useFakeTimers();
    const s = setup(ok);
    const clear = jest.spyOn(s.store, "clear");
    s.store.get = async () => {
      throw new Error("the Keychain is locked");
    };
    const r = s.run("ada");
    await jest.advanceTimersByTimeAsync(20_000);
    expect(await r).toMatchObject({ state: "refused" });
    expect(clear).not.toHaveBeenCalled();
    jest.useRealTimers();
  });
});

describe("an account that leaves while it is being settled", () => {
  it("wipes, forgets and registers nothing from then on: all of it is the next account's", async () => {
    for (const leaveAt of ["read", "check"] as const) {
      const s = setup({ state: "pending", code: null, expiresAt: null });
      await s.store.set("owner", "ada");
      const clear = jest.spyOn(s.store, "clear");
      if (leaveAt === "read") s.store.close();
      else
        s.device.check.mockImplementation(async () => {
          s.store.close();
          return { state: "pending", code: null, expiresAt: null };
        });
      expect(await s.run("ada")).toEqual({ state: "refused", message: "Signed out." });
      expect(clear).not.toHaveBeenCalled();
      expect(s.forgetRegistration).not.toHaveBeenCalled();
      expect(s.device.enroll).not.toHaveBeenCalled();
    }
  });
});
