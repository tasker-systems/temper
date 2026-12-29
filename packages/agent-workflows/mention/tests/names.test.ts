import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { forgetWorkspace, lookupNames, NAMES_TIMEOUT_MS } from "../agent/lib/names.js";

const AUTH_TEST = {
  ok: true,
  team: "Acme",
  team_id: "T1",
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

beforeEach(forgetWorkspace);
afterEach(() => {
  vi.useRealTimers();
});

describe("lookupNames", () => {
  it("names the user and the installed workspace", async () => {
    const s = slack({ "auth.test": AUTH_TEST, "users.info": USER });
    expect(await lookupNames(s, "U1", "T1")).toEqual({
      slack_user_name: "Dana",
      slack_workspace_name: "Acme",
      slack_workspace_host: "acme.slack.com",
    });
    expect(s.request).toHaveBeenCalledWith("users.info", { user: "U1" });
  });

  it("falls back to the real name, then the handle", async () => {
    const named = (user: unknown) =>
      lookupNames(slack({ "auth.test": { ok: false }, "users.info": { ok: true, user } }), "U1", "T1");
    expect(await named({ name: "dreed", profile: { display_name: "", real_name: "Dana Reed" } })).toEqual({
      slack_user_name: "Dana Reed",
    });
    expect(await named({ name: "dreed" })).toEqual({ slack_user_name: "dreed" });
  });

  // FAILS IF: an app installed without `users:read` loses the workspace too, or throws.
  it("leaves the user name out when Slack refuses the lookup", async () => {
    const s = slack({ "auth.test": AUTH_TEST, "users.info": { ok: false, error: "missing_scope" } });
    expect(await lookupNames(s, "U1", "T1")).toEqual({
      slack_workspace_name: "Acme",
      slack_workspace_host: "acme.slack.com",
    });
  });

  // FAILS IF: a user from another workspace, in a shared channel, is shown as belonging to ours.
  it("does not name our workspace beside a user of another one", async () => {
    const s = slack({ "auth.test": AUTH_TEST, "users.info": USER });
    expect(await lookupNames(s, "U1", "T2")).toEqual({ slack_user_name: "Dana" });
    expect(await lookupNames(s, "U1", undefined)).toEqual({ slack_user_name: "Dana" });
  });

  it("yields nothing, and does not throw, when both calls fail or answer nonsense", async () => {
    const down = new Error("network");
    expect(await lookupNames(slack({ "auth.test": down, "users.info": down }), "U1", "T1")).toEqual({});
    const odd = { "auth.test": { ok: true, team_id: "T1", url: "::" }, "users.info": { ok: true } };
    expect(await lookupNames(slack(odd), "U1", "T1")).toEqual({});
  });

  // FAILS IF: a slow Slack holds up the reply to a mention.
  it("gives up on a call that does not answer", async () => {
    vi.useFakeTimers();
    const names = lookupNames({ request: () => new Promise(() => {}) }, "U1", "T1");
    await vi.advanceTimersByTimeAsync(NAMES_TIMEOUT_MS);
    expect(await names).toEqual({});
  });

  it("asks for the workspace once per instance, and again after a failure", async () => {
    const s = slack({ "auth.test": { ok: false }, "users.info": USER });
    const authTests = () => s.request.mock.calls.filter(([op]) => op === "auth.test").length;
    await lookupNames(s, "U1", "T1");
    expect(authTests()).toBe(1);

    const up = slack({ "auth.test": AUTH_TEST, "users.info": USER });
    await lookupNames(up, "U1", "T1");
    await lookupNames(up, "U2", "T1");
    expect(up.request.mock.calls.filter(([op]) => op === "auth.test")).toHaveLength(1);
  });
});
