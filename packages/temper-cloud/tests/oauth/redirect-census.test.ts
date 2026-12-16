import { afterEach, beforeEach, describe, expect, it, type MockInstance, vi } from "vitest";

/** Everything the proxy reads. */
const ENV = {
  MCP_BASE_URL: "https://temperkb.io",
  AUTH_ISSUER: "https://tenant.auth0.com/",
  MCP_PROXY_SECRET: "a".repeat(48),
};

const AUTHORIZE_EVENT = "oauth.authorize.redirect_census";
const TOKEN_EVENT = "oauth.token.redirect_census";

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
  code: "codemarker",
  code_verifier: "verifiermarker",
};

const LEAKS = [...Object.values(SECRETS), "census-agent", "203.0.113.7"];

function authorizeRequest(redirectUri: string | null, clientId = "census-client-id"): Request {
  const url = new URL("https://temperkb.io/oauth/authorize");
  url.searchParams.set("client_id", clientId);
  if (redirectUri !== null) url.searchParams.set("redirect_uri", redirectUri);
  url.searchParams.set("response_type", "code");
  url.searchParams.set("state", SECRETS.state);
  url.searchParams.set("code_challenge", SECRETS.code_challenge);
  url.searchParams.set("code_challenge_method", "S256");
  url.searchParams.set("nonce", SECRETS.nonce);
  url.searchParams.set("login_hint", SECRETS.login_hint);
  return new Request(url.toString(), {
    headers: { "user-agent": "census-agent/1.0", "x-forwarded-for": "203.0.113.7" },
  });
}

function tokenRequest(fields: Record<string, string>): Request {
  return new Request("https://temperkb.io/oauth/token", {
    method: "POST",
    headers: {
      "content-type": "application/x-www-form-urlencoded",
      "user-agent": "census-agent/1.0",
      "x-forwarded-for": "203.0.113.7",
    },
    body: new URLSearchParams(fields).toString(),
  });
}

function codeExchange(redirectUri: string): Request {
  return tokenRequest({
    grant_type: "authorization_code",
    client_id: "census-client-id",
    code: SECRETS.code,
    code_verifier: SECRETS.code_verifier,
    redirect_uri: redirectUri,
  });
}

/** The raw lines `console.info` received for `event`, in order. */
function censusLines(spy: MockInstance, event = AUTHORIZE_EVENT): string[] {
  return spy.mock.calls
    .map((args) => args[0])
    .filter((line): line is string => typeof line === "string" && line.includes(`"${event}"`));
}

function onlyCensusRecord(
  spy: MockInstance,
  event = AUTHORIZE_EVENT,
): { raw: string; record: Record<string, unknown> } {
  const lines = censusLines(spy, event);
  expect(lines).toHaveLength(1);
  return { raw: lines[0], record: JSON.parse(lines[0]) };
}

function expectNoLeaks(raw: string, extra: string[] = []): void {
  for (const value of [...LEAKS, ...extra]) expect(raw).not.toContain(value);
}

/** Everything a client sees of a response. */
async function observable(res: Response) {
  return { status: res.status, headers: [...res.headers], body: await res.text() };
}

