import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { type MockApi, type MockIssuer, startMockApi, startMockIssuer } from "@tasker-systems/temper-ts/testing";

let issuer: MockIssuer | undefined;
let api: MockApi | undefined;

beforeEach(() => {
  vi.resetModules();
  delete process.env.TEMPER_M2M_CLIENT_ID;
  delete process.env.TEMPER_M2M_CLIENT_SECRET;
  delete process.env.TEMPER_M2M_TOKEN_URL;
  delete process.env.TEMPER_M2M_AUDIENCE;
  delete process.env.TEMPER_CONNECT_CONNECTOR;
  delete process.env.TEMPER_TOKEN;
});

afterEach(async () => {
  await issuer?.close();
  await api?.close();
  issuer = undefined;
  api = undefined;
});

describe("temper-auth env composition", () => {
  it("omits the audience when TEMPER_M2M_AUDIENCE is unset — a tmpr_ credential must be able to", async () => {
    issuer = await startMockIssuer({ flavor: "temper-as", clientId: "tmpr_a", clientSecret: "s3cr3t" });
    process.env.TEMPER_M2M_CLIENT_ID = "tmpr_a";
    process.env.TEMPER_M2M_CLIENT_SECRET = "s3cr3t";
    process.env.TEMPER_M2M_TOKEN_URL = issuer.url;

    const { temperToken } = await import("../agent/lib/temper-auth.js");

    expect(await temperToken()).toBe("temper-as-token-1");
    expect(issuer.requests[0]?.params.audience).toBeUndefined();
  });

  it("sends the audience when TEMPER_M2M_AUDIENCE is set — Auth0 requires it", async () => {
    issuer = await startMockIssuer({
      flavor: "auth0",
      clientId: "auth0_a",
      clientSecret: "s3cr3t",
      audience: "https://temperkb.io/api",
    });
    process.env.TEMPER_M2M_CLIENT_ID = "auth0_a";
    process.env.TEMPER_M2M_CLIENT_SECRET = "s3cr3t";
    process.env.TEMPER_M2M_TOKEN_URL = issuer.url;
    process.env.TEMPER_M2M_AUDIENCE = "https://temperkb.io/api";

    const { temperToken } = await import("../agent/lib/temper-auth.js");

    expect(await temperToken()).toBe("auth0-token-1");
    expect(issuer.requests[0]?.params.audience).toBe("https://temperkb.io/api");
  });

  it("mintM2mToken reports an absolute expiry, which is what eve refreshes against", async () => {
    issuer = await startMockIssuer({
      flavor: "temper-as",
      clientId: "tmpr_a",
      clientSecret: "s3cr3t",
      expiresInSeconds: 900,
    });
    process.env.TEMPER_M2M_CLIENT_ID = "tmpr_a";
    process.env.TEMPER_M2M_CLIENT_SECRET = "s3cr3t";
    process.env.TEMPER_M2M_TOKEN_URL = issuer.url;

    const { mintM2mToken } = await import("../agent/lib/temper-auth.js");
    const before = Date.now();
    const result = await mintM2mToken();

    expect(result.token).toBe("temper-as-token-1");
    expect(result.expiresAt).toBeGreaterThanOrEqual(before + 900_000);
  });

  it("falls back to the static TEMPER_TOKEN when no machine identity is configured", async () => {
    process.env.TEMPER_TOKEN = "dev-token";

    const { temperToken } = await import("../agent/lib/temper-auth.js");

    expect(await temperToken()).toBe("dev-token");
  });
});

