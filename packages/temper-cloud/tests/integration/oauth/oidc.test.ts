import { createHash } from "node:crypto";
import {
  createLocalJWKSet,
  exportJWK,
  exportPKCS8,
  generateKeyPair,
  type JWTPayload,
  jwtVerify,
  SignJWT,
} from "jose";
import type postgres from "postgres";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import type { NeonClient } from "../../../src/db.js";
import { logger } from "../../../src/logger.js";
import { handleAuthorize, handleToken } from "../../../src/oauth/endpoints.js";
import { bindCodeToFlow } from "../../../src/oauth/flow.js";
import { getPublicJwks } from "../../../src/oauth/keys.js";
import {
  handleOidcCallback,
  handleOidcLogin,
  resetMissingMcpClientIdLog,
} from "../../../src/oidc/endpoints.js";
import { clearUpstreamCaches } from "../../../src/oidc/upstream.js";
import { makeTestDb, truncateOauthTables } from "../helpers/oauth-db.js";

const REDIRECT_URI = "http://localhost:9999/cb";
const AS_ISSUER = "https://issuer.test";
const CALLBACK = `${AS_ISSUER}/oauth/oidc/callback`;

const UPSTREAM = "https://upstream.example.com";
const UPSTREAM_ISSUER = `${UPSTREAM}/`;
const DISCOVERY_URL = `${UPSTREAM}/.well-known/openid-configuration`;
const AUTHORIZE_URL = `${UPSTREAM}/authorize`;
const TOKEN_URL = `${UPSTREAM}/oauth/token`;
const JWKS_URL = `${UPSTREAM}/.well-known/jwks.json`;
const CLIENT_ID = "upstream-client";
const CLIENT_SECRET = "upstream-secret-value";
const PROVIDER = "test-provider";
const UPSTREAM_KID = "upstream-kid-1";
const RESOLVE_URL = "https://api.test/internal/principal/resolve";

const VERIFIER = `oidc-verifier-${"v".repeat(50)}`;
const CHALLENGE = createHash("sha256").update(VERIFIER).digest("base64url");

type KeyLike = Awaited<ReturnType<typeof generateKeyPair>>["privateKey"];

interface UpstreamStub {
  /** The discovery document served; a test may replace it. */
  discovery: Record<string, unknown>;
  /** Builds the id_token the token endpoint answers with, from the nonce the login sent. */
  idToken: (nonce: string) => Promise<string>;
  /** Every request the stub answered, in order. */
  calls: { url: string; init?: RequestInit }[];
  /** Each upstream code issued, with the nonce and PKCE challenge its authorization request sent. */
  codes: Map<string, { nonce: string; challenge: string }>;
  /** A token endpoint answer that replaces the normal one, when a test sets it. */
  tokenResponse?: () => Response | Promise<Response>;
  /** A discovery answer that replaces the normal one, when a test sets it. */
  discoveryResponse?: () => Response | Promise<Response>;
  /** A JWKS answer that replaces the normal one, when a test sets it. */
  jwksResponse?: () => Response | Promise<Response>;
  /** Whether the token endpoint checks the PKCE verifier; some providers do not. */
  enforcePkce: boolean;
}

function authorizeRequest(clientId = "cli", redirectUri = REDIRECT_URI): Request {
  const params = new URLSearchParams({
    response_type: "code",
    client_id: clientId,
    redirect_uri: redirectUri,
    code_challenge: CHALLENGE,
    code_challenge_method: "S256",
    state: "client-state",
  });
  return new Request(`https://as/oauth/authorize?${params.toString()}`);
}

function relayStateOf(res: Response): string {
  const rs = new URL(res.headers.get("location") as string, "https://as").searchParams.get("rs");
  if (!rs) {
    throw new Error("no rs in the authorize redirect");
  }
  return rs;
}

/**
 * How a callback or a refused login ended: `signed in`, the OAuth error the client was given at its
 * own redirect_uri with its own state, or `page <status>`.
 */
function outcome(res: Response, redirectUri = REDIRECT_URI): string {
  const location = res.headers.get("location");
  if (location === null) {
    expect(res.headers.get("content-type")).toBe("text/html; charset=utf-8");
    return `page ${res.status}`;
  }
  expect(res.status).toBe(302);
  const url = new URL(location);
  expect(url.origin + url.pathname).toBe(redirectUri);
  expect(url.searchParams.get("state")).toBe("client-state");
  const error = url.searchParams.get("error");
  if (error === null) {
    expect(url.searchParams.get("code")).toBeTruthy();
    return "signed in";
  }
  expect(url.searchParams.has("code")).toBe(false);
  expect(url.searchParams.get("error_description")).toBeTruthy();
  expect(res.headers.getSetCookie()).toEqual([]);
  return error;
}

