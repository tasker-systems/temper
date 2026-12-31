import { createHash } from "node:crypto";
import type { ServerResponse } from "node:http";
import { fileURLToPath } from "node:url";
import { neonConfig } from "@neondatabase/serverless";
import { exportPKCS8, generateKeyPair } from "jose";
import type postgres from "postgres";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { DB_CALL_LIMIT_MS, getDb } from "../../../src/db.js";
import { bindCodeToFlow, createPendingFlow } from "../../../src/oauth/flow.js";
import { hashToken } from "../../../src/oauth/mint.js";
import type { Route } from "../../../src/tracing.js";
import { loadIdpFixtureCert, makeSignedSamlResponse } from "../../../test-fixtures/saml.js";
import { type Collector, installRequestContext, startCollector } from "../../helpers/otlp.js";
import { hang, type LocalServer, shortenLimits, startServer, wait } from "../../helpers/server.js";
import { makeTestDb, truncateOauthTables } from "../helpers/oauth-db.js";

/**
 * The sign-in routes, through their entry points and the real Neon driver, against a database that
 * hangs, or that makes a change and loses its answer. The driver's HTTP calls reach a local server
 * that runs each statement on the test database, so what a statement left behind can be read. The
 * limits run at a tenth of their length.
 *
 * Everything runs with tracing on and with it off, which is the default. A traced statement names its
 * own failure, so with tracing on a route can answer rightly without having caught anything itself.
 */
const FACTOR = 10;
const LIMIT = DB_CALL_LIMIT_MS / FACTOR;

type Entry = Partial<Record<"GET" | "POST", (req: Request) => Promise<Response>>>;
const ENTRIES = {
  "/oauth/authorize": () => import("../../../../../api/oauth/authorize.js"),
  "/oauth/clients": () => import("../../../../../api/oauth/clients.js"),
  "/oauth/logout": () => import("../../../../../api/oauth/logout.js"),
  "/oauth/oidc/callback": () => import("../../../../../api/oauth/oidc/callback.js"),
  "/oauth/oidc/login": () => import("../../../../../api/oauth/oidc/login.js"),
  "/oauth/saml/acs": () => import("../../../../../api/oauth/saml/acs.js"),
  "/oauth/saml/login": () => import("../../../../../api/oauth/saml/login.js"),
  "/oauth/saml/metadata": () => import("../../../../../api/oauth/saml/metadata.js"),
  "/oauth/token": () => import("../../../../../api/oauth/token.js"),
} satisfies Partial<Record<Route, () => Promise<Entry>>>;
type DbRoute = keyof typeof ENTRIES;

const AS = "https://as.test";
const REDIRECT_URI = "http://localhost:9999/cb";
const VERIFIER = "v".repeat(64);
const CHALLENGE = createHash("sha256").update(VERIFIER).digest("base64url");
const SP_ENTITY_ID = "https://sp.test/metadata";
const ACS_URL = "https://sp.test/acs";
const CERTS_DIR = fileURLToPath(new URL("../../../test-fixtures/certs/", import.meta.url));

/** What happens to a statement: nothing more, or it is made and its answer is lost, or made late. */
type Fate = "never made" | "answer lost" | "made late";

