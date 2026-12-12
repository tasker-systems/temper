import { afterEach, beforeEach, describe, expect, it, type MockInstance, vi } from "vitest";

/** Everything the proxy reads. */
const ENV = {
  MCP_BASE_URL: "https://temperkb.io",
  AUTH_ISSUER: "https://tenant.auth0.com/",
  MCP_PROXY_SECRET: "a".repeat(48),
};

const EVENT = "oauth.authorize.redirect_census";

/**
 * Values a census line must never carry. Each is distinctive enough that finding it anywhere in
 * the raw line means it leaked, whichever field it leaked into.
 */
const SECRETS = {
  port: "19876",
  query: "querymarker",
  fragment: "fragmentmarker",
  state: "statemarker",
  code_challenge: "challengemarker",
  nonce: "noncemarker",
  login_hint: "hintmarker@example.com",
};

function authorizeRequest(redirectUri: string | null, extra: Record<string, string> = {}): Request {
  const url = new URL("https://temperkb.io/oauth/authorize");
  url.searchParams.set("client_id", "census-client-id");
  if (redirectUri !== null) url.searchParams.set("redirect_uri", redirectUri);
  url.searchParams.set("response_type", "code");
  url.searchParams.set("state", SECRETS.state);
  url.searchParams.set("code_challenge", SECRETS.code_challenge);
  url.searchParams.set("code_challenge_method", "S256");
  url.searchParams.set("nonce", SECRETS.nonce);
  url.searchParams.set("login_hint", SECRETS.login_hint);
  for (const [k, v] of Object.entries(extra)) url.searchParams.set(k, v);
  return new Request(url.toString(), {
    headers: { "user-agent": "census-agent/1.0", "x-forwarded-for": "203.0.113.7" },
  });
}

/** The raw census lines `console.info` received, in order. */
function censusLines(spy: MockInstance): string[] {
  return spy.mock.calls
    .map((args) => args[0])
    .filter((line): line is string => typeof line === "string" && line.includes(EVENT));
}

function onlyCensusRecord(spy: MockInstance): { raw: string; record: Record<string, unknown> } {
  const lines = censusLines(spy);
  expect(lines).toHaveLength(1);
  return { raw: lines[0], record: JSON.parse(lines[0]) };
}

function expectNoSecrets(raw: string): void {
  for (const value of [...Object.values(SECRETS), "census-agent", "203.0.113.7"]) {
    expect(raw).not.toContain(value);
  }
}

