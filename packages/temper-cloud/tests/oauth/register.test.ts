import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { NeonClient } from "../../src/db.js";

// The handler under test lands with this commit; importing it before it exists is the
// witness's first assertion — the suite cannot pass against a tree where registration
// still means the Auth0 echo.
const { handleClientRegistration } = await import("../../src/oauth/register.js");

/** A db stub: records nothing, answers every tagged-template query with no rows. */
const stubDb = (async () => []) as unknown as NeonClient;

const CONNECT_BODY = {
  client_name: "my temper connector",
  redirect_uris: ["https://connect.vercel.com/callback"],
  grant_types: ["client_credentials"],
  token_endpoint_auth_method: "client_secret_basic",
};

interface Registered {
  status: number;
  body: Record<string, unknown>;
}

async function register(body: unknown, db: NeonClient = stubDb): Promise<Registered> {
  const res = await handleClientRegistration(
    new Request("https://as.example.com/oauth/clients", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
    }),
    db,
  );
  const text = await res.text();
  let body_: Record<string, unknown>;
  try {
    body_ = JSON.parse(text) as Record<string, unknown>;
  } catch {
    body_ = { raw: text };
  }
  return { status: res.status, body: body_ };
}

describe("handleClientRegistration (AS-mode /oauth/clients)", () => {
  const originalAsIssuer = process.env.AS_ISSUER;
  const originalMcpClientId = process.env.MCP_CLIENT_ID;
  const originalAsClients = process.env.AS_CLIENTS;
  const originalConnectEnabled = process.env.AS_DCR_CONNECT_ENABLED;

  beforeEach(() => {
    process.env.AS_ISSUER = "https://as.example.com";
    delete process.env.MCP_CLIENT_ID;
    delete process.env.AS_CLIENTS;
    // Connect-class registration is opt-in; the cases below that register one turn it on, and
    // "Connect class, closed by default" covers the instance that has not.
    process.env.AS_DCR_CONNECT_ENABLED = "true";
  });

  afterEach(() => {
    for (const [name, value] of [
      ["AS_ISSUER", originalAsIssuer],
      ["MCP_CLIENT_ID", originalMcpClientId],
      ["AS_CLIENTS", originalAsClients],
      ["AS_DCR_CONNECT_ENABLED", originalConnectEnabled],
    ] as const) {
      if (value === undefined) {
        delete process.env[name];
      } else {
        process.env[name] = value;
      }
    }
  });

  it("404s when AS_ISSUER is unset — Auth0 instances never advertise this door", async () => {
    delete process.env.AS_ISSUER;
    const res = await register(CONNECT_BODY);

    expect(res.status).toBe(404);
  });

  it("registers a Connect-class client: 201, conn_ id, a secret, the echo", async () => {
    const res = await register(CONNECT_BODY);

    expect(res.status).toBe(201);
    expect(String(res.body.client_id)).toMatch(/^conn_/);
    expect(typeof res.body.client_secret).toBe("string");
    expect((res.body.client_secret as string).length).toBeGreaterThanOrEqual(32);
    expect(res.body.client_name).toBe("my temper connector");
    expect(res.body.grant_types).toEqual(["client_credentials"]);
    expect(res.body.redirect_uris).toEqual(["https://connect.vercel.com/callback"]);
    expect(res.body.token_endpoint_auth_method).toBe("client_secret_basic");
    expect(res.body.client_id_issued_at).toEqual(expect.any(Number));
    // RFC 7591 §3.2.1: 0 means the secret does not expire.
    expect(res.body.client_secret_expires_at).toBe(0);
    // RFC 7592 sync is deferred — the honest signal is absence, not a dead URL.
    expect(res.body.registration_client_uri).toBeUndefined();
    expect(res.body.registration_access_token).toBeUndefined();
  });

  it("accepts a connector enabled for both grants (Connect sends the enabled set)", async () => {
    const res = await register({
      ...CONNECT_BODY,
      grant_types: ["authorization_code", "client_credentials", "refresh_token"],
    });

    expect(res.status).toBe(201);
    expect(res.body.grant_types).toEqual([
      "authorization_code",
      "client_credentials",
      "refresh_token",
    ]);
  });

  it("refuses a redirect_uri that is not the Connect callback, exact-match", async () => {
    const res = await register({
      ...CONNECT_BODY,
      redirect_uris: ["https://connect.vercel.com/callback/", "https://evil.example/cb"],
    });

    expect(res.status).toBe(400);
    expect(res.body.error).toBe("invalid_redirect_uri");
  });

  it("refuses a public (method none) machine client — the posture the probe declined", async () => {
    const res = await register({
      ...CONNECT_BODY,
      token_endpoint_auth_method: "none",
    });

    expect(res.status).toBe(400);
    expect(res.body.error).toBe("invalid_client_metadata");
  });

  describe("Connect class, closed by default", () => {
    /** A db that records every query it is handed, so a refusal can be shown to write nothing. */
    function recordingDb(): { db: NeonClient; calls: number } {
      const state = { calls: 0 };
      const db = (async () => {
        state.calls += 1;
        return [];
      }) as unknown as NeonClient;
      return {
        db,
        get calls() {
          return state.calls;
        },
      };
    }

    it.each([
      ["unset", undefined],
      ["empty", ""],
      ["false", "false"],
      ["0", "0"],
      ["an unrecognized value", "yes please"],
    ])(
      "refuses with 400 and touches no table when AS_DCR_CONNECT_ENABLED is %s",
      async (_label, value) => {
        if (value === undefined) {
          delete process.env.AS_DCR_CONNECT_ENABLED;
        } else {
          process.env.AS_DCR_CONNECT_ENABLED = value;
        }
        const rec = recordingDb();
        const res = await register(CONNECT_BODY, rec.db);

        expect(res.status).toBe(400);
        expect(res.body.error).toBe("invalid_client_metadata");
        expect(res.body.client_id).toBeUndefined();
        expect(res.body.client_secret).toBeUndefined();
        expect(rec.calls).toBe(0);
      },
    );

    it("logs an unrecognized value as an error naming the variable, never its value", async () => {
      const { logger } = await import("../../src/logger.js");
      const spy = vi.spyOn(logger, "error").mockImplementation(() => undefined);
      try {
        process.env.AS_DCR_CONNECT_ENABLED = "yes please";
        await register(CONNECT_BODY);
        expect(spy).toHaveBeenCalledTimes(1);
        expect(JSON.stringify(spy.mock.calls[0])).toContain("AS_DCR_CONNECT_ENABLED");
        expect(JSON.stringify(spy.mock.calls[0])).not.toContain("yes please");

        spy.mockClear();
        process.env.AS_DCR_CONNECT_ENABLED = "false";
        await register(CONNECT_BODY);
        expect(spy).not.toHaveBeenCalled();
      } finally {
        spy.mockRestore();
      }
    });

    it.each(["true", "TRUE", " 1 "])(
      "registers when AS_DCR_CONNECT_ENABLED is %j",
      async (value) => {
        process.env.AS_DCR_CONNECT_ENABLED = value;
        const rec = recordingDb();
        const res = await register(CONNECT_BODY, rec.db);

        expect(res.status).toBe(201);
        expect(String(res.body.client_id)).toMatch(/^conn_/);
        expect(rec.calls).toBe(1);
      },
    );

    it("leaves MCP-compat registration unchanged whether or not the flag is set", async () => {
      process.env.MCP_CLIENT_ID = "temper-mcp";
      process.env.AS_CLIENTS = JSON.stringify({ "temper-mcp": ["http://127.0.0.1/callback"] });
      const mcpBody = {
        client_name: "Claude Code",
        redirect_uris: ["http://localhost:53682/callback"],
        grant_types: ["authorization_code", "refresh_token"],
        token_endpoint_auth_method: "none",
      };

      delete process.env.AS_DCR_CONNECT_ENABLED;
      const closed = await register(mcpBody);
      process.env.AS_DCR_CONNECT_ENABLED = "true";
      const open = await register(mcpBody);

      expect(closed.status).toBe(201);
      expect(closed.body.client_id).toBe("temper-mcp");
      expect(closed.body.redirect_uris).toEqual(["http://localhost:53682/callback"]);
      expect(closed.body).toEqual(open.body);
    });
  });

  describe("MCP-compat class (the SAML-instance door keeps its old semantics)", () => {
    beforeEach(() => {
      process.env.MCP_CLIENT_ID = "temper-mcp";
      process.env.AS_CLIENTS = JSON.stringify({ "temper-mcp": ["http://127.0.0.1:/callback"] });
    });

    it("filters a remote redirect out of the echo — the guard lives at /oauth/authorize", async () => {
      // The incumbent proxy semantic is accept-and-filter, never refuse: registration persists
      // nothing and the authorize endpoint (clients.ts, isRedirectUriAllowed) refuses anything
      // the AS_CLIENTS allowlist does not admit. The witness is the EMPTY echo, not a 400.
      const res = await register({
        client_name: "attacker",
        redirect_uris: ["https://evil.example/cb"],
        grant_types: ["authorization_code"],
        token_endpoint_auth_method: "none",
      });

      expect(res.status).toBe(201);
      expect(res.body.redirect_uris).toEqual([]);
    });

    it("returns the pre-registered client_id for an MCP-shaped request", async () => {
      const res = await register({
        client_name: "Claude Code",
        redirect_uris: ["http://localhost:53682/callback"],
        grant_types: ["authorization_code"],
        token_endpoint_auth_method: "none",
      });

      expect(res.status).toBe(201);
      expect(res.body.client_id).toBe("temper-mcp");
      expect(res.body.client_name).toBe("Claude Code");
      // Loopback port/host flexibility per RFC 8252 §7.3, path exact — the proxy's rule.
      expect(res.body.redirect_uris).toEqual(["http://localhost:53682/callback"]);
      expect(res.body.grant_types).toEqual(["authorization_code", "refresh_token"]);
      expect(res.body.response_types).toEqual(["code"]);
      expect(res.body.token_endpoint_auth_method).toBe("none");
      // No client is minted for this class — no secret is ever returned.
      expect(res.body.client_secret).toBeUndefined();
    });

    it("echoes only redirect_uris the AS_CLIENTS allowlist admits", async () => {
      const res = await register({
        client_name: "Claude Code",
        redirect_uris: ["http://localhost:53682/callback", "https://evil.example/cb"],
        grant_types: ["authorization_code"],
        token_endpoint_auth_method: "none",
      });

      expect(res.status).toBe(201);
      expect(res.body.redirect_uris).toEqual(["http://localhost:53682/callback"]);
    });

    // Each of these registers at `/oauth/register` on an instance fronted by an external IdP, and
    // the client reads `none` and the absent secret off the response.
    it.each([
      ["client_secret_post", { token_endpoint_auth_method: "client_secret_post" }],
      ["client_secret_basic", { token_endpoint_auth_method: "client_secret_basic" }],
      ["no grant_types", { grant_types: undefined }],
      ["empty grant_types", { grant_types: [] }],
      [
        "a grant this server does not serve beside authorization_code",
        { grant_types: ["authorization_code", "urn:ietf:params:oauth:grant-type:device_code"] },
      ],
    ])("registers a remote connector asking for %s as the public client", async (_label, ask) => {
      process.env.AS_CLIENTS = JSON.stringify({
        "temper-mcp": ["https://connector.example/callback"],
      });
      const res = await register({
        client_name: "connector",
        redirect_uris: ["https://connector.example/callback"],
        grant_types: ["authorization_code", "refresh_token"],
        ...ask,
      });

      expect(res.status).toBe(201);
      expect(res.body.client_id).toBe("temper-mcp");
      expect(res.body.redirect_uris).toEqual(["https://connector.example/callback"]);
      expect(res.body.grant_types).toEqual(["authorization_code", "refresh_token"]);
      expect(res.body.token_endpoint_auth_method).toBe("none");
      expect(res.body.client_secret).toBeUndefined();
    });

    it.each([
      ["only a grant this server does not serve", ["implicit"]],
      ["grant_types that is not a list of strings", "authorization_code"],
    ])("refuses %s", async (_label, grant_types) => {
      const res = await register({
        client_name: "connector",
        redirect_uris: ["http://localhost:53682/callback"],
        grant_types,
        token_endpoint_auth_method: "none",
      });

      expect(res.status).toBe(400);
      expect(res.body.error).toBe("invalid_client_metadata");
    });

    it("503s when MCP_CLIENT_ID is not configured, matching the old proxy", async () => {
      delete process.env.MCP_CLIENT_ID;
      const res = await register({
        client_name: "Claude Code",
        redirect_uris: ["http://localhost:53682/callback"],
        grant_types: ["authorization_code"],
        token_endpoint_auth_method: "none",
      });

      expect(res.status).toBe(503);
      expect(res.body.error).toBe("temporarily_unavailable");
    });
  });
});