describe("temperFetch", () => {
  it("re-mints ONCE on a 401 and retries with the fresh token", async () => {
    issuer = await startMockIssuer({ flavor: "temper-as", clientId: "tmpr_a", clientSecret: "s3cr3t" });
    api = await startMockApi({ rejectFirst: 1 });
    process.env.TEMPER_M2M_CLIENT_ID = "tmpr_a";
    process.env.TEMPER_M2M_CLIENT_SECRET = "s3cr3t";
    process.env.TEMPER_M2M_TOKEN_URL = issuer.url;

    const { temperFetch } = await import("../agent/lib/temper-auth.js");
    const res = await temperFetch(api.url, { method: "POST", body: "{}" });

    expect(res.status).toBe(200);
    // The retry must carry a DIFFERENT token. Replaying the dead one would 401 again — and a test
    // that only asserted "two requests" would pass even then.
    expect(api.bearers).toEqual(["temper-as-token-1", "temper-as-token-2"]);
    expect(issuer.requests).toHaveLength(2);
  });

  it("gives up after ONE re-mint — a persistent 401 is a real authz failure, not an expiry", async () => {
    issuer = await startMockIssuer({ flavor: "temper-as", clientId: "tmpr_a", clientSecret: "s3cr3t" });
    api = await startMockApi({ rejectFirst: 99 });
    process.env.TEMPER_M2M_CLIENT_ID = "tmpr_a";
    process.env.TEMPER_M2M_CLIENT_SECRET = "s3cr3t";
    process.env.TEMPER_M2M_TOKEN_URL = issuer.url;

    const { temperFetch } = await import("../agent/lib/temper-auth.js");
    const res = await temperFetch(api.url, { method: "POST", body: "{}" });

    expect(res.status).toBe(401);
    expect(api.bearers).toHaveLength(2);
  });

  // Under `eve dev` the credential is a static TEMPER_TOKEN, which cannot mint. Calling refresh() on
  // it throws "BearerToken cannot refresh" — which would REPLACE temper's real 401 (expired token,
  // missing reach) with a message about our own plumbing, on the one path a human actually reads.
  it("returns the 401 untouched when the credential cannot mint", async () => {
    api = await startMockApi({ rejectFirst: 99 });
    process.env.TEMPER_TOKEN = "dev-token";

    const { temperFetch } = await import("../agent/lib/temper-auth.js");
    const res = await temperFetch(api.url, { method: "GET" });

    expect(res.status).toBe(401);
    expect(await res.json()).toEqual({ error: "unauthorized" });
    // One attempt, and no second one carrying the same dead token.
    expect(api.bearers).toEqual(["dev-token"]);
  });

  it("does not re-mint on a 200 — the happy path mints exactly once", async () => {
    issuer = await startMockIssuer({ flavor: "temper-as", clientId: "tmpr_a", clientSecret: "s3cr3t" });
    api = await startMockApi();
    process.env.TEMPER_M2M_CLIENT_ID = "tmpr_a";
    process.env.TEMPER_M2M_CLIENT_SECRET = "s3cr3t";
    process.env.TEMPER_M2M_TOKEN_URL = issuer.url;

    const { temperFetch } = await import("../agent/lib/temper-auth.js");
    const res = await temperFetch(api.url, { method: "GET" });

    expect(res.status).toBe(200);
    expect(issuer.requests).toHaveLength(1);
  });
});

/**
 * Any variable of a principal's machine set present means the whole set is required. Before, only the
 * client id selected the mint, so a secret or token URL set without it was silently ignored and the
 * selection fell through to Connect or the static token: a deployment that meant to run as a machine
 * principal authenticated as something else. Each test passes its own env mapping.
 */