describe("authorize redirect census", () => {
  const saved: Record<string, string | undefined> = {};
  let info: MockInstance;

  beforeEach(() => {
    for (const [k, v] of Object.entries(ENV)) {
      saved[k] = process.env[k];
      process.env[k] = v;
    }
    saved.AS_ISSUER = process.env.AS_ISSUER;
    delete process.env.AS_ISSUER;
    vi.resetModules();
    // Inside the window unless a case moves the clock.
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(new Date("2026-12-15T12:00:00Z"));
    info = vi.spyOn(console, "info").mockImplementation(() => {});
  });

  afterEach(() => {
    info.mockRestore();
    vi.useRealTimers();
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    }
  });

  describe("a loopback redirect_uri", () => {
    it.each([
      ["127.0.0.1", "http://127.0.0.1"],
      ["localhost", "http://localhost"],
      ["[::1]", "http://[::1]"],
    ])("logs the %s host form and the path, with no port and no query", async (host, base) => {
      const { proxyAuthorize } = await import("../../src/oauth/auth0-proxy.js");
      const res = await proxyAuthorize(
        authorizeRequest(
          `${base}:${SECRETS.port}/mcp/oauth/callback?q=${SECRETS.query}#${SECRETS.fragment}`,
        ),
      );
      expect(res.status).toBe(302);

      const { raw, record } = onlyCensusRecord(info);
      expect(record).toEqual({
        event: EVENT,
        client_id: "census-client-id",
        loopback: true,
        host,
        path: "/mcp/oauth/callback",
      });
      expectNoSecrets(raw);
    });
  });

  describe("a non-loopback redirect_uri", () => {
    it("logs the origin, scheme and path, and no query", async () => {
      const { proxyAuthorize } = await import("../../src/oauth/auth0-proxy.js");
      const res = await proxyAuthorize(
        authorizeRequest(
          `https://claude.ai:443/api/mcp/auth_callback?q=${SECRETS.query}#${SECRETS.fragment}`,
        ),
      );
      expect(res.status).toBe(302);

      const { raw, record } = onlyCensusRecord(info);
      expect(record).toEqual({
        event: EVENT,
        client_id: "census-client-id",
        loopback: false,
        host: "https://claude.ai",
        scheme: "https",
        path: "/api/mcp/auth_callback",
      });
      expectNoSecrets(raw);
    });

    it.each([
      [
        "a non-default port",
        "https://app.example.com:8443/cb",
        "https://app.example.com:8443",
        "https",
      ],
      [
        "a custom scheme",
        "cursor://anysphere.cursor-retrieval/oauth/callback",
        "cursor://anysphere.cursor-retrieval",
        "cursor",
      ],
      ["userinfo", "https://someone:pw@app.example.com/cb", "https://app.example.com", "https"],
      [
        "a loopback host under https",
        `https://localhost:${SECRETS.port}/cb`,
        "https://localhost",
        "https",
      ],
    ])("keeps the host form for %s", async (_label, redirectUri, host, scheme) => {
      const { redirectCensusRecord } = await import("../../src/oauth/auth0-proxy.js");
      const params = new URLSearchParams({ client_id: "c", redirect_uri: redirectUri });
      const record = redirectCensusRecord(params, Date.now());
      expect(record).toMatchObject({ loopback: false, host, scheme });
      expect(JSON.stringify(record)).not.toContain(SECRETS.port);
      expect(JSON.stringify(record)).not.toContain("someone");
    });
  });

  describe("an unparseable redirect_uri", () => {
    it("logs unparseable and nothing else from it, and the request is still refused", async () => {
      const { proxyAuthorize } = await import("../../src/oauth/auth0-proxy.js");
      const res = await proxyAuthorize(authorizeRequest(`not a url ${SECRETS.query}`));
      expect(res.status).toBe(400);

      const { raw, record } = onlyCensusRecord(info);
      expect(record).toEqual({ event: EVENT, client_id: "census-client-id", unparseable: true });
      expectNoSecrets(raw);
    });

    it("logs an absent redirect_uri as unparseable", async () => {
      const { proxyAuthorize } = await import("../../src/oauth/auth0-proxy.js");
      const res = await proxyAuthorize(authorizeRequest(null));
      expect(res.status).toBe(400);

      const { record } = onlyCensusRecord(info);
      expect(record).toEqual({ event: EVENT, client_id: "census-client-id", unparseable: true });
    });
  });

  describe("the census window", () => {
    it("logs at the last millisecond of the window and not at its end", async () => {
      const { proxyAuthorize, REDIRECT_CENSUS_WINDOW_END_MS } = await import(
        "../../src/oauth/auth0-proxy.js"
      );

      vi.setSystemTime(REDIRECT_CENSUS_WINDOW_END_MS - 1);
      await proxyAuthorize(authorizeRequest("https://claude.ai/api/mcp/auth_callback"));
      expect(censusLines(info)).toHaveLength(1);

      info.mockClear();
      vi.setSystemTime(REDIRECT_CENSUS_WINDOW_END_MS);
      const res = await proxyAuthorize(authorizeRequest("http://127.0.0.1:19876/cb"));
      expect(res.status).toBe(302);
      expect(info).not.toHaveBeenCalled();
    });

    it("emits nothing for any request after the window", async () => {
      const { proxyAuthorize } = await import("../../src/oauth/auth0-proxy.js");
      vi.setSystemTime(new Date("2027-06-01T00:00:00Z"));
      for (const uri of ["https://claude.ai/cb", "http://localhost:1/cb", "not a url", null]) {
        await proxyAuthorize(authorizeRequest(uri));
      }
      expect(info).not.toHaveBeenCalled();
    });

    it("closes on 2027-02-01 UTC", async () => {
      const { REDIRECT_CENSUS_WINDOW_END_MS } = await import("../../src/oauth/auth0-proxy.js");
      expect(new Date(REDIRECT_CENSUS_WINDOW_END_MS).toISOString()).toBe(
        "2027-02-01T00:00:00.000Z",
      );
    });
  });

  describe("the authorize response", () => {
    /** The response with the census emitting, and again with the window closed. */
    async function withAndWithoutCensus(
      redirectUri: string,
    ): Promise<{ on: Response; off: Response }> {
      const { proxyAuthorize, REDIRECT_CENSUS_WINDOW_END_MS } = await import(
        "../../src/oauth/auth0-proxy.js"
      );
      const on = await proxyAuthorize(authorizeRequest(redirectUri));
      expect(censusLines(info)).toHaveLength(1);
      vi.setSystemTime(REDIRECT_CENSUS_WINDOW_END_MS);
      const off = await proxyAuthorize(authorizeRequest(redirectUri));
      expect(censusLines(info)).toHaveLength(1);
      return { on, off };
    }

    it("is identical with and without the census for a pass-through", async () => {
      const { on, off } = await withAndWithoutCensus("https://claude.ai/api/mcp/auth_callback");
      expect(on.status).toBe(off.status);
      expect(on.headers.get("location")).toBe(off.headers.get("location"));
      expect(await on.text()).toBe(await off.text());
    });

    it("is identical with and without the census for a loopback flow, up to the random state seal", async () => {
      const { on, off } = await withAndWithoutCensus(`http://127.0.0.1:${SECRETS.port}/cb`);
      expect(on.status).toBe(off.status);
      const strip = (r: Response) => {
        const loc = new URL(r.headers.get("location") as string);
        loc.searchParams.delete("state");
        return loc.toString();
      };
      expect(strip(on)).toBe(strip(off));
    });

    it("is unchanged for every outcome when the log call throws", async () => {
      const { proxyAuthorize } = await import("../../src/oauth/auth0-proxy.js");
      info.mockImplementation(() => {
        throw new Error("log sink down");
      });

      const passThrough = await proxyAuthorize(
        authorizeRequest("https://claude.ai/api/mcp/auth_callback"),
      );
      expect(passThrough.status).toBe(302);
      expect(new URL(passThrough.headers.get("location") as string).searchParams.get("state")).toBe(
        SECRETS.state,
      );

      const loopback = await proxyAuthorize(authorizeRequest("http://127.0.0.1:1/cb"));
      expect(loopback.status).toBe(302);

      const refused = await proxyAuthorize(authorizeRequest("not a url"));
      expect(refused.status).toBe(400);

      expect(info).toHaveBeenCalledTimes(3);
    });
  });
});
