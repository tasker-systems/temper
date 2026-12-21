import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { type MockApi, startMockApi } from "@tasker-systems/temper-ts/testing";

/**
 * No request the steward or the auditor sends carries an Authorization header unless its token is a
 * non-empty string. A token source that produces anything else fails before the request, naming the
 * source and never the value.
 *
 * The M2M mint (temper-ts's ClientCredentials) and a static token (`requireEnv`) already refuse an
 * empty token where they read it. Vercel Connect does not: its `getToken` checks that the token is
 * a string, not that it is non-empty, so these tests drive the Connect strategy, with
 * `@vercel/connect` mocked to hand back what a misbehaving source could.
 */

const connectGetToken = vi.fn<(...args: unknown[]) => Promise<unknown>>();
vi.mock("@vercel/connect", () => ({ getToken: (...args: unknown[]) => connectGetToken(...args) }));

const eveConnectGetToken = vi.fn<(...args: unknown[]) => Promise<unknown>>();
vi.mock("@vercel/connect/eve", () => ({
  connect: (options: { connector: string }) => ({
    principalType: "app",
    getToken: (...args: unknown[]) => eveConnectGetToken(...args),
    vercelConnect: { connector: options.connector },
    evict: async () => {},
  }),
}));

/** A value a source must never echo: the tests assert no error message carries it. */
const SECRET = "s3cr3t-token-material";

/** Each way a source can fail to produce a usable token, with the shape the refusal names. */
const UNUSABLE: Array<[label: string, value: unknown, shape: RegExp]> = [
  ["an empty string", "", /got an empty string/],
  ["undefined", undefined, /got undefined/],
  ["null", null, /got null/],
  ["an array", [SECRET], /got an array/],
  // A naive `got ${token}` would print the secret: the refusal must name the shape alone.
  ["an object that stringifies to a secret", { toString: () => SECRET }, /got object/],
];

let api: MockApi | undefined;

beforeEach(() => {
  vi.resetModules();
  connectGetToken.mockReset();
  eveConnectGetToken.mockReset();
  for (const name of [
    "TEMPER_M2M_CLIENT_ID",
    "TEMPER_M2M_CLIENT_SECRET",
    "TEMPER_M2M_TOKEN_URL",
    "TEMPER_M2M_AUDIENCE",
    "TEMPER_CONNECT_CONNECTOR",
    "TEMPER_TOKEN",
    "TEMPER_AUDITOR_M2M_CLIENT_ID",
    "TEMPER_AUDITOR_TOKEN",
  ]) {
    delete process.env[name];
  }
});

afterEach(async () => {
  vi.unstubAllEnvs();
  await api?.close();
  api = undefined;
});

describe("temperFetch refuses a Connect token that is not a non-empty string", () => {
  // FAILS IF: fetchAs puts the first token on the wire without checking it.
  it.each(UNUSABLE)("before the first request, when Connect hands back %s", async (_label, value, shape) => {
    api = await startMockApi();
    process.env.TEMPER_CONNECT_CONNECTOR = "steward-connector";
    connectGetToken.mockResolvedValue(value);

    const { temperFetch } = await import("../agent/lib/temper-auth.js");
    const sent = temperFetch(api.url, { method: "GET" });

    await expect(sent).rejects.toThrow(TypeError);
    await expect(sent).rejects.toThrow(/TEMPER_CONNECT_CONNECTOR/);
    await expect(sent).rejects.toThrow(shape);
    await expect(sent).rejects.not.toThrow(SECRET);
    expect(api.bearers).toEqual([]);
  });

  // FAILS IF: the re-mint after a 401 is put on the wire without checking it.
  it.each(UNUSABLE)("before the retry, when the re-mint after a 401 hands back %s", async (_label, value, shape) => {
    api = await startMockApi({ rejectFirst: 1 });
    process.env.TEMPER_CONNECT_CONNECTOR = "steward-connector";
    connectGetToken.mockResolvedValueOnce("connect-token-1").mockResolvedValue(value);

    const { temperFetch } = await import("../agent/lib/temper-auth.js");
    const sent = temperFetch(api.url, { method: "GET" });

    await expect(sent).rejects.toThrow(TypeError);
    await expect(sent).rejects.toThrow(/TEMPER_CONNECT_CONNECTOR/);
    await expect(sent).rejects.toThrow(shape);
    expect(api.bearers).toEqual(["connect-token-1"]);
  });

  // FAILS IF: tokenResult() hands an unusable token to its caller. mintM2mToken reads it whatever
  // strategy the env selects, so it is reachable under Connect too.
  it("mintM2mToken refuses too", async () => {
    process.env.TEMPER_CONNECT_CONNECTOR = "steward-connector";
    connectGetToken.mockResolvedValue("");

    const { mintM2mToken } = await import("../agent/lib/temper-auth.js");

    await expect(mintM2mToken()).rejects.toThrow(/TEMPER_CONNECT_CONNECTOR .*got an empty string/);
  });

  // FAILS IF: temperToken, the schedules' imperative token, hands an unusable token to its caller.
  it("temperToken refuses too", async () => {
    process.env.TEMPER_CONNECT_CONNECTOR = "steward-connector";
    connectGetToken.mockResolvedValue("");

    const { temperToken } = await import("../agent/lib/temper-auth.js");

    await expect(temperToken()).rejects.toThrow(/TEMPER_CONNECT_CONNECTOR .*got an empty string/);
  });
});