describe("a partial machine set is refused, never skipped past", () => {
  const SECRET = "s3cr3t-VALUE-that-must-never-appear";
  const FALLBACKS = { TEMPER_CONNECT_CONNECTOR: "steward-connector", TEMPER_TOKEN: "dev-token" };

  async function refusal(names: "steward" | "auditor", env: Record<string, string>): Promise<Error> {
    const mod = await import("../agent/lib/temper-auth.js");
    const set = names === "steward" ? mod.STEWARD_CREDENTIALS : mod.AUDITOR_CREDENTIALS;
    try {
      mod.selectCredentials(set, env);
    } catch (err) {
      return err as Error;
    }
    throw new Error("selectCredentials chose a credential where a refusal was expected");
  }

  it("the steward's secret without its client id is refused, though Connect and TEMPER_TOKEN could serve", async () => {
    const err = await refusal("steward", { ...FALLBACKS, TEMPER_M2M_CLIENT_SECRET: SECRET });

    expect(err.message).toContain("TEMPER_M2M_CLIENT_ID");
    expect(err.message).toContain("TEMPER_M2M_TOKEN_URL");
    expect(err.message).not.toContain(SECRET);
    expect(String(err)).not.toContain(SECRET);
  });

  it("the steward's token URL without its client id is refused", async () => {
    const err = await refusal("steward", {
      ...FALLBACKS,
      TEMPER_M2M_TOKEN_URL: "https://issuer.example/oauth/token",
    });

    expect(err.message).toContain("TEMPER_M2M_CLIENT_ID");
    expect(err.message).toContain("TEMPER_M2M_CLIENT_SECRET");
  });

  it("the steward's audience alone is a partial set", async () => {
    const err = await refusal("steward", { ...FALLBACKS, TEMPER_M2M_AUDIENCE: "https://temperkb.io/api" });

    expect(err.message).toContain("TEMPER_M2M_CLIENT_ID");
    expect(err.message).toContain("TEMPER_M2M_CLIENT_SECRET");
    expect(err.message).toContain("TEMPER_M2M_TOKEN_URL");
  });

  it("the auditor's secret without its client id is refused, though TEMPER_AUDITOR_TOKEN could serve", async () => {
    const err = await refusal("auditor", {
      TEMPER_AUDITOR_TOKEN: "auditor-dev-token",
      TEMPER_AUDITOR_M2M_CLIENT_SECRET: SECRET,
    });

    expect(err.message).toContain("TEMPER_AUDITOR_M2M_CLIENT_ID");
    expect(err.message).toContain("TEMPER_AUDITOR_M2M_TOKEN_URL");
    expect(err.message).not.toContain(SECRET);
    expect(String(err)).not.toContain(SECRET);
  });

  it("the auditor's token URL without its client id is refused", async () => {
    const err = await refusal("auditor", {
      TEMPER_AUDITOR_TOKEN: "auditor-dev-token",
      TEMPER_AUDITOR_M2M_TOKEN_URL: "https://issuer.example/oauth/token",
    });

    expect(err.message).toContain("TEMPER_AUDITOR_M2M_CLIENT_ID");
    expect(err.message).toContain("TEMPER_AUDITOR_M2M_CLIENT_SECRET");
  });

  it("a partial auditor set reads as configured, so its tick fails loudly instead of skipping", async () => {
    const { credentialConfigured, machineCredentialSelected, AUDITOR_CREDENTIALS } = await import(
      "../agent/lib/temper-auth.js"
    );
    const env = { TEMPER_AUDITOR_M2M_CLIENT_SECRET: SECRET };

    expect(credentialConfigured(AUDITOR_CREDENTIALS, env)).toBe(true);
    expect(machineCredentialSelected(AUDITOR_CREDENTIALS, env)).toBe(true);
  });

  it("a partial steward set selects the mint for the MCP connection, whose mint then refuses", async () => {
    const { machineCredentialSelected, STEWARD_CREDENTIALS } = await import("../agent/lib/temper-auth.js");

    expect(machineCredentialSelected(STEWARD_CREDENTIALS, { ...FALLBACKS, TEMPER_M2M_CLIENT_SECRET: SECRET })).toBe(
      true,
    );
    expect(machineCredentialSelected(STEWARD_CREDENTIALS, FALLBACKS)).toBe(false);
  });
});

describe("the steward's precedence is unchanged: M2M, then Connect, then TEMPER_TOKEN", () => {
  const M2M = {
    TEMPER_M2M_CLIENT_ID: "tmpr_a",
    TEMPER_M2M_CLIENT_SECRET: "s3cr3t",
    TEMPER_M2M_TOKEN_URL: "https://issuer.example/oauth/token",
  };

  it("a complete machine set wins over Connect and TEMPER_TOKEN", async () => {
    const { selectCredentials, STEWARD_CREDENTIALS } = await import("../agent/lib/temper-auth.js");
    const { source } = selectCredentials(STEWARD_CREDENTIALS, {
      ...M2M,
      TEMPER_CONNECT_CONNECTOR: "steward-connector",
      TEMPER_TOKEN: "dev-token",
    });

    expect(source).toContain("client-credentials");
  });

  it("with no machine variable, Connect wins over TEMPER_TOKEN", async () => {
    const { connectSource, selectCredentials, STEWARD_CREDENTIALS } = await import("../agent/lib/temper-auth.js");
    const { source } = selectCredentials(STEWARD_CREDENTIALS, {
      TEMPER_CONNECT_CONNECTOR: "steward-connector",
      TEMPER_TOKEN: "dev-token",
    });

    expect(source).toBe(connectSource("TEMPER_CONNECT_CONNECTOR"));
  });

  it("TEMPER_TOKEN alone is the static token", async () => {
    const { selectCredentials, STEWARD_CREDENTIALS } = await import("../agent/lib/temper-auth.js");
    const { source } = selectCredentials(STEWARD_CREDENTIALS, { TEMPER_TOKEN: "dev-token" });

    expect(source).toBe("TEMPER_TOKEN");
  });

  it("the auditor never selects Connect, even with a connector in the env", async () => {
    const { selectCredentials, AUDITOR_CREDENTIALS } = await import("../agent/lib/temper-auth.js");
    const { source } = selectCredentials(AUDITOR_CREDENTIALS, {
      TEMPER_CONNECT_CONNECTOR: "steward-connector",
      TEMPER_AUDITOR_TOKEN: "auditor-dev-token",
    });

    expect(source).toBe("TEMPER_AUDITOR_TOKEN");
  });
});
