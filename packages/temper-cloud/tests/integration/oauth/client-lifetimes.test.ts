import { decodeJwt, exportPKCS8, generateKeyPair } from "jose";
import type postgres from "postgres";
import { afterAll, beforeAll, beforeEach, describe, expect, it } from "vitest";
import type { NeonClient } from "../../../src/db.js";
import { handleAuthorize, handleToken } from "../../../src/oauth/endpoints.js";
import { hashToken } from "../../../src/oauth/mint.js";
import { makeTestDb, truncateOauthTables } from "../helpers/oauth-db.js";
import {
  attemptLogin,
  CHALLENGE,
  login,
  refresh,
  type TokenErrorBody,
  type TokenSuccessBody,
} from "../helpers/oauth-flows.js";

/**
 * Per-client lifetimes (`AS_CLIENT_LIFETIMES`), observed at the token endpoint.
 *
 * Two properties: with nothing configured every client mints on the global values, and with an
 * entry only the named client moves. Each lifetime is read off what a client actually receives —
 * `expires_in`, the access token's `exp - iat`, and the stored refresh row's two deadlines — so a
 * build that advertised one lifetime and minted another fails here.
 */

const GLOBAL_ACCESS = 900;
const GLOBAL_REFRESH = 2592000;
const GLOBAL_CHAIN = 7776000;
/** Slack between a deadline computed in the endpoint and one computed here. */
const SLACK_MS = 60_000;