describe.each([
  ["on", true],
  ["off", false],
])("sign-in when the database does not answer, tracing %s", (_tracing, traced) => {
  let sql: postgres.Sql;
  let database: LocalServer;
  let collector: Collector;
  let platform: ReturnType<typeof installRequestContext>;
  let idpCertPem: string;
  let idpKeyPem: string;
  /** The statements that meet a fate, by a part of their text. */
  let fates: Map<string, Fate>;
  /** Statements made after their caller gave up. */
  let late: Promise<unknown>[];
  const defaultEndpoint = neonConfig.fetchEndpoint;

  /** Runs one statement and answers as Neon's HTTP endpoint does. */
  async function run(query: string, params: never[], res: ServerResponse): Promise<void> {
    try {
      const rows = await sql.unsafe(query, params).raw();
      const fields = (rows.columns ?? []).map((c) => ({ name: c.name, dataTypeID: c.type }));
      const text = [...rows].map((row) =>
        (row as unknown as (Buffer | null)[]).map((value) => value?.toString("utf8") ?? null),
      );
      res.end(JSON.stringify({ fields, rows: text }));
    } catch (err) {
      const { message, code } = err as { message: string; code?: string };
      res.writeHead(400).end(JSON.stringify({ message, code }));
    }
  }

  const answering: LocalServer["answer"] = async (_req, body, res) => {
    const { query, params } = JSON.parse(body) as { query: string; params: never[] };
    const fate = [...fates].find(([part]) => query.includes(part))?.[1];
    if (fate === "never made") {
      return;
    }
    if (fate === "answer lost") {
      await sql.unsafe(query, params);
      return;
    }
    if (fate === "made late") {
      const made = wait(LIMIT * 1.5).then(() => sql.unsafe(query, params));
      late.push(made);
      return;
    }
    await run(query, params, res);
  };

  async function serve(route: DbRoute, req: Request): Promise<Response> {
    const entry = (await ENTRIES[route]()) as Entry;
    return (entry[req.method as "GET" | "POST"] as (req: Request) => Promise<Response>)(req);
  }

  const get = (route: DbRoute, params: Record<string, string> = {}) =>
    new Request(`${AS}${route}?${new URLSearchParams(params)}`);
  const post = (route: DbRoute, form: Record<string, string>) =>
    new Request(`${AS}${route}`, { method: "POST", body: new URLSearchParams(form) });

  const redeem = (code: string) =>
    serve(
      "/oauth/token",
      post("/oauth/token", {
        grant_type: "authorization_code",
        code,
        code_verifier: VERIFIER,
        client_id: "cli",
      }),
    );
  const refresh = (refresh_token: string) =>
    serve("/oauth/token", post("/oauth/token", { grant_type: "refresh_token", refresh_token }));
  const signOut = (refresh_token: string) =>
    serve("/oauth/logout", post("/oauth/logout", { refresh_token, client_id: "cli" }));

  const pendingFlow = (relayState: string) =>
    createPendingFlow(getDb(), {
      relayState,
      clientId: "cli",
      redirectUri: REDIRECT_URI,
      codeChallenge: CHALLENGE,
      codeChallengeMethod: "S256",
      oauthState: "st",
      audience: `${AS}/api`,
      expiresAt: new Date(Date.now() + 600_000),
    });

  async function issuedCode(code: string): Promise<string> {
    await pendingFlow(`rs-${code}`);
    await bindCodeToFlow(getDb(), `rs-${code}`, {
      code,
      claims: { sub: "u1", email: "u1@example.test", email_verified: true },
      expiresAt: new Date(Date.now() + 300_000),
      profileId: null,
    });
    return code;
  }

  async function signedIn(code: string): Promise<string> {
    const res = await redeem(await issuedCode(code));
    expect(res.status).toBe(200);
    return ((await res.json()) as { refresh_token: string }).refresh_token;
  }

  const assertion = (assertionId: string) =>
    makeSignedSamlResponse({
      spEntityId: SP_ENTITY_ID,
      acsUrl: ACS_URL,
      nameId: "u1",
      attributes: { email: "u1@example.test", uid: "u1" },
      idpKeyPem,
      idpCertPem,
      assertionId,
    }).samlResponseB64;
  const acs = (RelayState: string, SAMLResponse: string) =>
    serve("/oauth/saml/acs", post("/oauth/saml/acs", { SAMLResponse, RelayState }));

  async function expectUnavailable(res: Response): Promise<void> {
    expect(res.status).toBe(503);
    expect(await res.json()).toEqual({ error: "temporarily_unavailable" });
  }
  async function expectInvalidGrant(res: Response): Promise<void> {
    expect(res.status).toBe(400);
    expect(await res.json()).toEqual({ error: "invalid_grant" });
  }

  const tokens = async () =>
    (await sql`SELECT token_hash, revoked_at IS NULL AS live, rotated_at IS NOT NULL AS rotated
                 FROM kb_oauth_refresh_tokens ORDER BY id`) as unknown as {
      token_hash: string;
      live: boolean;
      rotated: boolean;
    }[];
  const replays = async () =>
    (
      await sql`SELECT graced_count::int AS graced, hostile_count::int AS hostile, chain_ended
                  FROM vw_oauth_refresh_replays`
    ).map((row) => ({ ...row }));

  beforeAll(async () => {
    // Whether to trace is decided once, at the first request a copy of the modules serves.
    vi.resetModules();
    const { privateKey } = await generateKeyPair("Ed25519", { extractable: true });
    idpCertPem = loadIdpFixtureCert(`${CERTS_DIR}idp-cert.pem`);
    idpKeyPem = loadIdpFixtureCert(`${CERTS_DIR}idp-key.pem`);
    ({ sql } = makeTestDb());
    collector = await startCollector();
    platform = installRequestContext();
    for (const [name, value] of Object.entries({
      OTEL_EXPORTER_OTLP_ENDPOINT: traced ? collector.endpoint : undefined,
      OTEL_EXPORTER_OTLP_TRACES_ENDPOINT: undefined,
      OTEL_SDK_DISABLED: undefined,
      DATABASE_URL: "postgresql://user:pw@db.test/db",
      AS_ISSUER: AS,
      AS_AUDIENCE: `${AS}/api`,
      AS_CLIENTS: JSON.stringify({ cli: [REDIRECT_URI] }),
      AS_CLIENT_LIFETIMES: undefined,
      AS_REFRESH_REPLAY_GRACE_SECONDS: undefined,
      AS_POST_LOGOUT_REDIRECTS: undefined,
      AS_SIGNING_KEY_PKCS8: await exportPKCS8(privateKey),
      AS_SIGNING_KID: "kid",
      AS_DCR_CONNECT_ENABLED: "true",
      INTERNAL_RESOLVE_URL: undefined,
      INTERNAL_RECONCILE_SECRET: undefined,
    })) {
      vi.stubEnv(name, value as string);
    }
  });

  afterAll(async () => {
    platform.remove();
    vi.unstubAllEnvs();
    await collector.close();
    await sql.end();
  });

  beforeEach(async () => {
    await truncateOauthTables(sql);
    await sql`INSERT INTO kb_saml_idp (idp_key, is_active, idp_cert, idp_sso_url, idp_entity_id,
                sp_entity_id, acs_url, nameid_format, email_attr, stable_id_attr)
              VALUES ('test', true, ${idpCertPem}, 'https://idp.test/sso', 'https://idp.test/metadata',
                ${SP_ENTITY_ID}, ${ACS_URL}, 'urn:oasis:names:tc:SAML:2.0:nameid-format:persistent',
                'email', 'uid')`;
    fates = new Map();
    late = [];
    database = await startServer(answering);
    neonConfig.fetchEndpoint = () => database.origin;
    const { logger } = await import("../../../src/logger.js");
    vi.spyOn(logger, "error").mockImplementation(() => undefined);
    vi.spyOn(logger, "warn").mockImplementation(() => undefined);
    shortenLimits(FACTOR);
  });

  afterEach(async () => {
    await Promise.all(late);
    await Promise.all(platform.held.splice(0));
    neonConfig.fetchEndpoint = defaultEndpoint;
    vi.restoreAllMocks();
    await database.close();
  });

  const registration = () =>
    new Request(`${AS}/oauth/clients`, {
      method: "POST",
      body: JSON.stringify({
        redirect_uris: ["https://connect.vercel.com/callback"],
        grant_types: ["client_credentials"],
        token_endpoint_auth_method: "client_secret_post",
      }),
    });
  const token = (form: Record<string, string>) => post("/oauth/token", form);

  it.each<[string, DbRoute, () => Request, string, string]>([
    [
      "authorize",
      "/oauth/authorize",
      () =>
        get("/oauth/authorize", {
          response_type: "code",
          client_id: "cli",
          redirect_uri: REDIRECT_URI,
          code_challenge: CHALLENGE,
          code_challenge_method: "S256",
          state: "st",
        }),
      "store_error",
      "sign-in is temporarily unavailable",
    ],
    [
      "SAML login",
      "/oauth/saml/login",
      () => get("/oauth/saml/login", { rs: "rs" }),
      "store_error",
      "sign-in is temporarily unavailable",
    ],
    [
      "SAML metadata",
      "/oauth/saml/metadata",
      () => get("/oauth/saml/metadata"),
      "store_error",
      "sign-in is temporarily unavailable",
    ],
    [
      "SAML assertion",
      "/oauth/saml/acs",
      () => post("/oauth/saml/acs", { SAMLResponse: "x", RelayState: "rs" }),
      "store_error",
      "sign-in is temporarily unavailable",
    ],
    [
      "OIDC login",
      "/oauth/oidc/login",
      () => get("/oauth/oidc/login", { rs: "rs" }),
      "temporarily_unavailable",
      "Sign-in is not available right now",
    ],
    [
      "OIDC callback",
      "/oauth/oidc/callback",
      () => get("/oauth/oidc/callback", { state: "rs", code: "c" }),
      "temporarily_unavailable",
      "Sign-in is not available right now",
    ],
    [
      "code exchange",
      "/oauth/token",
      () =>
        token({
          grant_type: "authorization_code",
          code: "c",
          code_verifier: VERIFIER,
          client_id: "cli",
        }),
      "temporarily_unavailable",
      '{"error":"temporarily_unavailable"}',
    ],
    [
      "refresh",
      "/oauth/token",
      () => token({ grant_type: "refresh_token", refresh_token: "rt" }),
      "temporarily_unavailable",
      '{"error":"temporarily_unavailable"}',
    ],
    [
      "machine sign-in",
      "/oauth/token",
      () => token({ grant_type: "client_credentials", client_id: "m", client_secret: "s" }),
      "temporarily_unavailable",
      '{"error":"temporarily_unavailable"}',
    ],
    [
      "registration",
      "/oauth/clients",
      registration,
      "temporarily_unavailable",
      '{"error":"temporarily_unavailable"}',
    ],
    [
      "sign-out",
      "/oauth/logout",
      () => post("/oauth/logout", { refresh_token: "rt", client_id: "cli" }),
      "temporarily_unavailable",
      '{"error":"temporarily_unavailable"}',
    ],
  ])(
    "%s: a hanging database is answered as unavailable, and a traced failure is exported",
    async (_name, route, request, error_code, says) => {
      database.answer = hang;
      collector.clear();
      const started = performance.now();
      const res = await serve(route, request());
      const took = performance.now() - started;

      expect(res.status).toBe(503);
      const body = await res.text();
      expect(body).toContain(says);
      expect(body).not.toMatch(/abort|timeout|NeonDbError|\bat /i);
      // The OIDC login asks twice: for the connector, then for the client to tell.
      expect(took).toBeGreaterThanOrEqual(LIMIT - 5);
      expect(took).toBeLessThan(LIMIT * (route === "/oauth/oidc/login" ? 3 : 2));
      await vi.waitFor(async () => expect(await database.connections()).toBe(0));

      await Promise.all(platform.held.splice(0));
      const spans = collector.spans();
      if (!traced) {
        expect(spans).toEqual([]);
        return;
      }
      expect(spans.find((span) => span.kind === 2)).toMatchObject({
        status: 2,
        attributes: { "http.route": route, status: 503, outcome: "failed", error_code },
      });
      expect(spans.find((span) => span.kind === 3)).toMatchObject({
        status: 2,
        attributes: { error_code: "store_error" },
      });
    },
  );

  it("a browser's sign-out does not wait for the database", async () => {
    database.answer = hang;
    const res = await serve("/oauth/logout", get("/oauth/logout"));
    expect(res.status).toBe(200);
    expect(await res.text()).toContain("You are signed out");
  });

  it("a database that is slow to wake still signs a person in", async () => {
    let first = true;
    database.answer = async (...call) => {
      if (first) {
        first = false;
        await wait(LIMIT * 0.7);
      }
      return answering(...call);
    };
    expect(await signedIn("slow")).toBeTruthy();
  });

  describe("an authorization code", () => {
    const CLAIM = "SET status = 'consumed'";

    it("whose claim was made and its answer lost is spent, and issues nothing", async () => {
      const code = await issuedCode("c-lost");
      fates.set(CLAIM, "answer lost");
      await expectUnavailable(await redeem(code));
      fates.clear();
      await expectInvalidGrant(await redeem(code));
      expect(await tokens()).toEqual([]);
    });

    it("whose claim was never made is still good, once", async () => {
      const code = await issuedCode("c-never");
      fates.set(CLAIM, "never made");
      await expectUnavailable(await redeem(code));
      fates.clear();
      expect((await redeem(code)).status).toBe(200);
      await expectInvalidGrant(await redeem(code));
      expect(await tokens()).toHaveLength(1);
    });

    it("stays spent when the refresh token it bought could not be confirmed", async () => {
      const code = await issuedCode("c-store");
      fates.set("INSERT INTO kb_oauth_refresh_tokens", "answer lost");
      await expectUnavailable(await redeem(code));
      fates.clear();
      await expectInvalidGrant(await redeem(code));
    });
  });

  describe("a refresh token", () => {
    const ROTATE = "rotated_at = now()";

    it("whose rotation was made and its answer lost is refused as a retry, not as a theft", async () => {
      const first = await signedIn("r-lost");
      fates.set(ROTATE, "answer lost");
      const lost = await refresh(first);
      expect(lost.headers.get("retry-after")).toBe("2");
      await expectUnavailable(lost);
      fates.clear();
      await expectInvalidGrant(await refresh(first));
      expect(await replays()).toEqual([{ graced: 1, hostile: 0, chain_ended: false }]);
    });

    it("whose rotation is made after the client's retry rotated it takes nothing from the retry", async () => {
      const first = await signedIn("r-late");
      fates.set(ROTATE, "made late");
      await expectUnavailable(await refresh(first));
      fates.clear();
      const retry = await refresh(first);
      expect(retry.status).toBe(200);
      const { refresh_token } = (await retry.json()) as { refresh_token: string };
      await Promise.all(late);
      expect(await replays()).toEqual([]);
      expect((await refresh(refresh_token)).status).toBe(200);
    });

    it("whose successor could not be confirmed is not reported as replayed", async () => {
      const first = await signedIn("r-store");
      fates.set("INSERT INTO kb_oauth_refresh_tokens", "answer lost");
      await expectUnavailable(await refresh(first));
      fates.clear();
      await expectInvalidGrant(await refresh(first));
      expect(await replays()).toEqual([]);
      const [spent] = (await tokens()).filter((row) => row.token_hash === hashToken(first));
      expect(spent).toMatchObject({ live: false, rotated: false });
    });
  });

  describe("a SAML assertion", () => {
    it.each<[Fate, number]>([
      ["answer lost", 400],
      ["never made", 302],
    ])(
      "whose use has its record %s signs nobody in, and is then answered %i",
      async (fate, then) => {
        await pendingFlow("rs-saml");
        const posted = assertion(`_${fate.replace(" ", "-")}`);
        fates.set("INSERT INTO kb_saml_replay", fate);
        const res = await acs("rs-saml", posted);
        expect(res.status).toBe(503);
        expect(res.headers.get("location")).toBeNull();
        expect((await sql`SELECT status FROM kb_oauth_flow`)[0]).toMatchObject({
          status: "pending_saml",
        });
        fates.clear();
        expect((await acs("rs-saml", posted)).status).toBe(then);
        expect((await acs("rs-saml", posted)).status).toBe(400);
      },
    );

    it("whose code was bound and the answer lost hands the code to nobody", async () => {
      await pendingFlow("rs-bind");
      const posted = assertion("_bind");
      fates.set("SET code_hash", "answer lost");
      const res = await acs("rs-bind", posted);
      expect(res.status).toBe(503);
      expect(res.headers.get("location")).toBeNull();
      fates.clear();
      expect((await acs("rs-bind", assertion("_bind-again"))).status).toBe(400);
    });
  });

  it("a sign-out whose answer was lost has ended the session, and may be sent again", async () => {
    const first = await signedIn("out");
    fates.set("INSERT INTO kb_oauth_refresh_chain_ends", "answer lost");
    await expectUnavailable(await signOut(first));
    fates.clear();
    expect((await signOut(first)).status).toBe(204);
    expect(await tokens()).toMatchObject([{ live: false }]);
    await expectInvalidGrant(await refresh(first));
    expect(await replays()).toEqual([]);
  });
});
