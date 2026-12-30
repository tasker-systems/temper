import { neonConfig } from "@neondatabase/serverless";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { DB_CALL_LIMIT_MS, getDb } from "../../src/db.js";
import { logger } from "../../src/logger.js";
import { proxyToken, TOKEN_CALL_LIMIT_MS } from "../../src/oauth/auth0-proxy.js";
import {
  DEFAULT_REFRESH_REPLAY_GRACE_SECONDS,
  ROTATION_RETRY_AFTER_SECONDS,
} from "../../src/oauth/endpoints.js";
import { RECONCILE_DOOR, RESOLVE_DOOR, reconcileMemberships } from "../../src/oauth/reconcile.js";
import { classifyInternalCallFailure } from "../../src/oauth/reconcile-health.js";
import { resolvePrincipal } from "../../src/oauth/resolve.js";
import {
  type Answer,
  hang,
  type LocalServer,
  redirectTo,
  shortenLimits,
  stall,
  startServer,
  wait,
} from "../helpers/server.js";

/**
 * The limits and redirect refusals on the sign-in server's outgoing calls, against real sockets. The
 * limits run at a twentieth of their length.
 */
const FACTOR = 20;
const DB_LIMIT = DB_CALL_LIMIT_MS / FACTOR;

let server: LocalServer;
let elsewhere: LocalServer;
let asked: number[];

beforeEach(async () => {
  server = await startServer(hang);
  elsewhere = await startServer((_req, _body, res) => res.end("{}"));
  asked = shortenLimits(FACTOR);
  vi.spyOn(logger, "error").mockImplementation(() => undefined);
});

afterEach(async () => {
  vi.unstubAllEnvs();
  vi.restoreAllMocks();
  await server.close();
  await elsewhere.close();
});

/** What a call did, and that it let go of its connection. */
async function released(): Promise<void> {
  await vi.waitFor(async () => expect(await server.connections()).toBe(0));
}

describe("a database statement", () => {
  const defaultEndpoint = neonConfig.fetchEndpoint;
  const one: Answer = (_req, _body, res) =>
    res.end(JSON.stringify({ fields: [{ name: "n", dataTypeID: 23 }], rows: [["1"]] }));

  beforeEach(() => {
    vi.stubEnv("DATABASE_URL", "postgresql://user:pw@db.test/db");
    neonConfig.fetchEndpoint = () => server.origin;
  });

  afterEach(() => {
    neonConfig.fetchEndpoint = defaultEndpoint;
  });

  it.each([
    ["never answers", hang],
    ["stops part way through its answer", stall],
  ])("fails at the limit when the database %s, and closes its connection", async (_how, answer) => {
    server.answer = answer;
    const started = performance.now();
    await expect(getDb()`SELECT 1 AS n`).rejects.toThrow(/aborted due to timeout/);
    expect(performance.now() - started).toBeGreaterThanOrEqual(DB_LIMIT - 5);
    expect(asked).toEqual([DB_CALL_LIMIT_MS]);
    expect(server.requests, "it is sent once").toHaveLength(1);
    await released();
  });

  it("has the whole limit however old its client is", async () => {
    server.answer = async (...call) => {
      await wait(DB_LIMIT * 0.6);
      one(...call);
    };
    const db = getDb();
    const started = performance.now();
    for (let i = 0; i < 4; i += 1) {
      expect(await db`SELECT 1 AS n`).toEqual([{ n: 1 }]);
    }
    expect(performance.now() - started).toBeGreaterThan(DB_LIMIT * 2);
  });

  it("does not follow a redirect with the credentials", async () => {
    server.answer = redirectTo(elsewhere.origin);
    await expect(getDb()`SELECT 1 AS n`).rejects.toThrow();
    expect(server.requests[0]?.headers).toHaveProperty("neon-connection-string");
    expect(elsewhere.requests).toEqual([]);
  });

  it("gives up early enough that a client's retry falls inside the replay grace window", () => {
    // A second is left for the two trips between the client and this server.
    expect(DB_CALL_LIMIT_MS / 1000 + ROTATION_RETRY_AFTER_SECONDS + 1).toBeLessThanOrEqual(
      DEFAULT_REFRESH_REPLAY_GRACE_SECONDS,
    );
  });
});

describe("the token call to an external provider", () => {
  const refresh = () =>
    proxyToken(
      new Request("https://as.test/oauth/token", {
        method: "POST",
        body: new URLSearchParams({ grant_type: "refresh_token", refresh_token: "rt" }),
      }),
    );

  beforeEach(() => {
    vi.stubEnv("AUTH_ISSUER", `${server.origin}/`);
    vi.stubEnv("MCP_BASE_URL", "https://as.test");
  });

  it.each([
    ["never answers", hang],
    ["stops part way through its answer", stall],
    ["drops the connection", ((req) => req.socket.destroy()) as Answer],
  ])("answers temporarily_unavailable when the provider %s", async (_how, answer) => {
    server.answer = answer;
    const res = await refresh();
    expect(res.status).toBe(503);
    expect(res.headers.get("cache-control")).toBe("no-store");
    expect(await res.json()).toEqual({ error: "temporarily_unavailable" });
    expect(asked).toEqual([TOKEN_CALL_LIMIT_MS]);
    expect(server.requests, "it is sent once").toHaveLength(1);
    await released();
  });

  it("does not send the grant on to where a redirect points", async () => {
    server.answer = redirectTo(elsewhere.origin);
    const res = await refresh();
    expect(res.status).toBe(503);
    expect(elsewhere.requests).toEqual([]);
  });

  it("waits for a provider that is slow", async () => {
    server.answer = async (_req, _body, res) => {
      await wait((TOKEN_CALL_LIMIT_MS / FACTOR) * 0.7);
      res.end(JSON.stringify({ access_token: "at" }));
    };
    const res = await refresh();
    expect(res.status).toBe(200);
    expect(await res.json()).toEqual({ access_token: "at" });
  });
});

describe.each([
  [
    "resolve",
    () =>
      resolvePrincipal({ external_user_id: "u", email: "u@example.test", email_verified: true }),
  ],
  [
    "reconcile",
    () =>
      reconcileMemberships({
        provider: "saml:x",
        external_user_id: "u",
        email: "u@example.test",
        email_verified: true,
        idp_key: "x",
        groups: [],
      }),
  ],
])("the %s call to temper-api", (_name, call: () => Promise<unknown>) => {
  beforeEach(() => {
    vi.stubEnv("INTERNAL_RESOLVE_URL", `${server.origin}${RESOLVE_DOOR}`);
    vi.stubEnv("INTERNAL_RECONCILE_URL", `${server.origin}${RECONCILE_DOOR}`);
    vi.stubEnv("INTERNAL_RECONCILE_SECRET", "s3cr3t");
  });

  const failure = () =>
    call().then(
      () => "it succeeded",
      (err: unknown) => classifyInternalCallFailure(err),
    );

  it("does not follow a redirect, and says it was answered with one", async () => {
    server.answer = redirectTo(elsewhere.origin);
    expect(await failure()).toEqual({ cause: "endpoint_error", detail: "HTTP 307" });
    expect(elsewhere.requests).toEqual([]);
  });

  it("still fails as transport at its limit, or when nothing is listening", async () => {
    expect(await failure()).toEqual({ cause: "transport", detail: "TimeoutError" });
    await released();
    await server.close();
    expect(await failure()).toEqual({ cause: "transport", detail: "TypeError" });
  });
});
