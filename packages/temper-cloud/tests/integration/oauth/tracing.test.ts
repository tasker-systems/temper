import { createHash } from "node:crypto";
import { fileURLToPath } from "node:url";
import { exportJWK, exportPKCS8, generateKeyPair, SignJWT } from "jose";
import type postgres from "postgres";
import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { clearUpstreamCaches } from "../../../src/oidc/upstream.js";
import { ROUTES, type Route } from "../../../src/tracing.js";
import { loadIdpFixtureCert, makeSignedSamlResponse } from "../../../test-fixtures/saml.js";
import {
  type Collector,
  type ExportedSpan,
  installRequestContext,
  startCollector,
} from "../../helpers/otlp.js";
import { makeTestDb, truncateOauthTables } from "../helpers/oauth-db.js";

/**
 * Drives every sign-in route through its Vercel entry point, against a real database, with a marker
 * in every input, and reads what a collector received. Two things are asserted of every request:
 * its span says how it ended, and nothing the request carried, or the server made for it, was sent.
 */

/** The Neon driver cannot reach a local Postgres; the tests' `postgres` client stands in for it. */
const driver = vi.hoisted(() => ({ query: undefined as unknown }));
vi.mock("@neondatabase/serverless", () => ({ neon: () => driver.query }));

type Handler = (req: Request) => Promise<Response>;
type Entry = Partial<Record<"GET" | "POST", Handler>>;
const ENTRIES: Record<Route, () => Promise<Entry>> = {
  "/.well-known/oauth-authorization-server": () =>
    import("../../../../../api/oauth/authorization-server.js"),
  "/api/auth/cli-callback": () => import("../../../../../api/auth/cli-callback.js"),
  "/api/auth/mcp-callback": () => import("../../../../../api/auth/mcp-callback.js"),
  "/oauth/authorize": () => import("../../../../../api/oauth/authorize.js"),
  "/oauth/clients": () => import("../../../../../api/oauth/clients.js"),
  "/oauth/jwks": () => import("../../../../../api/oauth/jwks.js"),
  "/oauth/logout": () => import("../../../../../api/oauth/logout.js"),
  "/oauth/oidc/callback": () => import("../../../../../api/oauth/oidc/callback.js"),
  "/oauth/oidc/login": () => import("../../../../../api/oauth/oidc/login.js"),
  "/oauth/oidc/logout-callback": () => import("../../../../../api/oauth/oidc/logout-callback.js"),
  "/oauth/saml/acs": () => import("../../../../../api/oauth/saml/acs.js"),
  "/oauth/saml/login": () => import("../../../../../api/oauth/saml/login.js"),
  "/oauth/saml/metadata": () => import("../../../../../api/oauth/saml/metadata.js"),
  "/oauth/token": () => import("../../../../../api/oauth/token.js"),
};

/** Every attribute an exported span may carry. Written out here, so that adding one is a decision. */
const ALLOWED = new Set([
  "method",
  "http.route",
  "status",
  "latency_ms",
  "outcome",
  "error_code",
  "grant_type",
  "client_id",
  "trace_id",
  "parent_span_id",
  "trace_sampled",
  "peer.service",
  "db.system.name",
  "db.operation.name",
  "db.collection.name",
  "db.response.status_code",
]);

const MARK = "MARKER";
const m = (name: string) => `${MARK}-${name}`;

const AS_HOST = "marker-as.test";
const REDIRECT_URI = "http://localhost:9999/marker-cb";
const UPSTREAM = "https://marker-upstream.test";
const UPSTREAM_KID = "marker-kid";
const API = "https://marker-api.test";
const AUTH0 = "https://marker-tenant.test";
const VERIFIER = m(`verifier-${"v".repeat(50)}`);
const CHALLENGE = createHash("sha256").update(VERIFIER).digest("base64url");
const MACHINE_ID = "machine-client-1";
const SP_ENTITY_ID = "https://marker-sp.test/metadata";
const ACS_URL = "https://marker-sp.test/acs";
const CERTS_DIR = fileURLToPath(new URL("../../../test-fixtures/certs/", import.meta.url));

/** Fixed words of the protocol, which a response may carry and a span may too. */
const PUBLIC_FIELDS = new Set(["error", "client_id", "grant_types", "grant_types_supported"]);