describe("redirect census", () => {
  const saved: Record<string, string | undefined> = {};
  const origFetch = globalThis.fetch;
  let info: MockInstance;
  let auth0Status: number;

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
    auth0Status = 200;
    globalThis.fetch = (async () =>
      new Response(JSON.stringify({ access_token: "accesstokenmarker" }), {
        status: auth0Status,
        headers: { "content-type": "application/json" },
      })) as typeof fetch;
  });

  afterEach(() => {
    globalThis.fetch = origFetch;
    info.mockRestore();
    vi.useRealTimers();
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    }
  });

  describe("the authorize line", () => {
    it.each([
      ["127.0.0.1", "http://127.0.0.1"],
      ["localhost", "http://localhost"],
      ["[::1]", "http://[::1]"],
    ])(
      "logs the %s host form and the path of a loopback redirect_uri, with no port and no query",
      async (host, base) => {
        const { proxyAuthorize } = await import("../../src/oauth/auth0-proxy.js");
        const res = await proxyAuthorize(
          authorizeRequest(
            `${base}:${SECRETS.port}/mcp/oauth/callback?q=${SECRETS.query}#${SECRETS.fragment}`,
          ),
        );
        expect(res.status).toBe(302);

        const { raw, record } = onlyCensusRecord(info);
        expect(record).toEqual({
          event: AUTHORIZE_EVENT,
          client_id: "census-client-id",
          loopback: true,
          host,
          path: "/mcp/oauth/callback",
          outcome: "redirected",
        });
        expectNoLeaks(raw);
      },
    );

    it("logs the origin, scheme and path of a non-loopback redirect_uri, and no query", async () => {
      const { proxyAuthorize } = await import("../../src/oauth/auth0-proxy.js");
      const res = await proxyAuthorize(
        authorizeRequest(
          `https://claude.ai:443/api/mcp/auth_callback?q=${SECRETS.query}#${SECRETS.fragment}`,
        ),
      );
      expect(res.status).toBe(302);

      const { raw, record } = onlyCensusRecord(info);
      expect(record).toEqual({
        event: AUTHORIZE_EVENT,
        client_id: "census-client-id",
        loopback: false,
        host: "https://claude.ai",
        scheme: "https",
        path: "/api/mcp/auth_callback",
        outcome: "redirected",
      });
      expectNoLeaks(raw);
    });

    it.each([
      ["an unparseable redirect_uri", `not a url ${SECRETS.query}`, "invalid_redirect_uri"],
      ["an absent redirect_uri", null, "invalid_redirect_uri"],
    ])("reports %s as unparseable and refused", async (_label, redirectUri, refusal) => {
      const { proxyAuthorize } = await import("../../src/oauth/auth0-proxy.js");
      const res = await proxyAuthorize(authorizeRequest(redirectUri));
      expect(res.status).toBe(400);

      const { raw, record } = onlyCensusRecord(info);
      expect(record).toEqual({
        event: AUTHORIZE_EVENT,
        client_id: "census-client-id",
        unparseable: true,
        outcome: "refused",
        refusal,
      });
      expectNoLeaks(raw);
    });

    it("reports a missing state as refused, with the redirect_uri's shape", async () => {
      const { proxyAuthorize } = await import("../../src/oauth/auth0-proxy.js");
      const url = new URL("https://temperkb.io/oauth/authorize");
      url.searchParams.set("client_id", "census-client-id");
      url.searchParams.set("redirect_uri", "https://claude.ai/api/mcp/auth_callback");
      const res = await proxyAuthorize(new Request(url.toString()));
      expect(res.status).toBe(400);

      const { record } = onlyCensusRecord(info);
      expect(record).toMatchObject({
        loopback: false,
        path: "/api/mcp/auth_callback",
        outcome: "refused",
        refusal: "missing_state",
      });
    });

    it("reports a loopback flow with no proxy secret as refused", async () => {
      delete process.env.MCP_PROXY_SECRET;
      const { proxyAuthorize } = await import("../../src/oauth/auth0-proxy.js");
      const res = await proxyAuthorize(authorizeRequest(`http://127.0.0.1:${SECRETS.port}/cb`));
      expect(res.status).toBe(503);

      const { raw, record } = onlyCensusRecord(info);
      expect(record).toMatchObject({
        loopback: true,
        host: "127.0.0.1",
        outcome: "refused",
        refusal: "proxy_secret_unavailable",
      });
      expectNoLeaks(raw);
    });
  });

  describe("the census fields", () => {
    it.each([
      [
        "a non-default port",
        "https://app.example.com:8443/cb",
        "https://app.example.com:8443",
        "https",
      ],
      [
        "a custom scheme",
        "cursor://anysphere.cursor-retrieval/cb",
        "cursor://anysphere.cursor-retrieval",
        "cursor",
      ],
      ["userinfo", "https://someone:pw@app.example.com/cb", "https://app.example.com", "https"],
      [
        "a loopback name under https",
        `https://localhost:${SECRETS.port}/cb`,
        "https://localhost",
        "https",
      ],
      [
        "a fully qualified localhost",
        `http://localhost.:${SECRETS.port}/cb`,
        "http://localhost.",
        "http",
      ],
      [
        "a localhost subdomain",
        `http://foo.localhost:${SECRETS.port}/cb`,
        "http://foo.localhost",
        "http",
      ],
      [
        "an IPv4-mapped loopback",
        `http://[::ffff:127.0.0.1]:${SECRETS.port}/cb`,
        "http://[::ffff:7f00:1]",
        "http",
      ],
      ["another 127/8 address", `http://127.0.0.2:${SECRETS.port}/cb`, "http://127.0.0.2", "http"],
    ])("keeps the host form for %s", async (_label, redirectUri, host, scheme) => {
      const { redirectCensusFields } = await import("../../src/oauth/auth0-proxy.js");
      const fields = redirectCensusFields("c", redirectUri);
      expect(fields).toEqual({ client_id: "c", loopback: false, host, scheme, path: "/cb" });
      expectNoLeaks(JSON.stringify(fields), ["someone"]);
    });

    it.each([
      ["mailto:alice@example.com", "mailto", "alice"],
      [`data:text/plain,${SECRETS.query}`, "data", "text/plain"],
      ["urn:ietf:wg:oauth:2.0:oob", "urn", "ietf"],
      ["com.example.app:alice@example.com", "com.example.app", "alice"],
      ["javascript:alert(1)", "javascript", "alert"],
    ])("logs %s as opaque, keeping only its scheme", async (redirectUri, scheme, remainder) => {
      const { redirectCensusFields } = await import("../../src/oauth/auth0-proxy.js");
      const fields = redirectCensusFields("c", redirectUri);
      expect(fields).toEqual({ client_id: "c", opaque: true, scheme });
      expectNoLeaks(JSON.stringify(fields), [remainder]);
    });

    it.each([
      ["com.example.app:/oauth2redirect", "com.example.app", "/oauth2redirect"],
      [
        `com.example.app:/oauth/cb?q=${SECRETS.query}#${SECRETS.fragment}`,
        "com.example.app",
        "/oauth/cb",
      ],
      ["com.example.app:/", "com.example.app", "/"],
    ])(
      "logs the private-use redirect_uri %s with its scheme and path",
      async (redirectUri, scheme, path) => {
        const { redirectCensusFields } = await import("../../src/oauth/auth0-proxy.js");
        const fields = redirectCensusFields("c", redirectUri);
        expect(fields).toEqual({ client_id: "c", loopback: false, host: null, scheme, path });
        expectNoLeaks(JSON.stringify(fields));
      },
    );

    it.each([
      ["com.example.app://cb", "com.example.app://cb", ""],
      [`com.example.app://cb?q=${SECRETS.query}#${SECRETS.fragment}`, "com.example.app://cb", ""],
      ["com.example.app://oauth/callback", "com.example.app://oauth", "/callback"],
    ])(
      "logs the host-form private-use redirect_uri %s with its host",
      async (redirectUri, host, path) => {
        const { redirectCensusFields } = await import("../../src/oauth/auth0-proxy.js");
        const fields = redirectCensusFields("c", redirectUri);
        expect(fields).toEqual({
          client_id: "c",
          loopback: false,
          host,
          scheme: "com.example.app",
          path,
        });
        expectNoLeaks(JSON.stringify(fields));
      },
    );

    it("caps client_id and path and marks the line truncated", async () => {
      const { redirectCensusFields, CENSUS_CLIENT_ID_CAP, CENSUS_PATH_CAP } = await import(
        "../../src/oauth/auth0-proxy.js"
      );
      const longPath = `/${"p".repeat(CENSUS_PATH_CAP)}`;

      const clientCut = redirectCensusFields(
        "c".repeat(CENSUS_CLIENT_ID_CAP + 1),
        "https://a.example/cb",
      );
      expect(clientCut).toEqual({
        client_id: "c".repeat(CENSUS_CLIENT_ID_CAP),
        loopback: false,
        host: "https://a.example",
        scheme: "https",
        path: "/cb",
        truncated: true,
      });

      const pathCut = redirectCensusFields("c", `http://127.0.0.1:1${longPath}`);
      expect(pathCut).toEqual({
        client_id: "c",
        loopback: true,
        host: "127.0.0.1",
        path: longPath.slice(0, CENSUS_PATH_CAP),
        truncated: true,
      });
    });

    it("caps a custom scheme's host and marks the line truncated", async () => {
      const { redirectCensusFields, CENSUS_HOST_CAP } = await import(
        "../../src/oauth/auth0-proxy.js"
      );
      const label = "h".repeat(CENSUS_HOST_CAP + 50);
      const fields = redirectCensusFields("c", `com.example.app://${label}/cb`);
      const full = `com.example.app://${label}`;
      expect(fields).toEqual({
        client_id: "c",
        loopback: false,
        host: full.slice(0, CENSUS_HOST_CAP),
        scheme: "com.example.app",
        path: "/cb",
        truncated: true,
      });
    });

    it("caps the scheme and marks the line truncated", async () => {
      const { redirectCensusFields, CENSUS_SCHEME_CAP } = await import(
        "../../src/oauth/auth0-proxy.js"
      );
      const scheme = `a${"b".repeat(CENSUS_SCHEME_CAP + 10)}`;
      expect(redirectCensusFields("c", `${scheme}:/cb`)).toEqual({
        client_id: "c",
        loopback: false,
        host: null,
        scheme: scheme.slice(0, CENSUS_SCHEME_CAP),
        path: "/cb",
        truncated: true,
      });
      expect(redirectCensusFields("c", `${scheme}:opaque`)).toEqual({
        client_id: "c",
        opaque: true,
        scheme: scheme.slice(0, CENSUS_SCHEME_CAP),
        truncated: true,
      });

      const atCap = "s".repeat(CENSUS_SCHEME_CAP);
      const fields = redirectCensusFields("c", `${atCap}:/cb`);
      expect(fields).not.toHaveProperty("truncated");
      expect(fields).toMatchObject({ scheme: atCap });
    });

    it("does not mark a line truncated at exactly the caps", async () => {
      const { redirectCensusFields, CENSUS_CLIENT_ID_CAP, CENSUS_HOST_CAP, CENSUS_PATH_CAP } =
        await import("../../src/oauth/auth0-proxy.js");
      const path = `/${"p".repeat(CENSUS_PATH_CAP - 1)}`;
      const fields = redirectCensusFields(
        "c".repeat(CENSUS_CLIENT_ID_CAP),
        `https://a.example${path}`,
      );
      expect(fields).not.toHaveProperty("truncated");
      expect(fields).toMatchObject({ client_id: "c".repeat(CENSUS_CLIENT_ID_CAP), path });

      const host = `com.example.app://${"h".repeat(CENSUS_HOST_CAP - "com.example.app://".length)}`;
      const hostFields = redirectCensusFields("c", `${host}/cb`);
      expect(hostFields).not.toHaveProperty("truncated");
      expect(hostFields).toMatchObject({ host });
    });
  });

  describe("the token line", () => {
    it("logs the client's own loopback redirect_uri when Auth0 answers the code exchange with 200", async () => {
      const { proxyToken } = await import("../../src/oauth/auth0-proxy.js");
      const res = await proxyToken(
        codeExchange(`http://127.0.0.1:${SECRETS.port}/mcp/oauth/callback?q=${SECRETS.query}`),
      );
      expect(res.status).toBe(200);

      const { raw, record } = onlyCensusRecord(info, TOKEN_EVENT);
      expect(record).toEqual({
        event: TOKEN_EVENT,
        redirect_checked: false,
        client_id: "census-client-id",
        loopback: true,
        host: "127.0.0.1",
        path: "/mcp/oauth/callback",
      });
      expectNoLeaks(raw, ["accesstokenmarker"]);
      expect(censusLines(info, AUTHORIZE_EVENT)).toHaveLength(0);
    });

    it("logs a non-loopback redirect_uri with the same shape and caps", async () => {
      const { proxyToken, CENSUS_PATH_CAP } = await import("../../src/oauth/auth0-proxy.js");
      const longPath = `/${"p".repeat(CENSUS_PATH_CAP)}`;
      await proxyToken(codeExchange(`https://claude.ai${longPath}#${SECRETS.fragment}`));

      const { raw, record } = onlyCensusRecord(info, TOKEN_EVENT);
      expect(record).toEqual({
        event: TOKEN_EVENT,
        redirect_checked: true,
        client_id: "census-client-id",
        loopback: false,
        host: "https://claude.ai",
        scheme: "https",
        path: longPath.slice(0, CENSUS_PATH_CAP),
        truncated: true,
      });
      expectNoLeaks(raw);
    });

    it("marks a repeated redirect_uri unchecked, whichever value Auth0 reads", async () => {
      const { proxyToken } = await import("../../src/oauth/auth0-proxy.js");
      const body = new URLSearchParams({
        grant_type: "authorization_code",
        client_id: "census-client-id",
        code: SECRETS.code,
        code_verifier: SECRETS.code_verifier,
      });
      body.append("redirect_uri", "https://planted.example/cb");
      body.append("redirect_uri", "https://claude.ai/api/mcp/auth_callback");
      const res = await proxyToken(
        new Request("https://temperkb.io/oauth/token", {
          method: "POST",
          headers: { "content-type": "application/x-www-form-urlencoded" },
          body: body.toString(),
        }),
      );
      expect(res.status).toBe(200);

      const { raw, record } = onlyCensusRecord(info, TOKEN_EVENT);
      expect(record).toMatchObject({ redirect_checked: false, host: "https://planted.example" });
      expectNoLeaks(raw);
    });

    it.each(["grant_type", "client_id", "redirect_uri", "code"])(
      "marks a repeated %s unchecked, whichever value Auth0 reads",
      async (repeated) => {
        const { proxyToken } = await import("../../src/oauth/auth0-proxy.js");
        const fields: Record<string, string> = {
          grant_type: "authorization_code",
          client_id: "census-client-id",
          code: SECRETS.code,
          redirect_uri: "https://claude.ai/api/mcp/auth_callback",
        };
        const body = new URLSearchParams(fields);
        body.append(repeated, fields[repeated]);
        await proxyToken(
          new Request("https://temperkb.io/oauth/token", {
            method: "POST",
            headers: { "content-type": "application/x-www-form-urlencoded" },
            body: body.toString(),
          }),
        );

        const { record } = onlyCensusRecord(info, TOKEN_EVENT);
        expect(record).toMatchObject({ redirect_checked: false, host: "https://claude.ai" });
      },
    );

    it("marks an exchange with no redirect_uri unchecked and unparseable", async () => {
      const { proxyToken } = await import("../../src/oauth/auth0-proxy.js");
      const res = await proxyToken(
        tokenRequest({
          grant_type: "authorization_code",
          client_id: "census-client-id",
          code: SECRETS.code,
          code_verifier: SECRETS.code_verifier,
        }),
      );
      expect(res.status).toBe(200);

      const { raw, record } = onlyCensusRecord(info, TOKEN_EVENT);
      expect(record).toEqual({
        event: TOKEN_EVENT,
        redirect_checked: false,
        client_id: "census-client-id",
        unparseable: true,
      });
      expectNoLeaks(raw);
    });

    it("logs nothing when Auth0 refuses the exchange", async () => {
      auth0Status = 403;
      const { proxyToken } = await import("../../src/oauth/auth0-proxy.js");
      const res = await proxyToken(codeExchange("http://127.0.0.1:1/cb"));
      expect(res.status).toBe(403);
      expect(info).not.toHaveBeenCalled();
    });

    it("logs nothing for a refresh_token grant", async () => {
      const { proxyToken } = await import("../../src/oauth/auth0-proxy.js");
      await proxyToken(
        tokenRequest({ grant_type: "refresh_token", refresh_token: "rt", client_id: "c" }),
      );
      expect(info).not.toHaveBeenCalled();
    });

    it("logs nothing after the window", async () => {
      const { proxyToken, REDIRECT_CENSUS_WINDOW_END_MS } = await import(
        "../../src/oauth/auth0-proxy.js"
      );
      vi.setSystemTime(REDIRECT_CENSUS_WINDOW_END_MS);
      const res = await proxyToken(codeExchange("http://127.0.0.1:1/cb"));
      expect(res.status).toBe(200);
      expect(info).not.toHaveBeenCalled();
    });

    it("answers identically with and without the census, and when the log call throws", async () => {
      const { proxyToken, REDIRECT_CENSUS_WINDOW_END_MS } = await import(
        "../../src/oauth/auth0-proxy.js"
      );
      const on = await observable(await proxyToken(codeExchange("http://127.0.0.1:1/cb")));
      expect(censusLines(info, TOKEN_EVENT)).toHaveLength(1);

      info.mockImplementation(() => {
        throw new Error("log sink down");
      });
      const thrown = await observable(await proxyToken(codeExchange("http://127.0.0.1:1/cb")));

      vi.setSystemTime(REDIRECT_CENSUS_WINDOW_END_MS);
      info.mockClear();
      const off = await observable(await proxyToken(codeExchange("http://127.0.0.1:1/cb")));
      expect(info).not.toHaveBeenCalled();

      expect(on).toEqual(off);
      expect(thrown).toEqual(off);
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

    it("emits nothing for any authorize request after the window", async () => {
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
      expect(await observable(on)).toEqual(await observable(off));
    });

    it("is identical with and without the census for a refusal", async () => {
      const { on, off } = await withAndWithoutCensus("not a url");
      expect(on.status).toBe(400);
      expect(await observable(on)).toEqual(await observable(off));
    });

    it("is identical with and without the census for a loopback flow, through the relay", async () => {
      const { handleMcpCallback } = await import("../../src/oauth/auth0-proxy.js");
      const { on, off } = await withAndWithoutCensus(`http://127.0.0.1:${SECRETS.port}/cb`);

      // The state seal is random per call, so compare everything around it, then what it opens to.
      const withoutState = (r: Response) => {
        const loc = new URL(r.headers.get("location") as string);
        const stashed = loc.searchParams.get("state") as string;
        loc.searchParams.delete("state");
        const headers = [...r.headers].filter(([k]) => k !== "location");
        return { status: r.status, headers, location: loc.toString(), stashed };
      };
      const a = withoutState(on);
      const b = withoutState(off);
      expect({ ...a, stashed: "" }).toEqual({ ...b, stashed: "" });

      // The relay delivers the client back to the same place with the same state.
      vi.setSystemTime(new Date("2026-12-15T12:00:00Z"));
      const relay = (stashed: string) =>
        handleMcpCallback(
          new Request(
            `https://temperkb.io/api/auth/mcp-callback?code=c&state=${encodeURIComponent(stashed)}`,
          ),
        ).headers.get("location");
      expect(relay(a.stashed)).toBe(relay(b.stashed));
      expect(relay(a.stashed)).toContain(`state=${SECRETS.state}`);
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