describe("per-client token lifetimes", () => {
  let sql: postgres.Sql;
  let db: NeonClient;

  async function refreshRow(refreshToken: string) {
    const rows = await sql`
      SELECT expires_at, chain_expires_at
        FROM kb_oauth_refresh_tokens WHERE token_hash = ${hashToken(refreshToken)}`;
    return rows[0] as { expires_at: Date; chain_expires_at: Date };
  }

  /** Asserts every lifetime a client receives from one token response. */
  async function expectLifetimes(
    body: TokenSuccessBody,
    want: { access: number; refresh: number; chain: number },
  ) {
    expect(body.expires_in, "advertised access lifetime").toBe(want.access);
    const claims = decodeJwt(body.access_token);
    expect((claims.exp ?? 0) - (claims.iat ?? 0), "minted access lifetime").toBe(want.access);

    expect(body.refresh_token).toBeTruthy();
    const row = await refreshRow(body.refresh_token as string);
    const now = Date.now();
    expect(Math.abs(row.expires_at.getTime() - (now + want.refresh * 1000))).toBeLessThan(SLACK_MS);
    expect(Math.abs(row.chain_expires_at.getTime() - (now + want.chain * 1000))).toBeLessThan(
      SLACK_MS,
    );
  }

  beforeAll(async () => {
    const { privateKey } = await generateKeyPair("Ed25519", { extractable: true });
    process.env.AS_SIGNING_KEY_PKCS8 = await exportPKCS8(privateKey);
    process.env.AS_SIGNING_KID = "test-kid-1";
    process.env.AS_ISSUER = "https://issuer.test";
    process.env.AS_AUDIENCE = "https://audience.test";
    process.env.AS_ACCESS_TTL_SECONDS = String(GLOBAL_ACCESS);
    process.env.AS_REFRESH_TTL_SECONDS = String(GLOBAL_REFRESH);
    process.env.AS_REFRESH_CHAIN_MAX_SECONDS = String(GLOBAL_CHAIN);
    process.env.AS_CLIENTS = JSON.stringify({
      cli: ["http://localhost/cb"],
      ui: ["http://localhost/cb"],
    });
    ({ sql, db } = makeTestDb());
  });

  afterAll(async () => {
    delete process.env.AS_CLIENT_LIFETIMES;
    await sql.end();
  });

  beforeEach(async () => {
    await truncateOauthTables(sql);
    delete process.env.AS_CLIENT_LIFETIMES;
  });

  it("mints every client on the global lifetimes when nothing per-client is configured", async () => {
    for (const clientId of ["cli", "ui"]) {
      const body = await login(db, {
        relay: `rs-none-${clientId}`,
        code: `c-none-${clientId}`,
        profileId: null,
        clientId,
      });
      await expectLifetimes(body, {
        access: GLOBAL_ACCESS,
        refresh: GLOBAL_REFRESH,
        chain: GLOBAL_CHAIN,
      });
    }
  });

  it("moves only the named client, and only the fields its entry names", async () => {
    process.env.AS_CLIENT_LIFETIMES = JSON.stringify({
      cli: { access_ttl_seconds: 86400 },
      ui: { refresh_ttl_seconds: 1296000, refresh_chain_max_seconds: 2592000 },
    });

    const cli = await login(db, {
      relay: "rs-cli",
      code: "c-cli",
      profileId: null,
      clientId: "cli",
    });
    await expectLifetimes(cli, { access: 86400, refresh: GLOBAL_REFRESH, chain: GLOBAL_CHAIN });

    const ui = await login(db, { relay: "rs-ui", code: "c-ui", profileId: null, clientId: "ui" });
    await expectLifetimes(ui, { access: GLOBAL_ACCESS, refresh: 1296000, chain: 2592000 });
  });

  it("leaves a client with no entry on the global lifetimes while another has one", async () => {
    process.env.AS_CLIENT_LIFETIMES = JSON.stringify({ cli: { access_ttl_seconds: 86400 } });
    const ui = await login(db, {
      relay: "rs-other",
      code: "c-other",
      profileId: null,
      clientId: "ui",
    });
    await expectLifetimes(ui, {
      access: GLOBAL_ACCESS,
      refresh: GLOBAL_REFRESH,
      chain: GLOBAL_CHAIN,
    });
  });

  it("applies the chain's client's lifetimes on every rotation, and never moves the chain bound", async () => {
    process.env.AS_CLIENT_LIFETIMES = JSON.stringify({
      ui: {
        access_ttl_seconds: 600,
        refresh_ttl_seconds: 1296000,
        refresh_chain_max_seconds: 2592000,
      },
    });
    const first = await login(db, {
      relay: "rs-rot",
      code: "c-rot",
      profileId: null,
      clientId: "ui",
    });
    const firstChain = (await refreshRow(first.refresh_token as string)).chain_expires_at;

    const res = await refresh(db, first.refresh_token);
    expect(res.status).toBe(200);
    const second = (await res.json()) as TokenSuccessBody;
    await expectLifetimes(second, { access: 600, refresh: 1296000, chain: 2592000 });
    expect((await refreshRow(second.refresh_token as string)).chain_expires_at.getTime()).toBe(
      firstChain.getTime(),
    );
  });

  it("refuses a login on an unusable value, without spending the code", async () => {
    process.env.AS_CLIENT_LIFETIMES = JSON.stringify({ cli: { access_ttl_seconds: "1d" } });
    const res = await attemptLogin(db, { relay: "rs-bad", code: "c-bad", profileId: null });
    expect(res.status, "a misconfiguration is the server's fault, not the client's").toBe(503);
    expect((await res.json()) as TokenErrorBody).toEqual({ error: "temporarily_unavailable" });

    const live = await sql`SELECT count(*)::int AS n FROM kb_oauth_refresh_tokens`;
    expect(
      (live[0] as { n: number }).n,
      "no session is minted on a lifetime nobody can state",
    ).toBe(0);
    const flow = await sql`SELECT status FROM kb_oauth_flow WHERE relay_state = ${"rs-bad"}`;
    expect((flow[0] as { status: string }).status, "the code stays redeemable once fixed").toBe(
      "code_issued",
    );
  });

  it("refuses a refresh on an unusable value and leaves the chain to refresh once it is fixed", async () => {
    const issued = await login(db, { relay: "rs-badr", code: "c-badr", profileId: null });

    process.env.AS_CLIENT_LIFETIMES = JSON.stringify({
      "not-a-client": { access_ttl_seconds: 60 },
    });
    const refused = await refresh(db, issued.refresh_token);
    expect(refused.status).toBe(503);
    expect((await refused.json()) as TokenErrorBody).toEqual({ error: "temporarily_unavailable" });

    delete process.env.AS_CLIENT_LIFETIMES;
    const retried = await refresh(db, issued.refresh_token);
    expect(retried.status, "the refused rotation must not cost the client its session").toBe(200);
  });

  it("leaves refresh to AS_CLIENTS alone when no per-client lifetimes are set", async () => {
    // The token endpoint never read AS_CLIENTS before per-client lifetimes existed, so a broken
    // allowlist stopped new logins at authorize and left every live session refreshing. With
    // AS_CLIENT_LIFETIMES unset that must stay true.
    const issued = await login(db, { relay: "rs-reg", code: "c-reg", profileId: null });
    const saved = process.env.AS_CLIENTS;
    process.env.AS_CLIENTS = "not json";
    try {
      const res = await refresh(db, issued.refresh_token);
      expect(res.status).toBe(200);
    } finally {
      process.env.AS_CLIENTS = saved;
    }
  });

  it("mints machine credentials on the global lifetime, whatever AS_CLIENT_LIFETIMES holds", async () => {
    // Machine rows are never deleted (a trigger refuses it), so each run seeds its own.
    const profileId = crypto.randomUUID();
    const clientId = `tmpr_lt_${profileId}`;
    await sql`
      INSERT INTO kb_profiles (id, handle, display_name, email, preferences)
      VALUES (${profileId}, ${`agent-lt-${profileId}`}, ${`agent-lt-${profileId}`}, NULL, '{}')`;
    await sql`
      INSERT INTO kb_machine_clients
        (client_id, issuer, label, profile_id, registered_by_profile_id, secret_hash)
      VALUES (${clientId}, 'temper', 'test', ${profileId}, ${profileId}, ${hashToken("s3cr3t")})`;
    process.env.AS_CLIENT_LIFETIMES = "not json";
    try {
      const res = await handleToken(
        new Request("https://as/oauth/token", {
          method: "POST",
          body: new URLSearchParams({
            grant_type: "client_credentials",
            client_id: clientId,
            client_secret: "s3cr3t",
          }),
        }),
        db,
      );
      expect(res.status).toBe(200);
      expect(((await res.json()) as TokenSuccessBody).expires_in).toBe(GLOBAL_ACCESS);
    } finally {
      delete process.env.AS_CLIENT_LIFETIMES;
    }
  });

  it("refuses to begin an authorization on an unusable value", async () => {
    process.env.AS_CLIENT_LIFETIMES = "not json";
    const url = new URL("https://as/oauth/authorize");
    url.search = new URLSearchParams({
      response_type: "code",
      client_id: "cli",
      redirect_uri: "http://localhost/cb",
      code_challenge: CHALLENGE,
      code_challenge_method: "S256",
      state: "st",
    }).toString();
    const res = await handleAuthorize(new Request(url), db);
    expect(res.status).toBe(503);

    const flows = await sql`SELECT count(*)::int AS n FROM kb_oauth_flow`;
    expect((flows[0] as { n: number }).n).toBe(0);
  });
});