describe("what the sign-in routes export", () => {
  let sql: postgres.Sql;
  let collector: Collector;
  let platform: ReturnType<typeof installRequestContext>;
  let idpCertPem: string;
  let idpKeyPem: string;
  let upstreamKey: Awaited<ReturnType<typeof generateKeyPair>>["privateKey"];
  let upstreamJwk: Record<string, unknown>;
  /** What the outside world was asked, with the trace header each call carried. */
  let calls: { url: string; traceparent: string | null }[];
  /** Answers that replace the stub's own, by URL prefix. */
  let answers: Map<string, () => Response | Promise<Response>>;
  /** The nonce of the sign-in in progress, which the provider puts in its id_token. */
  let nonce = "";
  /** Every value that must not be exported, besides anything carrying the marker. */
  const secrets = new Set<string>();
  /** The outcomes each route has been seen to end with. */
  const seen = new Map<string, Set<string>>();

  const url = (route: string, params: Record<string, string> = {}) =>
    `https://${AS_HOST}${route}?${new URLSearchParams(params)}`;
  const get = (route: string, params: Record<string, string> = {}, headers = {}) =>
    new Request(url(route, params), { headers: { "user-agent": m("agent"), ...headers } });
  const post = (route: string, form: Record<string, string>, headers = {}) =>
    new Request(url(route, { q: m("query") }), {
      method: "POST",
      headers: { cookie: m("cookie"), ...headers },
      body: new URLSearchParams(form),
    });

  function harvest(name: string, value: unknown): void {
    if (typeof value === "string" && value.length >= 12 && !PUBLIC_FIELDS.has(name)) {
      secrets.add(value);
    } else if (typeof value === "object" && value !== null) {
      for (const [key, inner] of Object.entries(value)) {
        harvest(Array.isArray(value) ? name : key, inner);
      }
    }
  }

  /** Collects what the server made for this request: tokens, codes, state, cookies, addresses. */
  async function harvestResponse(res: Response): Promise<void> {
    const location = res.headers.get("location");
    if (location) {
      const target = new URL(location, `https://${AS_HOST}`);
      harvest("location", target.host);
      for (const [name, value] of target.searchParams) {
        harvest(name, value);
      }
    }
    for (const cookie of res.headers.getSetCookie()) {
      harvest("cookie", cookie.split(";")[0]?.split("=")[1]);
    }
    const body = await res.clone().text();
    try {
      harvest("body", JSON.parse(body));
    } catch {
      harvest("body", body);
    }
  }

  interface Served {
    res: Response;
    root: ExportedSpan;
    children: ExportedSpan[];
  }

  /** Sends one request through its entry point and reads what was exported for it. */
  async function serve(route: Route, req: Request): Promise<Served & { threw: boolean }> {
    collector.clear();
    calls = [];
    const handler = (await ENTRIES[route]())[req.method as "GET" | "POST"] as Handler;
    let res = new Response(null, { status: 500 });
    let threw = false;
    try {
      res = await handler(req);
    } catch {
      threw = true;
    }
    await harvestResponse(res);
    await Promise.all(platform.held.splice(0));

    const spans = collector.spans();
    const [root, ...others] = spans.filter((span) => span.kind === 2);
    expect(others).toEqual([]);
    if (!root) {
      throw new Error("no server span was exported");
    }
    const children = spans.filter((span) => span.kind === 3);
    expect(spans).toHaveLength(1 + children.length);
    for (const child of children) {
      expect(child.parentSpanId).toBe(root.spanId);
      expect(child.traceId).toBe(root.traceId);
    }
    for (const span of spans) {
      expect(Object.keys(span.attributes).filter((name) => !ALLOWED.has(name))).toEqual([]);
      expect([span.events, span.links, span.statusMessage]).toEqual([0, 0, ""]);
      expect(span.service).toBe("temper-sign-in");
    }
    expect(root.name).toBe(`${req.method} ${route}`);
    expect(root.attributes).toMatchObject({
      method: req.method,
      "http.route": route,
      status: res.status,
    });
    expect(root.attributes.latency_ms).toBeGreaterThanOrEqual(0);
    expect(root.status).toBe(root.attributes.outcome === "failed" ? 2 : 0);

    const sent = Buffer.concat(collector.bodies).toString("latin1");
    expect(sent.toLowerCase()).not.toContain(MARK.toLowerCase());
    expect([...secrets].filter((secret) => sent.includes(secret))).toEqual([]);

    const outcomes = seen.get(route) ?? new Set();
    seen.set(route, outcomes.add(root.attributes.outcome === "ok" ? "ok" : "not ok"));
    return { res, root, children, threw };
  }

  async function ok(route: Route, req: Request, facts: Record<string, unknown> = {}) {
    const served = await serve(route, req);
    expect(served.root.attributes).toMatchObject({ outcome: "ok", ...facts });
    expect(served.root.attributes).not.toHaveProperty("error_code");
    return served;
  }

  async function bad(
    route: Route,
    req: Request,
    outcome: "refused" | "failed",
    error_code: string,
    facts: Record<string, unknown> = {},
  ) {
    const served = await serve(route, req);
    expect(served.root.attributes).toMatchObject({ outcome, error_code, ...facts });
    return served;
  }

  const names = (served: Served) => served.children.map((child) => child.name);
  const child = (served: Served, name: string) =>
    served.children.find((span) => span.name === name) as ExportedSpan;

  const authorize = (over: Record<string, string> = {}) =>
    get("/oauth/authorize", {
      response_type: "code",
      client_id: "cli",
      redirect_uri: REDIRECT_URI,
      code_challenge: CHALLENGE,
      code_challenge_method: "S256",
      state: m("state"),
      ...over,
    });

  async function startFlow(): Promise<string> {
    const { res } = await ok("/oauth/authorize", authorize(), { client_id: "cli" });
    return new URL(res.headers.get("location") as string, `https://${AS_HOST}`).searchParams.get(
      "rs",
    ) as string;
  }

  function assertion(assertionId = `_${m(`assertion-${Math.random()}`)}`): string {
    return makeSignedSamlResponse({
      spEntityId: SP_ENTITY_ID,
      acsUrl: ACS_URL,
      nameId: m("subject"),
      attributes: { email: `${m("person")}@example.test`, uid: m("subject"), groups: m("group") },
      idpKeyPem,
      idpCertPem,
      assertionId,
    }).samlResponseB64;
  }

  const acs = (rs: string, samlResponse = assertion()) =>
    post("/oauth/saml/acs", { SAMLResponse: samlResponse, RelayState: rs });

  async function insertConnector() {
    await sql`INSERT INTO kb_oidc_idp (connector_key, is_active, issuer, client_id, provider_tag,
                verified_email_sub_prefixes)
              VALUES ('upstream', true, ${`${UPSTREAM}/`}, ${m("upstream-client")}, 'test-provider',
                ${[MARK]})`;
  }

  /** authorize, then the provider login; answers the relay state and the browser's cookie. */
  async function startOidc(): Promise<{ rs: string; cookie: string }> {
    const rs = await startFlow();
    const { res } = await ok("/oauth/oidc/login", get("/oauth/oidc/login", { rs }));
    nonce = new URL(res.headers.get("location") as string).searchParams.get("nonce") as string;
    return { rs, cookie: res.headers.getSetCookie()[0]?.split(";")[0] as string };
  }

  const callback = (rs: string, cookie: string, over: Record<string, string> = {}) =>
    get("/oauth/oidc/callback", { state: rs, code: m("upstream-code"), ...over }, { cookie });

  const codeGrant = (code: string, over: Record<string, string> = {}) =>
    post("/oauth/token", {
      grant_type: "authorization_code",
      code,
      code_verifier: VERIFIER,
      client_id: "cli",
      ...over,
    });

  /** Asks each SAML route for something, with no SAML connection active. */
  async function samlNotInUse() {
    const code = "no_active_connection";
    const login = get("/oauth/saml/login", { rs: m("rs") });
    await bad("/oauth/saml/acs", acs(m("rs")), "refused", code, { status: 503 });
    await bad("/oauth/saml/login", login, "refused", code, { status: 503 });
    const metadata = get("/oauth/saml/metadata");
    await bad("/oauth/saml/metadata", metadata, "refused", code, { status: 503 });
  }

  /** Opens the provider login with no connector active. A flow it knows is answered at its app. */
  async function oidcNotInUse(rs = m("rs"), status = 503) {
    const login = get("/oauth/oidc/login", { rs });
    await bad("/oauth/oidc/login", login, "refused", "no_active_connection", { status });
  }

  beforeAll(async () => {
    const signing = await generateKeyPair("Ed25519", { extractable: true });
    const upstream = await generateKeyPair("RS256", { extractable: true });
    upstreamKey = upstream.privateKey;
    upstreamJwk = { ...(await exportJWK(upstream.publicKey)), kid: UPSTREAM_KID, alg: "RS256" };
    const signingKey = await exportPKCS8(signing.privateKey);
    idpCertPem = loadIdpFixtureCert(`${CERTS_DIR}idp-cert.pem`);
    idpKeyPem = loadIdpFixtureCert(`${CERTS_DIR}idp-key.pem`);

    ({ sql } = makeTestDb());
    driver.query = sql;
    collector = await startCollector();
    platform = installRequestContext();
    for (const [name, value] of Object.entries({
      OTEL_EXPORTER_OTLP_ENDPOINT: collector.endpoint,
      OTEL_EXPORTER_OTLP_TRACES_ENDPOINT: undefined,
      OTEL_SDK_DISABLED: undefined,
      OTEL_SERVICE_NAME: undefined,
      DATABASE_URL: "postgres://unused",
      AS_SIGNING_KEY_PKCS8: signingKey,
      AS_SIGNING_KID: m("kid"),
      AS_AUDIENCE: `https://${m("audience")}`,
      MCP_AUDIENCE: undefined,
      AS_CLIENT_LIFETIMES: undefined,
      INTERNAL_RESOLVE_URL: `${API}/internal/principal/resolve`,
      INTERNAL_RECONCILE_URL: `${API}/internal/saml/reconcile`,
      INTERNAL_RECONCILE_SECRET: m("internal-secret"),
      AUTH_PROVIDER_NAME: "test-provider",
      AS_OIDC_CLIENT_SECRET: m("upstream-secret"),
      AS_POST_LOGOUT_REDIRECTS: JSON.stringify({ cli: [`https://${m("landing")}/`] }),
      MCP_BASE_URL: `https://${AS_HOST}`,
      AUTH_ISSUER: `${AUTH0}/`,
      AUTH_AUDIENCE: `https://${m("auth0-audience")}`,
      MCP_PROXY_SECRET: m("p".repeat(48)),
      MCP_CLIENT_ID: "mcp-shared",
      AS_DCR_CONNECT_ENABLED: "true",
    })) {
      vi.stubEnv(name, value as string);
    }
    await sql`DELETE FROM kb_machine_clients WHERE client_id = ${MACHINE_ID}`;
  });

  afterAll(async () => {
    platform.remove();
    vi.unstubAllEnvs();
    vi.unstubAllGlobals();
    await collector.close();
    await sql.end();
  });

  beforeEach(async () => {
    await truncateOauthTables(sql);
    clearUpstreamCaches();
    driver.query = sql;
    vi.stubEnv("AS_ISSUER", `https://${AS_HOST}`);
    vi.stubEnv("AS_CLIENTS", JSON.stringify({ cli: [REDIRECT_URI] }));
    await sql`INSERT INTO kb_saml_idp (idp_key, is_active, idp_cert, idp_sso_url, idp_entity_id,
                sp_entity_id, acs_url, nameid_format, email_attr, stable_id_attr, groups_attr)
              VALUES ('test', true, ${idpCertPem}, 'https://marker-idp.test/sso',
                'https://marker-idp.test/metadata', ${SP_ENTITY_ID}, ${ACS_URL},
                'urn:oasis:names:tc:SAML:2.0:nameid-format:persistent', 'email', 'uid', 'groups')`;
    answers = new Map();
    calls = [];
    vi.stubGlobal("fetch", async (input: string | URL, init?: RequestInit) => {
      const target = String(input);
      calls.push({ url: target, traceparent: new Headers(init?.headers).get("traceparent") });
      for (const [prefix, answer] of answers) {
        if (target.startsWith(prefix)) {
          return answer();
        }
      }
      switch (target) {
        case `${UPSTREAM}/.well-known/openid-configuration`:
          return Response.json({
            issuer: `${UPSTREAM}/`,
            authorization_endpoint: `${UPSTREAM}/authorize`,
            token_endpoint: `${UPSTREAM}/token`,
            jwks_uri: `${UPSTREAM}/jwks`,
          });
        case `${UPSTREAM}/jwks`:
          return Response.json({ keys: [upstreamJwk] });
        case `${UPSTREAM}/token`: {
          const now = Math.floor(Date.now() / 1000);
          const id_token = await new SignJWT({
            iss: `${UPSTREAM}/`,
            aud: m("upstream-client"),
            sub: m("subject"),
            email: `${m("person")}@example.test`,
            email_verified: true,
            nonce,
            iat: now,
            exp: now + 300,
          })
            .setProtectedHeader({ alg: "RS256", kid: UPSTREAM_KID })
            .sign(upstreamKey);
          secrets.add(id_token);
          return Response.json({ id_token });
        }
        case `${API}/internal/principal/resolve`:
          return Response.json({ profile_id: null });
        case `${API}/internal/saml/reconcile`:
          return new Response(null, { status: 204 });
        case `${AUTH0}/oauth/token`:
          return Response.json({ access_token: m("auth0-token"), refresh_token: m("auth0-rt") });
        default:
          throw new Error(`unexpected call to ${target}`);
      }
    });
  });

  describe("with Temper's own sign-in server", () => {
    it("metadata and keys", async () => {
      const metadata = "/.well-known/oauth-authorization-server";
      await ok(metadata, get(metadata));
      await bad(metadata, get(metadata, { issuer_path: m("path") }), "refused", "not_found");
      await ok("/oauth/jwks", get("/oauth/jwks", { q: m("q") }));
    });

    it("a SAML sign-in, to a refresh and a sign-out", async () => {
      const rs = await startFlow();
      expect(names(await ok("/oauth/saml/login", get("/oauth/saml/login", { rs })))).toEqual([
        "SELECT kb_saml_idp",
      ]);

      const signedIn = await ok("/oauth/saml/acs", acs(rs));
      expect(names(signedIn)).toEqual(
        expect.arrayContaining([
          "INSERT kb_saml_replay",
          "membership reconcile",
          "principal resolve",
          "INSERT kb_internal_call_health",
        ]),
      );
      const code = new URL(signedIn.res.headers.get("location") as string).searchParams.get("code");
      expect(code).toBeTruthy();

      const issued = await ok("/oauth/token", codeGrant(code as string), {
        grant_type: "authorization_code",
        client_id: "cli",
      });
      const { refresh_token } = (await issued.res.json()) as { refresh_token: string };
      const refreshed = await ok(
        "/oauth/token",
        post("/oauth/token", { grant_type: "refresh_token", refresh_token }),
        { grant_type: "refresh_token", client_id: "cli" },
      );
      const next = (await refreshed.res.json()) as { refresh_token: string };
      await ok(
        "/oauth/logout",
        post("/oauth/logout", { refresh_token: next.refresh_token, client_id: "cli" }),
        { client_id: "cli", status: 204 },
      );
      await ok(
        "/oauth/logout",
        get("/oauth/logout", {
          client_id: "cli",
          post_logout_redirect_uri: `https://${m("landing")}/`,
          state: m("logout-state"),
        }),
      );
      await ok("/oauth/saml/metadata", get("/oauth/saml/metadata"));
    });

    it("our own calls carry the trace, naming the span that made them", async () => {
      const served = await ok("/oauth/saml/acs", acs(await startFlow()));
      expect(calls.map((call) => call.url)).toEqual([
        `${API}/internal/saml/reconcile`,
        `${API}/internal/principal/resolve`,
      ]);
      const parentOf = (name: string) =>
        `00-${served.root.traceId}-${child(served, name).spanId}-01`;
      expect(calls.map((call) => call.traceparent)).toEqual([
        parentOf("membership reconcile"),
        parentOf("principal resolve"),
      ]);
      expect(child(served, "membership reconcile").attributes).toEqual({
        "peer.service": "temper-api",
        status: 204,
      });
      // The stub's resolve answers no profile: the sign-in goes on, and the call's span says so.
      expect(child(served, "principal resolve")).toMatchObject({
        status: 2,
        attributes: { status: 200, error_code: "endpoint_error" },
      });
    });

    it("authorize refusals and failures", async () => {
      const stranger = authorize({ client_id: m("stranger") });
      const refused = await bad("/oauth/authorize", stranger, "refused", "unregistered_client");
      expect(refused.root.attributes).not.toHaveProperty("client_id");
      await bad(
        "/oauth/authorize",
        authorize({ response_type: m("type") }),
        "refused",
        "invalid_request",
      );
      await bad(
        "/oauth/authorize",
        authorize({ resource: `https://${m("resource")}` }),
        "refused",
        "resource_not_served",
      );
      vi.stubEnv("AS_CLIENT_LIFETIMES", m("lifetimes"));
      await bad("/oauth/authorize", authorize(), "failed", "misconfigured", { status: 503 });
      vi.stubEnv("AS_CLIENT_LIFETIMES", undefined as unknown as string);

      vi.stubEnv("AS_CLIENTS", m("not-json"));
      const threw = await bad("/oauth/authorize", authorize(), "failed", "unhandled");
      expect(threw.threw).toBe(true);
    });

    it("a database that fails is a store error, on the request and on its statement", async () => {
      const rs = await startFlow();
      driver.query = async () => {
        throw Object.assign(new Error(`${m("statement")} ${m("value")}`), {
          code: "57P01",
          detail: m("detail"),
        });
      };
      const threw = await bad("/oauth/authorize", authorize(), "failed", "store_error");
      expect(threw.threw).toBe(true);
      expect(threw.children).toMatchObject([
        {
          name: "SELECT kb_oidc_idp",
          status: 2,
          attributes: { error_code: "store_error", "db.response.status_code": "57P01" },
        },
      ]);
      // Whatever a driver puts where the SQLSTATE goes is recorded only when it is one.
      driver.query = async () => {
        throw Object.assign(new Error(m("statement")), { code: "EPIPE" });
      };
      const cut = await bad(
        "/oauth/saml/metadata",
        get("/oauth/saml/metadata"),
        "failed",
        "store_error",
      );
      expect(cut.children[0]?.attributes).not.toHaveProperty("db.response.status_code");
      driver.query = async () => {
        throw Object.assign(new Error(m("statement")), { code: m("code") });
      };
      await bad("/oauth/saml/login", get("/oauth/saml/login", { rs }), "failed", "store_error");
      await bad("/oauth/saml/metadata", get("/oauth/saml/metadata"), "failed", "store_error");
      await bad("/oauth/token", codeGrant(m("code")), "failed", "temporarily_unavailable");
      await bad(
        "/oauth/logout",
        post("/oauth/logout", { refresh_token: m("rt"), client_id: "cli" }),
        "failed",
        "temporarily_unavailable",
      );
    });

    it("text Postgres cannot store is the request's fault, and every other data error is ours", async () => {
      await insertConnector();
      const { rs, cookie } = await startOidc();
      await sql`UPDATE kb_oidc_idp SET is_active = false`;
      const samlFlow = await startFlow();
      await sql`UPDATE kb_oidc_idp SET is_active = true`;
      const nul = `${m("nul")}\0`;
      const registration = {
        client_name: nul,
        redirect_uris: ["https://connect.vercel.com/callback"],
        grant_types: ["client_credentials"],
        token_endpoint_auth_method: "client_secret_post",
      };
      // What each of them answers, beside what its span says. 500 is a handler that threw.
      const requests: [Route, () => Request, number][] = [
        ["/oauth/authorize", () => authorize({ state: nul }), 500],
        ["/oauth/oidc/login", () => get("/oauth/oidc/login", { rs: nul }), 503],
        ["/oauth/oidc/callback", () => callback(nul, cookie), 503],
        ["/oauth/oidc/callback", () => callback(nul, cookie, { error: "server_error" }), 503],
        ["/oauth/saml/acs", () => acs(`${samlFlow}\0`), 400],
        ["/oauth/token", () => codeGrant(m("code"), { client_id: nul }), 503],
        [
          "/oauth/logout",
          () => post("/oauth/logout", { refresh_token: m("rt"), client_id: nul }),
          503,
        ],
        [
          "/oauth/clients",
          () =>
            new Request(url("/oauth/clients"), {
              method: "POST",
              body: JSON.stringify(registration),
            }),
          500,
        ],
      ];
      for (const [route, request, status] of requests) {
        const served = await bad(route, request(), "refused", "invalid_request", { status });
        expect(served.children.at(-1)).toMatchObject({
          status: 0,
          attributes: { error_code: "rejected", "db.response.status_code": "22021" },
        });
      }

      for (const code of ["22P02", "22P05", "22001", "22003", "22007"]) {
        driver.query = async () => {
          throw Object.assign(new Error(m("statement")), { code });
        };
        await bad("/oauth/authorize", authorize(), "failed", "store_error");
        const login = get("/oauth/oidc/login", { rs });
        await bad("/oauth/oidc/login", login, "failed", "temporarily_unavailable");
      }
    });

    it("assertion consumer refusals and failures", async () => {
      const rs = await startFlow();
      await bad("/oauth/saml/acs", post("/oauth/saml/acs", {}), "refused", "invalid_request");
      await bad("/oauth/saml/acs", acs(rs, m("assertion")), "refused", "assertion_rejected");
      const unreadable = new Request(url("/oauth/saml/acs"), { method: "POST", body: m("body") });
      const threw = await bad("/oauth/saml/acs", unreadable, "refused", "invalid_request");
      expect(threw.threw).toBe(true);
      const posted = assertion();
      await ok("/oauth/saml/acs", acs(rs, posted));
      await bad("/oauth/saml/acs", acs(rs, posted), "refused", "assertion_replayed");
      await bad("/oauth/saml/acs", acs(m("no-such-flow")), "refused", "flow_expired");

      // The store fails after the assertion was read. The person is told the assertion was
      // rejected; the span says whose fault it was.
      const live = await startFlow();
      driver.query = (text: TemplateStringsArray, ...values: never[]) =>
        text.join("").includes("kb_saml_replay")
          ? Promise.reject(new Error(m("statement")))
          : sql(text, ...values);
      await bad("/oauth/saml/acs", acs(live), "failed", "store_error", { status: 400 });

      driver.query = sql;
      // A certificate nothing can be checked against refuses every assertion, however good.
      const broken = `-----BEGIN CERTIFICATE-----\n${m("cert")}\n-----END CERTIFICATE-----`;
      await sql`UPDATE kb_saml_idp SET idp_cert = ${broken}`;
      await bad("/oauth/saml/acs", acs(live), "failed", "misconfigured", { status: 400 });
      await bad("/oauth/saml/login", get("/oauth/saml/login"), "refused", "invalid_request");
    });

    it.each([
      ["with OpenID Connect active", true],
      ["with neither kind active", false],
    ])("the SAML routes are not in use %s", async (_case, oidc) => {
      await sql`UPDATE kb_saml_idp SET is_active = false`;
      if (oidc) {
        await insertConnector();
      }
      await samlNotInUse();
    });

    it("the OpenID Connect routes are not in use while SAML is active, or after they were", async () => {
      await oidcNotInUse();
      await insertConnector();
      const { rs, cookie } = await startOidc();
      await sql`UPDATE kb_oidc_idp SET is_active = false`;
      await oidcNotInUse(rs, 302);
      await bad("/oauth/oidc/callback", callback(rs, cookie), "refused", "no_active_connection", {
        status: 302,
      });
    });

    it("a connection that is active and cannot be used, or cannot be looked for, is a failure", async () => {
      const samlRequests: [Route, () => Request][] = [
        ["/oauth/saml/acs", () => acs(m("rs"))],
        ["/oauth/saml/login", () => get("/oauth/saml/login", { rs: m("rs") })],
        ["/oauth/saml/metadata", () => get("/oauth/saml/metadata")],
      ];
      await insertConnector();
      const { rs, cookie } = await startOidc();
      const oidcRequests: [Route, () => Request][] = [
        ["/oauth/oidc/login", () => get("/oauth/oidc/login", { rs })],
        ["/oauth/oidc/callback", () => callback(rs, cookie)],
      ];

      // The connector's secret is missing, then its provider is not the one temper-api resolves for.
      for (const name of ["AS_OIDC_CLIENT_SECRET", "AUTH_PROVIDER_NAME"]) {
        const set = process.env[name] as string;
        vi.stubEnv(name, undefined as unknown as string);
        for (const [route, request] of oidcRequests) {
          await bad(route, request(), "failed", "temporarily_unavailable");
        }
        vi.stubEnv(name, set);
      }
      const broken = `-----BEGIN CERTIFICATE-----\n${m("cert")}\n-----END CERTIFICATE-----`;
      await sql`UPDATE kb_saml_idp SET idp_cert = ${broken}`;
      await bad("/oauth/saml/acs", acs(m("rs")), "failed", "misconfigured");

      // Only the lookup fails, so that nothing else can be what made the request a failure.
      driver.query = (text: TemplateStringsArray, ...values: never[]) =>
        /FROM kb_(saml|oidc)_idp/.test(text.join(""))
          ? Promise.reject(Object.assign(new Error(m("statement")), { code: "57P01" }))
          : sql(text, ...values);
      for (const [route, request] of samlRequests) {
        await bad(route, request(), "failed", "store_error");
      }
      for (const [route, request] of oidcRequests) {
        await bad(route, request(), "failed", "temporarily_unavailable");
      }
    });

    it("token refusals name the error, a known grant type and no unproven client", async () => {
      await bad("/oauth/token", codeGrant(m("code")), "refused", "invalid_grant", {
        client_id: "cli",
      });
      const stranger = codeGrant(m("code"), { client_id: m("stranger") });
      const refused = await bad("/oauth/token", stranger, "refused", "invalid_grant");
      expect(refused.root.attributes).not.toHaveProperty("client_id");
      await bad(
        "/oauth/token",
        post("/oauth/token", { grant_type: "refresh_token", refresh_token: m("rt") }),
        "refused",
        "invalid_grant",
      );
      await bad(
        "/oauth/token",
        post("/oauth/token", { grant_type: m("grant") }),
        "refused",
        "unsupported_grant_type",
        { grant_type: "other" },
      );
      const basic = Buffer.from(`${MACHINE_ID}:${m("wrong")}`).toString("base64");
      const machine = post(
        "/oauth/token",
        { grant_type: "client_credentials" },
        { authorization: `Basic ${basic}` },
      );
      const denied = await bad("/oauth/token", machine, "refused", "invalid_client", {
        status: 401,
      });
      expect(denied.root.attributes).not.toHaveProperty("client_id");
    });

    it("registration, and the machine sign-in it allows", async () => {
      const register = (body: unknown) =>
        new Request(url("/oauth/clients"), {
          method: "POST",
          body: typeof body === "string" ? body : JSON.stringify(body),
        });
      const connect = {
        client_name: m("name"),
        logo_uri: `https://${m("logo")}`,
        redirect_uris: ["https://connect.vercel.com/callback"],
        grant_types: ["client_credentials"],
        token_endpoint_auth_method: "client_secret_post",
      };
      const { res } = await ok("/oauth/clients", register(connect), { status: 201 });
      const client = (await res.json()) as { client_id: string; client_secret: string };
      await ok(
        "/oauth/token",
        post("/oauth/token", {
          grant_type: "client_credentials",
          scope: m("scope"),
          client_id: client.client_id,
          client_secret: client.client_secret,
        }),
        { grant_type: "client_credentials", client_id: client.client_id },
      );
      await bad("/oauth/clients", register(m("body")), "refused", "invalid_client_metadata");
      await bad("/oauth/clients", register("null"), "refused", "invalid_client_metadata");
      await bad(
        "/oauth/clients",
        register({ ...connect, redirect_uris: [`https://${m("elsewhere")}`] }),
        "refused",
        "invalid_redirect_uri",
      );
    });

    it("an OIDC sign-in, with each call to the provider and none of our trace sent to it", async () => {
      await insertConnector();
      const [profile] = await sql`SELECT id FROM kb_profiles LIMIT 1`;
      const profileId = (profile as { id: string }).id;
      secrets.add(profileId);
      answers.set(`${API}/internal/principal/resolve`, () =>
        Response.json({ profile_id: profileId }),
      );
      const { rs, cookie } = await startOidc();
      expect(calls).toEqual([
        { url: `${UPSTREAM}/.well-known/openid-configuration`, traceparent: null },
      ]);
      const served = await ok("/oauth/oidc/callback", callback(rs, cookie));
      expect(names(served)).toEqual(
        expect.arrayContaining(["oidc code exchange", "oidc keys", "principal resolve"]),
      );
      expect(child(served, "principal resolve")).toMatchObject({
        status: 0,
        attributes: { status: 200 },
      });
      expect(child(served, "oidc keys").attributes).toEqual({
        "peer.service": "identity-provider",
        status: 200,
      });
      expect(calls.filter((call) => call.url.startsWith(`${UPSTREAM}/`))).toEqual([
        { url: `${UPSTREAM}/token`, traceparent: null },
        { url: `${UPSTREAM}/jwks`, traceparent: null },
      ]);
      await ok("/oauth/logout", get("/oauth/logout", { state: m("logout-state") }));
      await ok(
        "/oauth/oidc/logout-callback",
        get("/oauth/oidc/logout-callback", { state: m("carried") }),
      );
    });

    it("a failed OIDC sign-in is counted though it is answered with a redirect", async () => {
      await insertConnector();
      const { rs, cookie } = await startOidc();
      const denied = callback(rs, cookie, {
        error: "access_denied",
        error_description: m("provider-text"),
      });
      await bad("/oauth/oidc/callback", denied, "refused", "provider_refused", { status: 302 });
      // The sign-in's own browser is answered at its app; its word for the provider is still a claim.
      const broken = callback(rs, cookie, { error: "server_error" });
      await bad("/oauth/oidc/callback", broken, "refused", "unverified_provider_failure", {
        status: 302,
      });
      const unknown = callback(rs, cookie, { error: m("provider-error") });
      await bad("/oauth/oidc/callback", unknown, "refused", "provider_refused");
      await bad("/oauth/oidc/callback", callback(rs, m("cookie")), "refused", "other_browser");
      await bad(
        "/oauth/oidc/callback",
        get("/oauth/oidc/callback", { error: "server_error" }),
        "refused",
        "unverified_provider_failure",
      );
      await bad(
        "/oauth/oidc/callback",
        callback(m("no-such-flow"), cookie),
        "refused",
        "flow_expired",
      );
    });

    it("provider answers that are refused, failing or unreachable", async () => {
      await insertConnector();
      const first = await startOidc();
      answers.set(`${UPSTREAM}/token`, () =>
        Response.json(
          { error: "invalid_grant", error_description: m("provider-text") },
          { status: 400 },
        ),
      );
      const rejected = await bad(
        "/oauth/oidc/callback",
        callback(first.rs, first.cookie),
        "refused",
        "provider_answer_rejected",
      );
      expect(child(rejected, "oidc code exchange")).toMatchObject({
        status: 0,
        attributes: { status: 400, error_code: "rejected" },
      });

      answers.set(`${UPSTREAM}/token`, () => {
        throw new Error(m("network"));
      });
      const down = await bad(
        "/oauth/oidc/callback",
        callback(first.rs, first.cookie),
        "failed",
        "provider_failed",
        { status: 302 },
      );
      expect(child(down, "oidc code exchange")).toMatchObject({
        status: 2,
        attributes: { error_code: "unavailable" },
      });

      answers.clear();
      answers.set(`${UPSTREAM}/jwks`, () => new Response(m("keys"), { status: 503 }));
      const keyless = await bad(
        "/oauth/oidc/callback",
        callback(first.rs, first.cookie),
        "failed",
        "provider_failed",
      );
      expect(child(keyless, "oidc keys")).toMatchObject({
        status: 2,
        attributes: { status: 503, error_code: "unavailable" },
      });

      clearUpstreamCaches();
      answers.set(UPSTREAM, () => new Response(m("discovery"), { status: 500 }));
      const rs = await startFlow();
      const login = get("/oauth/oidc/login", { rs });
      await bad("/oauth/oidc/login", login, "failed", "provider_failed", { status: 302 });
      await bad(
        "/oauth/oidc/login",
        get("/oauth/oidc/login", { rs: m("no-such-flow") }),
        "refused",
        "flow_expired",
      );
      await sql`UPDATE kb_oidc_idp SET is_active = false`;
      await bad(
        "/oauth/oidc/login",
        get("/oauth/oidc/login", { rs }),
        "refused",
        "no_active_connection",
      );
    });

    it("the CLI relay", async () => {
      const relay = (params: Record<string, string>) => get("/api/auth/cli-callback", params);
      await ok("/api/auth/cli-callback", relay({ code: m("code"), state: "8400" }));
      await bad(
        "/api/auth/cli-callback",
        relay({ error: m("error"), error_description: m("text"), state: "8400" }),
        "refused",
        "provider_refused",
        { status: 302 },
      );
      await bad("/api/auth/cli-callback", relay({ code: m("code") }), "refused", "invalid_request");
      await bad(
        "/api/auth/cli-callback",
        relay({ error: "server_error" }),
        "refused",
        "unverified_provider_failure",
      );
    });
  });

  describe("in front of an external provider", () => {
    beforeEach(() => {
      vi.stubEnv("AS_ISSUER", undefined as unknown as string);
    });

    it("the routes only Temper's own server has are absent", async () => {
      await bad("/oauth/jwks", get("/oauth/jwks"), "refused", "not_found");
      await bad("/oauth/clients", post("/oauth/clients", {}), "refused", "not_found");
      await bad("/oauth/logout", get("/oauth/logout"), "refused", "not_found");
      const back = get("/oauth/oidc/logout-callback", { state: m("carried") });
      await bad("/oauth/oidc/logout-callback", back, "refused", "not_found");
    });

    it("the SAML and OpenID Connect routes are not in use", async () => {
      await sql`UPDATE kb_saml_idp SET is_active = false`;
      await samlNotInUse();
      await oidcNotInUse();
    });

    it("a proxied sign-in", async () => {
      const { res } = await ok("/oauth/authorize", authorize({ client_id: "mcp-shared" }), {
        client_id: "mcp-shared",
      });
      const state = new URL(res.headers.get("location") as string).searchParams.get("state");
      await ok(
        "/api/auth/mcp-callback",
        get("/api/auth/mcp-callback", { code: m("code"), state: state as string }),
      );
      const issued = await ok("/oauth/token", codeGrant(m("code"), { client_id: "mcp-shared" }), {
        grant_type: "authorization_code",
        client_id: "mcp-shared",
      });
      expect(names(issued)).toEqual(["token proxy"]);
      expect(calls).toEqual([{ url: `${AUTH0}/oauth/token`, traceparent: null }]);
    });

    it("proxied refusals and failures", async () => {
      await bad("/oauth/authorize", authorize({ state: "" }), "refused", "invalid_request");
      const relay = (params: Record<string, string>) => get("/api/auth/mcp-callback", params);
      await bad(
        "/api/auth/mcp-callback",
        relay({ error: "access_denied", error_description: m("text") }),
        "refused",
        "provider_refused",
      );
      await bad(
        "/api/auth/mcp-callback",
        relay({ code: m("code"), state: m("state") }),
        "refused",
        "flow_expired",
      );

      await bad(
        "/api/auth/mcp-callback",
        relay({ error: "server_error" }),
        "refused",
        "unverified_provider_failure",
      );

      const answer = (status: number, body: string) =>
        answers.set(AUTH0, () => new Response(body, { status }));
      answer(403, JSON.stringify({ error: "invalid_grant", error_description: m("text") }));
      await bad("/oauth/token", codeGrant(m("code")), "refused", "invalid_grant", { status: 403 });
      answer(403, JSON.stringify({ error: m("error") }));
      await bad("/oauth/token", codeGrant(m("code")), "refused", "provider_refused");
      answer(502, m("html"));
      await bad("/oauth/token", codeGrant(m("code")), "failed", "provider_failed", { status: 502 });
      answers.set(AUTH0, () => {
        throw new Error(m("network"));
      });
      const threw = await bad("/oauth/token", codeGrant(m("code")), "failed", "provider_failed");
      expect(threw.threw).toBe(true);
    });
  });

  it("every sign-in route was seen both to succeed and not to", () => {
    expect([...seen.keys()].sort()).toEqual([...ROUTES].sort());
    expect([...seen].filter(([, outcomes]) => outcomes.size < 2)).toEqual([]);
  });
});
