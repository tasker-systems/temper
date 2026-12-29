import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { forgetNames, KEEP_MISS_MS, KEEP_MS, lookupNames, NAMES_TIMEOUT_MS } from "../agent/lib/names.js";

const AUTH_TEST = {
  ok: true,
  team: "Acme",
  url: "https://acme.slack.com/",
};
const USER = { ok: true, user: { name: "dreed", profile: { display_name: "Dana", real_name: "Dana Reed" } } };

function slack(answers: Record<string, unknown>) {
  return {
    request: vi.fn(async (operation: string, _body: unknown) => {
      const answer = answers[operation];
      if (answer instanceof Error) throw answer;
      return answer as { ok: boolean };
    }),
  };
}

beforeEach(forgetNames);
afterEach(() => {
  vi.useRealTimers();
});

describe("lookupNames", () => {
  it("names the user and the installed workspace", async () => {
    const s = slack({ "auth.test": AUTH_TEST, "users.info": USER });
    expect(await lookupNames(s, "U1")).toEqual({
      slack_user_name: "Dana",
      slack_workspace_name: "Acme",
      slack_workspace_host: "acme.slack.com",
    });
    expect(s.request).toHaveBeenCalledWith("users.info", { user: "U1" });
  });

  it("falls back to the real name, then the handle", async () => {
    const named = (user: unknown) => {
      forgetNames();
      return lookupNames(slack({ "auth.test": { ok: false }, "users.info": { ok: true, user } }), "U1");
    };
    expect(await named({ name: "dreed", profile: { display_name: "", real_name: "Dana Reed" } })).toEqual({
      slack_user_name: "Dana Reed",
    });
    expect(await named({ name: "dreed" })).toEqual({ slack_user_name: "dreed" });
  });

  // FAILS IF: an app installed without `users:read` loses the workspace too, or throws.
  it("leaves the user name out when Slack refuses the lookup", async () => {
    const s = slack({ "auth.test": AUTH_TEST, "users.info": { ok: false, error: "missing_scope" } });
    expect(await lookupNames(s, "U1")).toEqual({
      slack_workspace_name: "Acme",
      slack_workspace_host: "acme.slack.com",
    });
  });

  it("yields nothing, and does not throw, when both calls fail or answer nonsense", async () => {
    const down = new Error("network");
    expect(await lookupNames(slack({ "auth.test": down, "users.info": down }), "U1")).toEqual({});
    forgetNames();
    const odd = { "auth.test": { ok: true, url: "::" }, "users.info": { ok: true } };
    expect(await lookupNames(slack(odd), "U1")).toEqual({});
  });

  // FAILS IF: a slow Slack holds up the reply to a mention.
  it("gives up on a call that does not answer", async () => {
    vi.useFakeTimers();
    const names = lookupNames({ request: () => new Promise(() => {}) }, "U1");
    await vi.advanceTimersByTimeAsync(NAMES_TIMEOUT_MS);
    expect(await names).toEqual({});
  });

  // FAILS IF: one slow answer costs this user, or everyone on the instance, their next page's names.
  it("keeps an answer that came too late, and never keeps the wait as a refusal", async () => {
    vi.useFakeTimers();
    let answer: (user: { ok: boolean }) => void = () => {};
    const slow = {
      request: vi.fn((op: string, _body: unknown) =>
        op === "users.info"
          ? new Promise<{ ok: boolean }>((resolve) => (answer = resolve))
          : Promise.resolve(AUTH_TEST),
      ),
    };
    const first = lookupNames(slow, "U1");
    await vi.advanceTimersByTimeAsync(NAMES_TIMEOUT_MS);
    expect((await first).slack_user_name).toBeUndefined();

    answer(USER);
    await vi.advanceTimersByTimeAsync(0);
    expect((await lookupNames(slow, "U1")).slack_user_name).toBe("Dana");
    expect(slow.request.mock.calls.filter(([op]) => op === "users.info")).toHaveLength(1);
  });

  // FAILS IF: every mention pays for a lookup, or a refusal is asked for again each time.
  it("keeps answers and refusals, and asks again once they are stale", async () => {
    vi.useFakeTimers();
    const s = slack({ "auth.test": { ok: false }, "users.info": USER });
    const calls = (op: string) => s.request.mock.calls.filter(([o]) => o === op).length;
    await lookupNames(s, "U1");
    await lookupNames(s, "U1");
    expect([calls("users.info"), calls("auth.test")]).toEqual([1, 1]);

    vi.advanceTimersByTime(KEEP_MISS_MS);
    expect(await lookupNames(s, "U1")).toEqual({ slack_user_name: "Dana" });
    expect([calls("users.info"), calls("auth.test")]).toEqual([1, 2]);

    vi.advanceTimersByTime(KEEP_MS);
    await lookupNames(s, "U1");
    expect(calls("users.info")).toBe(2);
  });

  it("never answers for one user with another's name", async () => {
    await lookupNames(slack({ "auth.test": AUTH_TEST, "users.info": USER }), "U1");
    const other = slack({ "auth.test": AUTH_TEST, "users.info": { ok: true, user: { name: "eve" } } });
    expect((await lookupNames(other, "U2")).slack_user_name).toBe("eve");
  });
});