describe("the steward's MCP connection refuses a Connect token that is not a non-empty string", () => {
  type Connection = { auth: { getToken: (input: unknown) => Promise<{ token: unknown }> } };

  // FAILS IF: the connection hands eve's `getToken` result through unchecked. eve writes
  // `Bearer ${token}` from it with no check of its own.
  it.each(UNUSABLE)("when Connect hands back %s", async (_label, value, shape) => {
    vi.stubEnv("TEMPER_MCP_URL", "https://temper.example.com/api/mcp");
    process.env.TEMPER_CONNECT_CONNECTOR = "steward-connector";
    eveConnectGetToken.mockResolvedValue({ token: value, expiresAt: Date.now() + 60_000 });

    const connection = (await import("../agent/connections/temper.js")).default as unknown as Connection;
    const got = connection.auth.getToken({ principal: { type: "app" }, connection: { url: "x" } });

    await expect(got).rejects.toThrow(TypeError);
    await expect(got).rejects.toThrow(/TEMPER_CONNECT_CONNECTOR/);
    await expect(got).rejects.toThrow(shape);
    await expect(got).rejects.not.toThrow(SECRET);
  });

  // The guard must not swallow a good token or the expiry eve refreshes against.
  it("passes a usable token through unchanged", async () => {
    vi.stubEnv("TEMPER_MCP_URL", "https://temper.example.com/api/mcp");
    process.env.TEMPER_CONNECT_CONNECTOR = "steward-connector";
    eveConnectGetToken.mockResolvedValue({ token: "connect-token-1", expiresAt: 1234 });

    const connection = (await import("../agent/connections/temper.js")).default as unknown as Connection;

    await expect(connection.auth.getToken({ principal: { type: "app" }, connection: { url: "x" } })).resolves.toEqual({
      token: "connect-token-1",
      expiresAt: 1234,
    });
  });
});

describe("a declared-but-empty static token is refused, naming the variable", () => {
  type Connection = { auth: { getToken: (input: unknown) => Promise<{ token: unknown }> } };

  // Already true before the Connect guard (requireEnv refuses ""); pinned so the static paths stay
  // covered by the same invariant.
  it.each([
    ["steward", "../agent/connections/temper.js", "TEMPER_TOKEN"],
    ["auditor", "../agent/subagents/auditor/connections/temper.js", "TEMPER_AUDITOR_TOKEN"],
  ])("%s connection", async (_label, path, name) => {
    vi.stubEnv("TEMPER_MCP_URL", "https://temper.example.com/api/mcp");
    vi.stubEnv(name, "");

    const connection = (await import(path)).default as Connection;

    await expect(connection.auth.getToken({ principal: { type: "app" }, connection: { url: "x" } })).rejects.toThrow(
      new RegExp(`^${name} is required`),
    );
  });

  it.each([
    ["temperFetch", "TEMPER_TOKEN"],
    ["auditorFetch", "TEMPER_AUDITOR_TOKEN"],
  ] as const)("%s", async (fn, name) => {
    api = await startMockApi();
    vi.stubEnv(name, "");

    const auth = await import("../agent/lib/temper-auth.js");

    await expect(auth[fn](api.url, { method: "GET" })).rejects.toThrow(new RegExp(`^${name} is required`));
    expect(api.bearers).toEqual([]);
  });
});

/**
 * Both MCP connections choose their `auth` by `machineCredentialSelected`, not by the client id
 * alone. A secret set without its client id must reach the mint and its refusal: keyed on the client
 * id, it would fall through to Connect or the static token, authenticating as something the
 * deployment did not mean.
 */
describe("a partial machine set is refused at the MCP connection too", () => {
  type Connection = { auth: { getToken: (input: unknown) => Promise<{ token: unknown }> } };

  it.each([
    [
      "steward",
      "../agent/connections/temper.js",
      { TEMPER_M2M_CLIENT_SECRET: SECRET, TEMPER_CONNECT_CONNECTOR: "steward-connector", TEMPER_TOKEN: "dev-token" },
      "TEMPER_M2M_CLIENT_ID",
    ],
    [
      "auditor",
      "../agent/subagents/auditor/connections/temper.js",
      { TEMPER_AUDITOR_M2M_CLIENT_SECRET: SECRET, TEMPER_AUDITOR_TOKEN: "auditor-dev-token" },
      "TEMPER_AUDITOR_M2M_CLIENT_ID",
    ],
  ] as const)("%s connection: a secret without the client id", async (_label, path, env, missing) => {
    vi.stubEnv("TEMPER_MCP_URL", "https://temper.example.com/api/mcp");
    for (const [name, value] of Object.entries(env)) {
      vi.stubEnv(name, value);
    }
    eveConnectGetToken.mockResolvedValue({ token: "connect-token" });

    const connection = (await import(path)).default as Connection;
    const got = connection.auth.getToken({ principal: { type: "app" }, connection: { url: "x" } });

    await expect(got).rejects.toThrow(missing);
    await expect(got).rejects.not.toThrow(SECRET);
    expect(eveConnectGetToken).not.toHaveBeenCalled();
  });
});