describe("OIDC upstream sign-in", () => {
  let sql: postgres.Sql;
  let db: NeonClient;
  let upstreamKey: KeyLike;
  let upstreamJwk: Record<string, unknown>;
  let stub: UpstreamStub;
  let errorLog: ReturnType<typeof vi.spyOn>;
  /** The browser the sign-ins run in: its cookies by name. A test that needs another sends its own. */
  let jar: Map<string, string>;

  /** Applies a response's `Set-Cookie` to the jar as a browser does: `Max-Age=0` removes. */
  function storeCookies(res: Response): void {
    for (const line of res.headers.getSetCookie()) {
      const [pair, ...attributes] = line.split("; ");
      const eq = pair.indexOf("=");
      if (attributes.includes("Max-Age=0")) {
        jar.delete(pair.slice(0, eq));
      } else {
        jar.set(pair.slice(0, eq), pair.slice(eq + 1));
      }
    }
  }

  function cookieHeader(): string {
    return [...jar].map(([name, value]) => `${name}=${value}`).join("; ");
  }

  /**
   * The `err` of every error the endpoints logged, in order. An error logged without an `err`
   * (the connector-not-servable line logs a `reason`) is left out.
   */
  function loggedErrors(): string[] {
    return errorLog.mock.calls
      .map((call) => (call[0] as { err?: unknown }).err)
      .filter((err): err is string => typeof err === "string");
  }

  /** How many errors named `MCP_CLIENT_ID`. */
  function loggedMcpClientId(): number {
    return errorLog.mock.calls.filter((call) => String(call[1]).includes("MCP_CLIENT_ID")).length;
  }

  async function signIdToken(claims: JWTPayload, opts?: { key?: KeyLike; alg?: string }) {
    return new SignJWT(claims)
      .setProtectedHeader({ alg: opts?.alg ?? "RS256", kid: UPSTREAM_KID })
      .sign(opts?.key ?? upstreamKey);
  }

  function goodClaims(nonce: string): JWTPayload {
    const now = Math.floor(Date.now() / 1000);
    return {
      iss: UPSTREAM_ISSUER,
      aud: CLIENT_ID,
      sub: "google-oauth2|1234567890",
      email: "member@example.com",
      email_verified: true,
      nonce,
      iat: now,
      exp: now + 300,
    };
  }

  async function insertConnector(active = true) {
    await sql`INSERT INTO kb_oidc_idp (connector_key, is_active, issuer, client_id, provider_tag,
                verified_email_sub_prefixes)
              VALUES ('upstream', ${active}, ${UPSTREAM_ISSUER}, ${CLIENT_ID}, ${PROVIDER},
                ${["google-oauth2|"]})`;
  }

  async function flowRow(rs: string) {
    const rows = await sql`SELECT status, upstream_nonce, upstream_code_verifier, claims
                           FROM kb_oauth_flow WHERE relay_state = ${rs}`;
    return rows[0] as {
      status: string;
      upstream_nonce: string | null;
      upstream_code_verifier: string | null;
      claims: unknown;
    };
  }

  /**
   * Plays the upstream authorization endpoint for a login redirect: issues a code bound to the
   * nonce and PKCE challenge that redirect carried, as a provider does.
   */
  function issueUpstreamCode(upstream: URL): string {
    const code = `upstream-code-${stub.codes.size + 1}`;
    stub.codes.set(code, {
      nonce: upstream.searchParams.get("nonce") as string,
      challenge: upstream.searchParams.get("code_challenge") as string,
    });
    return code;
  }

  /** login for an existing relay state; answers the upstream code its redirect earns. */
  async function login(rs: string): Promise<{ code: string; upstream: URL }> {
    const res = await handleOidcLogin(new Request(`https://as/oauth/oidc/login?rs=${rs}`), db);
    expect(res.status).toBe(302);
    storeCookies(res);
    const upstream = new URL(res.headers.get("location") as string);
    return { code: issueUpstreamCode(upstream), upstream };
  }

  /** authorize → login; answers the relay state, the upstream URL and the upstream code. */
  async function startSignIn(
    request = authorizeRequest(),
  ): Promise<{ rs: string; upstream: URL; code: string }> {
    const rs = relayStateOf(await handleAuthorize(request, db));
    return { rs, ...(await login(rs)) };
  }

  /** The provider's redirect back, in the test's browser unless `cookie` says otherwise. */
  function callback(rs: string, code: string, cookie = cookieHeader()): Request {
    return new Request(
      `${CALLBACK}?code=${encodeURIComponent(code)}&state=${encodeURIComponent(rs)}`,
      { headers: cookie ? { cookie } : {} },
    );
  }

  beforeAll(async () => {
    const { privateKey } = await generateKeyPair("Ed25519", { extractable: true });
    process.env.AS_SIGNING_KEY_PKCS8 = await exportPKCS8(privateKey);
    process.env.AS_SIGNING_KID = "test-kid-1";
    process.env.AS_ISSUER = AS_ISSUER;
    process.env.AS_AUDIENCE = "https://audience.test";
    process.env.AS_CLIENTS = JSON.stringify({ cli: [REDIRECT_URI] });

    const upstream = await generateKeyPair("RS256", { extractable: true });
    upstreamKey = upstream.privateKey;
    upstreamJwk = { ...(await exportJWK(upstream.publicKey)), kid: UPSTREAM_KID, alg: "RS256" };

    ({ sql, db } = makeTestDb());
  });

  afterAll(async () => {
    await sql.end();
  });

  beforeEach(async () => {
    await truncateOauthTables(sql);
    clearUpstreamCaches();
    resetMissingMcpClientIdLog();
    jar = new Map();
    vi.stubEnv("AUTH_PROVIDER_NAME", PROVIDER);
    vi.stubEnv("AS_OIDC_CLIENT_SECRET", CLIENT_SECRET);
    vi.stubEnv("MCP_CLIENT_ID", "mcp-shared");
    // Unset, so the principal resolve fails open without leaving the process.
    vi.stubEnv("INTERNAL_RESOLVE_URL", undefined as unknown as string);

    stub = {
      discovery: {
        issuer: UPSTREAM_ISSUER,
        authorization_endpoint: AUTHORIZE_URL,
        token_endpoint: TOKEN_URL,
        jwks_uri: JWKS_URL,
        token_endpoint_auth_methods_supported: ["client_secret_basic", "client_secret_post"],
      },
      idToken: (nonce) => signIdToken(goodClaims(nonce)),
      calls: [],
      codes: new Map(),
      enforcePkce: true,
    };
    errorLog = vi.spyOn(logger, "error");
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
        const url =
          typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
        stub.calls.push({ url, init });
        if (url === DISCOVERY_URL) {
          return stub.discoveryResponse ? stub.discoveryResponse() : Response.json(stub.discovery);
        }
        if (url === JWKS_URL) {
          return stub.jwksResponse ? stub.jwksResponse() : Response.json({ keys: [upstreamJwk] });
        }
        if (url === TOKEN_URL) {
          if (stub.tokenResponse) {
            return stub.tokenResponse();
          }
          // A code redeems only with the verifier whose challenge its authorization request sent,
          // and answers an id_token carrying that request's nonce.
          const form = new URLSearchParams(String(init?.body));
          const issued = stub.codes.get(form.get("code") ?? "");
          const verifier = form.get("code_verifier") ?? "";
          const pkceHolds =
            !stub.enforcePkce ||
            createHash("sha256").update(verifier).digest("base64url") === issued?.challenge;
          if (!issued || !pkceHolds) {
            return Response.json({ error: "invalid_grant" }, { status: 400 });
          }
          return Response.json({
            id_token: await stub.idToken(issued.nonce),
            token_type: "Bearer",
          });
        }
        if (url === RESOLVE_URL) {
          // The principal resolve is fail-open; the tests read what was sent, not the answer.
          return new Response("unavailable", { status: 503 });
        }
        return new Response("unexpected upstream call", { status: 599 });
      }),
    );
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.unstubAllEnvs();
    vi.restoreAllMocks();
  });

  describe("/oauth/authorize dispatch", () => {
    it("with no connector row, hands off to the SAML login exactly as before", async () => {
      const res = await handleAuthorize(authorizeRequest(), db);
      const rs = relayStateOf(res);
      expect(res.status).toBe(302);
      expect([...res.headers.entries()]).toEqual([
        ["location", `/oauth/saml/login?rs=${encodeURIComponent(rs)}`],
      ]);
      expect(await res.text()).toBe("");
      expect((await flowRow(rs)).status).toBe("pending_saml");
    });

    it("with an inactive connector row, still hands off to the SAML login", async () => {
      await insertConnector(false);
      const res = await handleAuthorize(authorizeRequest(), db);
      const rs = relayStateOf(res);
      expect(res.headers.get("location")).toBe(`/oauth/saml/login?rs=${encodeURIComponent(rs)}`);
      expect((await flowRow(rs)).status).toBe("pending_saml");
    });

    it("with an active connector, hands off to the OIDC login and the flow is pending_oidc", async () => {
      await insertConnector();
      const res = await handleAuthorize(authorizeRequest(), db);
      const rs = relayStateOf(res);
      expect(res.status).toBe(302);
      // On the issuer's origin, where the callback will look for the cookie the login sets.
      expect(res.headers.get("location")).toBe(
        `${AS_ISSUER}/oauth/oidc/login?rs=${encodeURIComponent(rs)}`,
      );
      expect((await flowRow(rs)).status).toBe("pending_oidc");
    });
  });

  describe("/oauth/oidc/login", () => {
    beforeEach(async () => {
      await insertConnector();
    });

    it("redirects upstream with PKCE S256, a nonce and the relay state, and no audience", async () => {
      const { rs, upstream } = await startSignIn();
      const row = await flowRow(rs);
      expect(row.upstream_nonce).toBeTruthy();
      expect(row.upstream_code_verifier).toBeTruthy();

      expect(upstream.origin + upstream.pathname).toBe(AUTHORIZE_URL);
      const p = upstream.searchParams;
      expect(p.get("response_type")).toBe("code");
      expect(p.get("client_id")).toBe(CLIENT_ID);
      expect(p.get("redirect_uri")).toBe(CALLBACK);
      expect(p.get("scope")).toBe("openid email profile");
      expect(p.get("state")).toBe(rs);
      expect(p.get("nonce")).toBe(row.upstream_nonce);
      expect(p.get("code_challenge_method")).toBe("S256");
      expect(p.get("code_challenge")).toBe(
        createHash("sha256")
          .update(row.upstream_code_verifier as string)
          .digest("base64url"),
      );
      expect(p.has("audience")).toBe(false);
      expect(p.has("prompt")).toBe(false);
    });

    it.each([
      ["AUTH_PROVIDER_NAME is unset", { AUTH_PROVIDER_NAME: undefined }],
      ["AUTH_PROVIDER_NAME differs from the provider tag", { AUTH_PROVIDER_NAME: "auth0" }],
      ["AUTH_PROVIDER_NAME is padded", { AUTH_PROVIDER_NAME: `${PROVIDER}\n` }],
      ["the client secret is unset", { AS_OIDC_CLIENT_SECRET: undefined }],
    ])("refuses to serve the login when %s", async (_why, env) => {
      for (const [k, v] of Object.entries(env)) {
        vi.stubEnv(k, v as unknown as string);
      }
      const auth = await handleAuthorize(authorizeRequest(), db);
      const rs = relayStateOf(auth);
      const res = await handleOidcLogin(new Request(`https://as/oauth/oidc/login?rs=${rs}`), db);
      expect(outcome(res)).toBe("temporarily_unavailable");
      expect(stub.calls).toEqual([]);
      expect((await flowRow(rs)).upstream_nonce).toBeNull();
    });

    it("refuses a relay state that belongs to a SAML flow", async () => {
      await sql`UPDATE kb_oidc_idp SET is_active = false`;
      const rs = relayStateOf(await handleAuthorize(authorizeRequest(), db));
      await sql`UPDATE kb_oidc_idp SET is_active = true`;
      const res = await handleOidcLogin(new Request(`https://as/oauth/oidc/login?rs=${rs}`), db);
      expect(outcome(res)).toBe("page 400");
      expect((await flowRow(rs)).upstream_nonce).toBeNull();
    });

    // The upstream is asked to prompt for a fresh sign-in only for the shared MCP client id on a
    // redirect that leaves the machine: a remote connector. Every other client keeps the upstream's
    // session. While MCP_CLIENT_ID names no client in AS_CLIENTS, every redirect that leaves the
    // machine is prompted.
    const MCP_ID = "mcp-shared";
    const REMOTE_MCP = "https://connector.example.net/api/mcp/auth_callback";
    const LOOPBACK_MCP = "http://127.0.0.1:33418/callback";
    const LOCALHOST_MCP = "http://localhost:33418/callback";
    const CLI_CALLBACK = "https://issuer.test/cli-callback";
    const UI_CALLBACK = "https://ui.example.test/auth/callback";
    const SLACK_CALLBACK = "https://api.example.test/slack/link/callback";
    it.each<[string, string, string, string | undefined, boolean]>([
      ["the MCP client id on a remote redirect prompts", MCP_ID, REMOTE_MCP, MCP_ID, true],
      ["the MCP client id on a 127.0.0.1 redirect", MCP_ID, LOOPBACK_MCP, MCP_ID, false],
      ["the MCP client id on a localhost redirect", MCP_ID, LOCALHOST_MCP, MCP_ID, false],
      [
        "the MCP client id on a [::1] redirect",
        MCP_ID,
        "http://[::1]:33418/callback",
        MCP_ID,
        false,
      ],
      ["the CLI", "temper-cli", CLI_CALLBACK, MCP_ID, false],
      ["the UI", "temper-ui", UI_CALLBACK, MCP_ID, false],
      ["a Slack link", "temper-slack", SLACK_CALLBACK, MCP_ID, false],
      [
        "a remote redirect while MCP_CLIENT_ID is unset prompts",
        MCP_ID,
        REMOTE_MCP,
        undefined,
        true,
      ],
      ["the UI while MCP_CLIENT_ID is unset prompts", "temper-ui", UI_CALLBACK, undefined, true],
      ["the UI while MCP_CLIENT_ID is blank prompts", "temper-ui", UI_CALLBACK, " \n", true],
      [
        "the UI while MCP_CLIENT_ID is unregistered prompts",
        "temper-ui",
        UI_CALLBACK,
        "typo",
        true,
      ],
      ["a loopback redirect while MCP_CLIENT_ID is unset", MCP_ID, LOOPBACK_MCP, undefined, false],
    ])(
      "asks the upstream to prompt only for a login that must be fresh: %s",
      async (_why, clientId, redirectUri, mcpEnv, prompts) => {
        vi.stubEnv(
          "AS_CLIENTS",
          JSON.stringify({
            [MCP_ID]: [REMOTE_MCP, LOOPBACK_MCP],
            "temper-cli": [CLI_CALLBACK],
            "temper-ui": [UI_CALLBACK],
            "temper-slack": [SLACK_CALLBACK],
          }),
        );
        vi.stubEnv("MCP_CLIENT_ID", mcpEnv as unknown as string);
        const auth = await handleAuthorize(authorizeRequest(clientId, redirectUri), db);
        expect(auth.status).toBe(302);
        const { upstream } = await login(relayStateOf(auth));
        expect(upstream.searchParams.getAll("prompt")).toEqual(prompts ? ["login"] : []);
        expect(upstream.searchParams.getAll("max_age")).toEqual(prompts ? ["0"] : []);
        expect(loggedMcpClientId()).toBe(mcpEnv === MCP_ID ? 0 : 1);
      },
    );

    it("names a missing MCP_CLIENT_ID in the log once, however many logins there are", async () => {
      vi.stubEnv("MCP_CLIENT_ID", undefined as unknown as string);
      await startSignIn();
      await startSignIn();
      expect(loggedMcpClientId()).toBe(1);
    });

    it("prompts the website when AS_CLIENTS cannot be read", async () => {
      vi.stubEnv(
        "AS_CLIENTS",
        JSON.stringify({ [MCP_ID]: [REMOTE_MCP], "temper-ui": [UI_CALLBACK] }),
      );
      const rs = relayStateOf(
        await handleAuthorize(authorizeRequest("temper-ui", UI_CALLBACK), db),
      );
      vi.stubEnv("AS_CLIENTS", "{not json");
      const { upstream } = await login(rs);
      expect(upstream.searchParams.get("prompt")).toBe("login");
      expect(loggedMcpClientId()).toBe(1);
    });
  });

  describe("/oauth/oidc/callback", () => {
    beforeEach(async () => {
      await insertConnector();
    });

    it("redeems the upstream code, verifies the id_token, and the client's code mints a token for the upstream sub", async () => {
      const { rs, code: upstreamCode } = await startSignIn();
      const res = await handleOidcCallback(callback(rs, upstreamCode), db);
      expect(res.status).toBe(302);
      const loc = new URL(res.headers.get("location") as string);
      expect(loc.origin + loc.pathname).toBe(REDIRECT_URI);
      expect(loc.searchParams.get("state")).toBe("client-state");
      const code = loc.searchParams.get("code") as string;
      expect(code).toBeTruthy();

      // The exchange presented the flow's verifier, the registered redirect URI and the secret.
      const tokenCall = stub.calls.find((c) => c.url === TOKEN_URL);
      const form = new URLSearchParams(String(tokenCall?.init?.body));
      expect(form.get("grant_type")).toBe("authorization_code");
      expect(form.get("code")).toBe(upstreamCode);
      expect(form.get("redirect_uri")).toBe(CALLBACK);
      expect(form.get("client_id")).toBe(CLIENT_ID);
      expect(form.get("client_secret")).toBe(CLIENT_SECRET);
      expect(form.get("code_verifier")).toBeTruthy();

      // The upstream secrets do not outlive the bind.
      const row = await flowRow(rs);
      expect(row).toMatchObject({
        status: "code_issued",
        upstream_nonce: null,
        upstream_code_verifier: null,
      });
      // The upstream asserted email_verified for an allowlisted subject, so the email is verified.
      // The shared bind stores the claims as a JSON string inside jsonb; read them as the token
      // endpoint does.
      const claims = typeof row.claims === "string" ? JSON.parse(row.claims) : row.claims;
      expect(claims).toEqual({
        sub: "google-oauth2|1234567890",
        email: "member@example.com",
        email_verified: true,
      });

      const tok = await handleToken(
        new Request("https://as/oauth/token", {
          method: "POST",
          body: new URLSearchParams({
            grant_type: "authorization_code",
            code,
            code_verifier: VERIFIER,
            client_id: "cli",
          }),
        }),
        db,
      );
      expect(tok.status).toBe(200);
      const { access_token } = (await tok.json()) as { access_token: string };
      const { payload } = await jwtVerify(access_token, createLocalJWKSet(await getPublicJwks()), {
        issuer: AS_ISSUER,
      });
      expect(payload.sub).toBe("google-oauth2|1234567890");
      expect(payload.email).toBe("member@example.com");
      expect(payload.email_verified).toBe(true);
    });

    // The witnesses for the email_verified rule: what the callback sends the principal resolve, and
    // what the flow records for the token endpoint, for each shape of login.
    it.each<[string, string, unknown, boolean]>([
      ["an allowlisted subject the upstream verified", "google-oauth2|g-1", true, true],
      [
        "an allowlisted subject with no email_verified claim",
        "google-oauth2|g-1",
        undefined,
        false,
      ],
      ["an allowlisted subject the upstream did not verify", "google-oauth2|g-1", false, false],
      ["a subject outside the allowlist the upstream verified", "auth0|a-1", true, false],
    ])("sends the resolve %s with the sub unchanged", async (_why, sub, asserted, expected) => {
      vi.stubEnv("INTERNAL_RESOLVE_URL", RESOLVE_URL);
      vi.stubEnv("INTERNAL_RECONCILE_SECRET", "resolve-secret-for-tests");
      stub.idToken = (n) => signIdToken({ ...goodClaims(n), sub, email_verified: asserted });
      const { rs, code } = await startSignIn();
      expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe("signed in");

      const resolves = stub.calls.filter((c) => c.url === RESOLVE_URL);
      expect(resolves).toHaveLength(1);
      expect(JSON.parse(String(resolves[0]?.init?.body))).toEqual({
        external_user_id: sub,
        email: "member@example.com",
        email_verified: expected,
      });
      const row = await flowRow(rs);
      const claims = typeof row.claims === "string" ? JSON.parse(row.claims) : row.claims;
      expect(claims).toEqual({ sub, email: "member@example.com", email_verified: expected });
    });

    it("redeems only the newest login's code: a second login supersedes the first", async () => {
      const { rs, code: first } = await startSignIn();
      const { code: second } = await login(rs);
      expect(outcome(await handleOidcCallback(callback(rs, first), db))).toBe("access_denied");
      expect((await flowRow(rs)).status).toBe("pending_oidc");
      expect(outcome(await handleOidcCallback(callback(rs, second), db))).toBe("signed in");
    });

    it("refuses the first login's code by its nonce when the provider does not check PKCE", async () => {
      stub.enforcePkce = false;
      const { rs, code: first } = await startSignIn();
      const { code: second } = await login(rs);
      expect(outcome(await handleOidcCallback(callback(rs, first), db))).toBe("access_denied");
      expect(loggedErrors()).toEqual(["id_token nonce differs from the flow's nonce"]);
      expect(outcome(await handleOidcCallback(callback(rs, second), db))).toBe("signed in");
    });

    it("accepts a token for several audiences whose azp is this client", async () => {
      stub.idToken = (n) =>
        signIdToken({ ...goodClaims(n), aud: [CLIENT_ID, "someone-else"], azp: CLIENT_ID });
      const { rs, code } = await startSignIn();
      expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe("signed in");
    });

    it("authenticates with client_secret_basic when the provider does not list client_secret_post", async () => {
      stub.discovery.token_endpoint_auth_methods_supported = ["client_secret_basic"];
      const { rs, code } = await startSignIn();
      expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe("signed in");
      const tokenCall = stub.calls.find((c) => c.url === TOKEN_URL);
      const headers = tokenCall?.init?.headers as Record<string, string>;
      expect(headers.authorization).toBe(
        `Basic ${Buffer.from(`${CLIENT_ID}:${CLIENT_SECRET}`).toString("base64")}`,
      );
      expect(new URLSearchParams(String(tokenCall?.init?.body)).has("client_secret")).toBe(false);
    });

    const now = () => Math.floor(Date.now() / 1000);
    // Each case names the reason its rejection must log, so a case cannot pass on another check.
    it.each<[string, (nonce: string) => Promise<string>, string]>([
      [
        "a nonce other than the flow's",
        (n) => signIdToken({ ...goodClaims(n), nonce: "other" }),
        "id_token nonce differs from the flow's nonce",
      ],
      [
        "no nonce",
        (n) => signIdToken({ ...goodClaims(n), nonce: undefined }),
        'missing required "nonce" claim',
      ],
      [
        "another audience",
        (n) => signIdToken({ ...goodClaims(n), aud: "someone-else" }),
        'unexpected "aud" claim value',
      ],
      [
        "several audiences and no azp",
        (n) => signIdToken({ ...goodClaims(n), aud: [CLIENT_ID, "someone-else"] }),
        "id_token azp is not this client",
      ],
      [
        "an azp of another client",
        (n) => signIdToken({ ...goodClaims(n), azp: "someone-else" }),
        "id_token azp is not this client",
      ],
      [
        "another issuer",
        (n) => signIdToken({ ...goodClaims(n), iss: "https://upstream.example.com" }),
        'unexpected "iss" claim value',
      ],
      [
        "an expired exp",
        (n) => signIdToken({ ...goodClaims(n), iat: now() - 300, exp: now() - 120 }),
        '"exp" claim timestamp check failed',
      ],
      [
        "no email",
        (n) => signIdToken({ ...goodClaims(n), email: undefined }),
        "id_token carries no email",
      ],
      [
        "no iat",
        (n) => signIdToken({ ...goodClaims(n), iat: undefined }),
        'missing required "iat" claim',
      ],
      [
        "an iat older than a pending flow",
        (n) => signIdToken({ ...goodClaims(n), iat: now() - 1200, exp: now() + 300 }),
        '"iat" claim timestamp check failed (too far in the past)',
      ],
      [
        "an iat in the future",
        (n) => signIdToken({ ...goodClaims(n), iat: now() + 600 }),
        '"iat" claim timestamp check failed (it should be in the past)',
      ],
      [
        "an nbf in the future",
        (n) => signIdToken({ ...goodClaims(n), nbf: now() + 600 }),
        '"nbf" claim timestamp check failed',
      ],
      [
        "a signature by a key outside the JWKS",
        async (n) =>
          signIdToken(goodClaims(n), {
            key: (await generateKeyPair("RS256")).privateKey,
          }),
        "signature verification failed",
      ],
      [
        "an HS256 signature keyed by the client secret",
        (n) =>
          new SignJWT(goodClaims(n))
            .setProtectedHeader({ alg: "HS256", kid: UPSTREAM_KID })
            .sign(new TextEncoder().encode(CLIENT_SECRET)),
        '"alg" (Algorithm) Header Parameter value not allowed',
      ],
    ])("rejects an id_token with %s and binds no code", async (_why, idToken, reason) => {
      stub.idToken = idToken;
      const { rs, code } = await startSignIn();
      const res = await handleOidcCallback(callback(rs, code), db);
      expect(outcome(res)).toBe("access_denied");
      expect(loggedErrors()).toEqual([reason]);
      expect((await flowRow(rs)).status).toBe("pending_oidc");
    });

    // The accepted iat window is a pending flow's lifetime (600 s) back and nothing forward, each
    // widened by the 60 s clock tolerance; each case sits 30 s from an edge.
    // A refused case names the reason it must log; an accepted one logs no rejection.
    it.each<[string, number, string, string | null]>([
      ["inside the skew allowance past the flow's lifetime", -630, "signed in", null],
      [
        "past the flow's lifetime and the skew allowance",
        -690,
        "access_denied",
        '"iat" claim timestamp check failed (too far in the past)',
      ],
      ["ahead of the clock within the skew allowance", 30, "signed in", null],
      [
        "ahead of the clock past the skew allowance",
        90,
        "access_denied",
        '"iat" claim timestamp check failed (it should be in the past)',
      ],
    ])("an iat %s is answered as expected", async (_why, offset, expected, reason) => {
      stub.idToken = (n) => signIdToken({ ...goodClaims(n), iat: now() + offset });
      const { rs, code } = await startSignIn();
      expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe(expected);
      if (reason === null) {
        expect(errorLog.mock.calls.map((call) => call[1])).not.toContain(
          "OIDC callback: sign-in rejected",
        );
      } else {
        expect(loggedErrors()).toEqual([reason]);
      }
    });

    it.each<[string, () => Response | Promise<Response>, string, string]>([
      [
        "an error status",
        () => new Response("upstream failure", { status: 500 }),
        "OIDC token endpoint answered 500",
        "temporarily_unavailable",
      ],
      [
        "a refusal of this server's own credentials",
        () => Response.json({ error: "invalid_client" }, { status: 401 }),
        "OIDC token endpoint answered 401",
        "temporarily_unavailable",
      ],
      [
        "a refusal of this server's own credentials with status 400",
        () => Response.json({ error: "invalid_client" }, { status: 400 }),
        "OIDC token endpoint answered 400",
        "temporarily_unavailable",
      ],
      [
        "a rate limit",
        () => new Response("slow down", { status: 429 }),
        "OIDC token endpoint answered 429",
        "temporarily_unavailable",
      ],
      [
        "nothing before the timeout",
        () => Promise.reject(new DOMException("timed out", "TimeoutError")),
        "timed out",
        "temporarily_unavailable",
      ],
      [
        "a refusal of the code",
        () => Response.json({ error: "invalid_grant" }, { status: 400 }),
        "OIDC token endpoint answered 400",
        "access_denied",
      ],
      [
        "no id_token",
        () => Response.json({ access_token: "a", token_type: "Bearer" }),
        "OIDC token response carries no id_token",
        "access_denied",
      ],
      [
        "a body that is not JSON",
        () => new Response("secret-bearing-body {"),
        "OIDC token endpoint answered a body that is not JSON",
        "temporarily_unavailable",
      ],
    ])(
      "answers a token endpoint that gives %s, and binds no code",
      async (_why, answer, reason, expected) => {
        stub.tokenResponse = answer;
        const { rs, code } = await startSignIn();
        expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe(expected);
        // The fixed message only: never the body the endpoint answered.
        expect(loggedErrors()).toEqual([reason]);
        expect((await flowRow(rs)).status).toBe("pending_oidc");
      },
    );

    it("refuses the login when discovery answers a body that is not JSON, without quoting it", async () => {
      const rs = relayStateOf(await handleAuthorize(authorizeRequest(), db));
      stub.discoveryResponse = () => new Response("secret-bearing-body {");
      const res = await handleOidcLogin(new Request(`https://as/oauth/oidc/login?rs=${rs}`), db);
      expect(outcome(res)).toBe("temporarily_unavailable");
      expect(loggedErrors()).toEqual(["OIDC discovery answered a body that is not JSON"]);
    });

    it("never follows a redirect from discovery or the token endpoint", async () => {
      const { rs, code } = await startSignIn();
      expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe("signed in");
      for (const url of [DISCOVERY_URL, TOKEN_URL]) {
        const call = stub.calls.find((c) => c.url === url);
        expect(call?.init?.redirect).toBe("error");
      }
    });

    it("says sign-in is unavailable when the connector is deactivated between login and callback", async () => {
      const { rs, code } = await startSignIn();
      await sql`UPDATE kb_oidc_idp SET is_active = false`;
      expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe(
        "temporarily_unavailable",
      );
      expect(stub.calls.some((c) => c.url === TOKEN_URL)).toBe(false);
      expect((await flowRow(rs)).status).toBe("pending_oidc");
    });

    it("refuses a callback for an expired flow without calling the token endpoint", async () => {
      const { rs, code } = await startSignIn();
      await sql`UPDATE kb_oauth_flow SET expires_at = now() - interval '1 second'
                WHERE relay_state = ${rs}`;
      expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe("page 400");
      expect(stub.calls.some((c) => c.url === TOKEN_URL)).toBe(false);
    });

    it("says sign-in is unavailable when the discovery document names another issuer", async () => {
      const { rs, code } = await startSignIn();
      clearUpstreamCaches();
      stub.discovery.issuer = "https://upstream.example.com";
      const res = await handleOidcCallback(callback(rs, code), db);
      expect(outcome(res)).toBe("temporarily_unavailable");
      expect(stub.calls.some((c) => c.url === TOKEN_URL)).toBe(false);
      expect((await flowRow(rs)).status).toBe("pending_oidc");
    });

    it("refuses the login itself when the discovery document names another issuer", async () => {
      stub.discovery.issuer = "https://upstream.example.com";
      const rs = relayStateOf(await handleAuthorize(authorizeRequest(), db));
      const res = await handleOidcLogin(new Request(`https://as/oauth/oidc/login?rs=${rs}`), db);
      expect(outcome(res)).toBe("temporarily_unavailable");
    });

    it("refuses the login when the discovery document names a non-https endpoint", async () => {
      stub.discovery.authorization_endpoint = "http://upstream.example.com/authorize";
      const rs = relayStateOf(await handleAuthorize(authorizeRequest(), db));
      const res = await handleOidcLogin(new Request(`https://as/oauth/oidc/login?rs=${rs}`), db);
      expect(outcome(res)).toBe("temporarily_unavailable");
    });

    it("answers an unknown state with the page, without calling the token endpoint", async () => {
      await startSignIn();
      const unknown = await handleOidcCallback(callback("not-a-relay-state", "any-code"), db);
      expect(outcome(unknown)).toBe("page 400");
      expect(stub.calls.some((c) => c.url === TOKEN_URL)).toBe(false);
    });

    describe("a sign-in that fails", () => {
      /** The provider's redirect back with an error, in the test's browser unless told otherwise. */
      function errorCallback(rs: string, error: string, cookie = cookieHeader()): Request {
        const params = new URLSearchParams({
          error,
          error_description: "<b>UPSTREAM-TEXT</b>",
          state: rs,
        });
        return new Request(`${CALLBACK}?${params}`, { headers: cookie ? { cookie } : {} });
      }

      it.each([
        ["access_denied", "access_denied"],
        ["login_required", "access_denied"],
        ["temporarily_unavailable", "temporarily_unavailable"],
        ["server_error", "temporarily_unavailable"],
        ["unauthorized_client", "temporarily_unavailable"],
      ])("tells the client when the provider answers %s", async (error, expected) => {
        const { rs, code } = await startSignIn();
        const res = await handleOidcCallback(errorCallback(rs, error), db);
        expect(outcome(res)).toBe(expected);
        expect(res.headers.get("location")).not.toContain("UPSTREAM-TEXT");
        expect(stub.calls.some((c) => c.url === TOKEN_URL)).toBe(false);
        // The flow is as it was: the provider's real answer still finishes it.
        expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe("signed in");
      });

      it.each([
        ["access_denied", 400, /cancelled or refused/],
        ["server_error", 503, /not available right now/],
      ])(
        "shows a browser that cannot finish the sign-in only the page (%s)",
        async (error, status, says) => {
          const { rs } = await startSignIn();
          for (const request of [
            errorCallback(rs, error, ""),
            errorCallback("not-a-relay-state", error),
          ]) {
            const res = await handleOidcCallback(request, db);
            expect(outcome(res)).toBe(`page ${status}`);
            const page = await res.text();
            expect(page).toMatch(says);
            expect(page).not.toContain("UPSTREAM-TEXT");
          }
        },
      );

      it.each<[string, () => Response | Promise<Response>]>([
        ["an error status", () => new Response("", { status: 500 })],
        ["something other than a key set", () => Response.json({ nothing: true })],
        ["nothing", () => Promise.reject(new TypeError("fetch failed"))],
      ])("is unavailable, not rejected, when the provider's keys answer %s", async (_why, keys) => {
        stub.jwksResponse = keys;
        const { rs, code } = await startSignIn();
        expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe(
          "temporarily_unavailable",
        );
      });

      it("is unavailable when discovery does not answer, at the login and at the callback", async () => {
        const { rs, code } = await startSignIn();
        clearUpstreamCaches();
        stub.discoveryResponse = () => Promise.reject(new TypeError("fetch failed"));
        expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe(
          "temporarily_unavailable",
        );
        const next = relayStateOf(await handleAuthorize(authorizeRequest(), db));
        const res = await handleOidcLogin(
          new Request(`https://as/oauth/oidc/login?rs=${next}`),
          db,
        );
        expect(outcome(res)).toBe("temporarily_unavailable");
      });

      it("sends nobody to an address no longer registered for the client", async () => {
        const { rs, code } = await startSignIn();
        stub.tokenResponse = () => new Response("", { status: 500 });
        for (const clients of [
          JSON.stringify({ cli: ["https://elsewhere.example.test/cb"], other: [REDIRECT_URI] }),
          "not json",
        ]) {
          vi.stubEnv("AS_CLIENTS", clients);
          expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe("page 503");
        }
      });

      it("shows the page when this server's own store does not answer", async () => {
        const broken = (() => Promise.reject(new Error("store down"))) as unknown as NeonClient;
        expect(outcome(await handleOidcCallback(callback("rs", "c"), broken))).toBe("page 503");
        const login = new Request("https://as/oauth/oidc/login?rs=rs");
        expect(outcome(await handleOidcLogin(login, broken))).toBe("page 503");
      });

      it.each([
        ["the bind", "code_issued"],
        ["the connector read", "kb_oidc_idp"],
      ])("tells the client when only %s fails", async (_why, statement) => {
        const { rs, code } = await startSignIn();
        const failing = ((strings: TemplateStringsArray, ...values: unknown[]) =>
          strings.join("").includes(statement)
            ? Promise.reject(new Error("store down"))
            : (db as unknown as (s: TemplateStringsArray, ...v: unknown[]) => unknown)(
                strings,
                ...values,
              )) as unknown as NeonClient;
        expect(outcome(await handleOidcCallback(callback(rs, code), failing))).toBe(
          "temporarily_unavailable",
        );
      });
    });

    it("binds a flow once: a second callback for the same state is refused", async () => {
      const { rs, code } = await startSignIn();
      expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe("signed in");
      expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe("page 400");
    });

    describe("a sign-in finishes only in the browser that started it", () => {
      const NOT_THIS_BROWSER = /not started in this browser/;

      it("sets a short-lived __Host- cookie at login and removes it once the sign-in is done", async () => {
        const rs = relayStateOf(await handleAuthorize(authorizeRequest(), db));
        const res = await handleOidcLogin(new Request(`https://as/oauth/oidc/login?rs=${rs}`), db);
        const set = res.headers.getSetCookie();
        expect(set).toHaveLength(1);
        expect(set[0]).toMatch(
          /^__Host-temper_oidc_[\w-]{22}=\d+\.[\w-]{43}; Path=\/; Max-Age=600; HttpOnly; SameSite=Lax; Secure$/,
        );
        storeCookies(res);
        const code = issueUpstreamCode(new URL(res.headers.get("location") as string));

        const done = await handleOidcCallback(callback(rs, code), db);
        expect(done.status).toBe(302);
        const name = (set[0] as string).split("=")[0];
        expect(done.headers.getSetCookie()).toEqual([
          `${name}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax; Secure`,
        ]);
      });

      it("refuses the callback in a browser without the cookie, and leaves the flow to the one with it", async () => {
        const { rs, code } = await startSignIn();
        const elsewhere = await handleOidcCallback(callback(rs, code, ""), db);
        expect(elsewhere.status).toBe(400);
        expect(await elsewhere.text()).toMatch(NOT_THIS_BROWSER);
        // Nothing was spent: not the upstream code, not the flow.
        expect(stub.calls.some((c) => c.url === TOKEN_URL)).toBe(false);
        expect((await flowRow(rs)).status).toBe("pending_oidc");

        expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe("signed in");
      });

      it("refuses a cookie that is not this flow's own", async () => {
        const { rs, code } = await startSignIn();
        const [name, value] = [...jar][0] as [string, string];
        const [startedAt, mac] = value.split(".") as [string, string];
        jar = new Map();
        await startSignIn();
        const otherValue = [...jar.values()][0] as string;
        const publicChallenge = stub.codes.get(code)?.challenge as string;

        for (const wrong of [
          cookieHeader(), // another sign-in's cookie, as it stands
          `${name}=${otherValue}`, // another sign-in's value under this flow's name
          `${name}=${Number(startedAt) + 1}.${mac}`, // this flow's, with its start time changed
          `${name}=${startedAt}.${publicChallenge}`, // made from what the provider was sent
          `${name}=${startedAt}`,
          `${name}=`,
        ]) {
          const res = await handleOidcCallback(callback(rs, code, wrong), db);
          expect(res.status, wrong).toBe(400);
          expect(await res.text(), wrong).toMatch(NOT_THIS_BROWSER);
        }
        expect(stub.calls.some((c) => c.url === TOKEN_URL)).toBe(false);
        expect(outcome(await handleOidcCallback(callback(rs, code, `${name}=${value}`), db))).toBe(
          "signed in",
        );
      });

      it("accepts only the newest visit's cookie when the same sign-in is opened twice", async () => {
        const { rs } = await startSignIn();
        const firstVisit = cookieHeader();
        const { code } = await login(rs);
        const stale = await handleOidcCallback(callback(rs, code, firstVisit), db);
        expect(stale.status).toBe(400);
        expect(await stale.text()).toMatch(NOT_THIS_BROWSER);
        expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe("signed in");
      });

      it("finishes two sign-ins started in two tabs, in either order", async () => {
        const first = await startSignIn();
        const second = await startSignIn();
        expect(jar.size).toBe(2);
        for (const tab of [second, first]) {
          const res = await handleOidcCallback(callback(tab.rs, tab.code), db);
          expect(res.status).toBe(302);
          storeCookies(res);
        }
        expect(jar.size).toBe(0);
      });

      it("uses a cookie a browser stores over http when the issuer is a loopback address", async () => {
        vi.stubEnv("AS_ISSUER", "http://localhost:3000");
        const { rs, code } = await startSignIn();
        const [name] = [...jar.keys()];
        expect(name).toMatch(/^temper_oidc_/);
        const res = await handleOidcCallback(callback(rs, code), db);
        expect(res.status).toBe(302);
        expect(res.headers.get("set-cookie")).not.toContain("Secure");
      });
    });

    describe("a client that requires a fresh sign-in", () => {
      const REMOTE = "https://connector.example.net/api/mcp/auth_callback";
      const seconds = () => Math.floor(Date.now() / 1000);

      beforeEach(() => {
        vi.stubEnv("AS_CLIENTS", JSON.stringify({ cli: [REDIRECT_URI], "mcp-shared": [REMOTE] }));
        vi.stubEnv("MCP_CLIENT_ID", "mcp-shared");
      });

      // The clock is held still, so each offset is from the login and from now alike. The accepted
      // window is 60 s of skew before the login and after now.
      it.each<[string, number | string | undefined, string, string | null]>([
        ["at the login", 0, "signed in", null],
        ["just before the login, within the skew allowance", -60, "signed in", null],
        ["just ahead of the clock, within the skew allowance", 60, "signed in", null],
        [
          "before the login",
          -61,
          "access_denied",
          "id_token auth_time is earlier than this sign-in",
        ],
        [
          "a week ago",
          -604_800,
          "access_denied",
          "id_token auth_time is earlier than this sign-in",
        ],
        ["in the future", 61, "access_denied", "id_token auth_time is in the future"],
        [
          "never stated",
          undefined,
          "access_denied",
          "id_token carries no auth_time, and this client requires a fresh sign-in",
        ],
        [
          "not a number",
          "now",
          "access_denied",
          "id_token carries no auth_time, and this client requires a fresh sign-in",
        ],
      ])("with auth_time %s (%s) ends in %s", async (_why, offset, expected, reason) => {
        vi.useFakeTimers({ toFake: ["Date"], now: seconds() * 1000 });
        stub.idToken = (n) =>
          signIdToken({
            ...goodClaims(n),
            auth_time: typeof offset === "number" ? seconds() + offset : offset,
          });
        const { rs, code } = await startSignIn(authorizeRequest("mcp-shared", REMOTE));
        expect(outcome(await handleOidcCallback(callback(rs, code), db), REMOTE)).toBe(expected);
        if (reason !== null) {
          expect(loggedErrors()).toEqual([reason]);
          expect((await flowRow(rs)).status).toBe("pending_oidc");
        }
      });

      it("measures from the login, so time spent at the provider afterwards does not count against it", async () => {
        const { rs, code } = await startSignIn(authorizeRequest("mcp-shared", REMOTE));
        const start = seconds();
        vi.useFakeTimers({ toFake: ["Date"], now: (start + 300) * 1000 });
        stub.idToken = (n) => signIdToken({ ...goodClaims(n), auth_time: start + 5 });
        expect(outcome(await handleOidcCallback(callback(rs, code), db), REMOTE)).toBe("signed in");
      });

      it("holds the website to it only while MCP_CLIENT_ID names no registered client", async () => {
        const UI = "https://ui.example.test/auth/callback";
        vi.stubEnv("AS_CLIENTS", JSON.stringify({ ui: [UI], "mcp-shared": [REMOTE] }));
        const signIn = async (offset: number) => {
          stub.idToken = (n) => signIdToken({ ...goodClaims(n), auth_time: seconds() + offset });
          const { rs, code } = await startSignIn(authorizeRequest("ui", UI));
          return outcome(await handleOidcCallback(callback(rs, code), db), UI);
        };
        expect(await signIn(-604_800)).toBe("signed in");
        vi.stubEnv("MCP_CLIENT_ID", "not-registered");
        expect(await signIn(-604_800)).toBe("access_denied");
        vi.stubEnv("MCP_CLIENT_ID", undefined as unknown as string);
        expect(await signIn(-604_800)).toBe("access_denied");
        expect(await signIn(0)).toBe("signed in");
      });

      it("asks nothing of auth_time for any other client", async () => {
        stub.idToken = (n) => signIdToken({ ...goodClaims(n), auth_time: seconds() - 604_800 });
        const { rs, code } = await startSignIn();
        expect(outcome(await handleOidcCallback(callback(rs, code), db))).toBe("signed in");
      });
    });

    it("never binds a SAML flow, and the SAML bind never takes an OIDC flow", async () => {
      await sql`UPDATE kb_oidc_idp SET is_active = false`;
      const samlRs = relayStateOf(await handleAuthorize(authorizeRequest(), db));
      await sql`UPDATE kb_oidc_idp SET is_active = true`;
      expect(outcome(await handleOidcCallback(callback(samlRs, "any-code"), db))).toBe("page 400");
      expect((await flowRow(samlRs)).status).toBe("pending_saml");

      const { rs } = await startSignIn();
      await expect(
        bindCodeToFlow(db, rs, {
          code: "c",
          claims: { sub: "s", email: "e@example.com", email_verified: true },
          expiresAt: new Date(Date.now() + 60_000),
          profileId: null,
        }),
      ).rejects.toThrow();
      expect((await flowRow(rs)).status).toBe("pending_oidc");
    });
  });
});
