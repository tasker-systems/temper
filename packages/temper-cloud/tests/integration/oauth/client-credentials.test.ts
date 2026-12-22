import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { createLocalJWKSet, exportPKCS8, generateKeyPair, jwtVerify } from "jose";
import type postgres from "postgres";
import { afterAll, beforeAll, beforeEach, describe, expect, it } from "vitest";
import type { NeonClient } from "../../../src/db.js";
import { handleToken } from "../../../src/oauth/endpoints.js";
import { getPublicJwks } from "../../../src/oauth/keys.js";
import { hashToken } from "../../../src/oauth/mint.js";
import { handleClientRegistration } from "../../../src/oauth/register.js";
import { makeTestDb } from "../helpers/oauth-db.js";

function tokenRequest(body: Record<string, string>): Request {
  return new Request("https://as/oauth/token", {
    method: "POST",
    body: new URLSearchParams(body),
  });
}

/** Seed a temper-issued machine client with a known secret. */
async function seedTemperClient(
  sql: postgres.Sql,
  clientId: string,
  secret: string,
  opts: { previousSecret?: string; previousExpiresInSeconds?: number } = {},
): Promise<void> {
  const profileId = crypto.randomUUID();
  await sql`
    INSERT INTO kb_profiles (id, handle, display_name, email, preferences)
    VALUES (${profileId}, ${`agent-${clientId}`}, ${`agent-${clientId}`}, NULL, '{}')
  `;
  const prevHash = opts.previousSecret ? hashToken(opts.previousSecret) : null;
  const prevExpiry =
    opts.previousExpiresInSeconds != null
      ? new Date(Date.now() + opts.previousExpiresInSeconds * 1000).toISOString()
      : null;
  await sql`
    INSERT INTO kb_machine_clients
      (client_id, issuer, label, profile_id, registered_by_profile_id,
       secret_hash, secret_hash_previous, secret_previous_expires_at)
    VALUES (${clientId}, 'temper', 'test', ${profileId}, ${profileId},
       ${hashToken(secret)}, ${prevHash}, ${prevExpiry})
  `;
}

describe("client_credentials grant", () => {
  let sql: postgres.Sql;
  let db: NeonClient;

  beforeAll(async () => {
    const { privateKey } = await generateKeyPair("Ed25519", { extractable: true });
    process.env.AS_SIGNING_KEY_PKCS8 = await exportPKCS8(privateKey);
    process.env.AS_SIGNING_KID = "test-kid-1";
    process.env.AS_ISSUER = "https://issuer.test";
    process.env.AS_AUDIENCE = "https://audience.test";
    process.env.AS_ACCESS_TTL_SECONDS = "900";
    ({ sql, db } = makeTestDb());
  });

  afterAll(async () => {
    await sql.end();
  });

  beforeEach(async () => {
    await sql`TRUNCATE kb_machine_clients CASCADE`;
    await sql`DELETE FROM kb_profiles WHERE handle LIKE 'agent-%'`;
  });

  it("mints a machine access token with the normalize_machine claim shape and no refresh token", async () => {
    await seedTemperClient(sql, "tmpr_cc1", "s3cr3t");

    const res = await handleToken(
      tokenRequest({
        grant_type: "client_credentials",
        client_id: "tmpr_cc1",
        client_secret: "s3cr3t",
      }),
      db,
    );
    expect(res.status).toBe(200);
    const body = (await res.json()) as {
      access_token: string;
      token_type: string;
      expires_in: number;
      refresh_token?: string;
    };
    expect(body.token_type).toBe("Bearer");
    expect(body.expires_in).toBe(900);
    expect(body.refresh_token).toBeUndefined();

    const jwks = createLocalJWKSet(await getPublicJwks());
    const { payload } = await jwtVerify(body.access_token, jwks, {
      issuer: "https://issuer.test",
      audience: "https://audience.test",
    });
    expect(payload.gty).toBe("client-credentials");
    expect(payload.azp).toBe("tmpr_cc1");
    expect(payload.sub).toBe("tmpr_cc1@clients");
    expect(payload.email).toBeUndefined();
  });

  // The server half of the cross-language wire contract in tests/contracts/m2m-token-request.json.
  // The gem's spec asserts it EMITS this shape; this asserts the AS ACCEPTS it. Neither test alone
  // catches a mismatch — which is exactly how the gem shipped a JSON mint against a formData()
  // parser with both suites green.
  describe("the shared M2M wire contract", () => {
    const contract = JSON.parse(
      readFileSync(
        fileURLToPath(
          new URL("../../../../../tests/contracts/m2m-token-request.json", import.meta.url),
        ),
        "utf8",
      ),
    ) as {
      content_type: string;
      required_params: string[];
      grant_type: string;
      response: { fields: string[]; token_type: string };
    };

    it("accepts a request built from the contract, exactly as a client emits it", async () => {
      await seedTemperClient(sql, "tmpr_contract", "s3cr3t");

      const params: Record<string, string> = {
        grant_type: contract.grant_type,
        client_id: "tmpr_contract",
        client_secret: "s3cr3t",
      };
      // Every param the contract calls required must be one this request actually carries.
      expect(Object.keys(params)).toEqual(expect.arrayContaining(contract.required_params));

      const res = await handleToken(
        new Request("https://as/oauth/token", {
          method: "POST",
          headers: { "content-type": contract.content_type },
          body: new URLSearchParams(params),
        }),
        db,
      );

      expect(res.status).toBe(200);
      expect((await res.json()).access_token).toBeTruthy();
    });

    // The defect itself. Before the guard in handleToken this threw out of formData() as a 500,
    // so a JSON-minting client could not even read its own error correctly.
    it("refuses a JSON body with invalid_request rather than throwing", async () => {
      await seedTemperClient(sql, "tmpr_json", "s3cr3t");

      const res = await handleToken(
        new Request("https://as/oauth/token", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            grant_type: "client_credentials",
            client_id: "tmpr_json",
            client_secret: "s3cr3t",
          }),
        }),
        db,
      );

      expect(res.status).toBe(400);
      expect((await res.json()).error).toBe("invalid_request");
    });

    // The response half of the contract. The client caches against an ABSOLUTE expiry derived from
    // expires_in and re-mints on 401 — both of which are unimplementable if these fields drift.
    it("returns exactly the response shape the contract promises, with no refresh token", async () => {
      await seedTemperClient(sql, "tmpr_response", "s3cr3t");

      const res = await handleToken(
        tokenRequest({
          grant_type: "client_credentials",
          client_id: "tmpr_response",
          client_secret: "s3cr3t",
        }),
        db,
      );

      expect(res.status).toBe(200);
      const body = await res.json();
      for (const field of contract.response.fields) {
        expect(body[field]).toBeDefined();
      }
      expect(body.token_type).toBe(contract.response.token_type);
      expect(body.refresh_token).toBeUndefined();
    });
  });

  it("rejects a wrong secret with invalid_client", async () => {
    await seedTemperClient(sql, "tmpr_cc2", "right");
    const res = await handleToken(
      tokenRequest({
        grant_type: "client_credentials",
        client_id: "tmpr_cc2",
        client_secret: "wrong",
      }),
      db,
    );
    expect(res.status).toBe(401);
    expect(((await res.json()) as { error: string }).error).toBe("invalid_client");
  });

  it("rejects a revoked client", async () => {
    await seedTemperClient(sql, "tmpr_cc3", "s");
    await sql`UPDATE kb_machine_clients SET revoked_at = now() WHERE client_id = 'tmpr_cc3'`;
    const res = await handleToken(
      tokenRequest({ grant_type: "client_credentials", client_id: "tmpr_cc3", client_secret: "s" }),
      db,
    );
    expect(res.status).toBe(401);
  });

  it("accepts the previous secret within its grace window and rejects it after", async () => {
    await seedTemperClient(sql, "tmpr_cc4", "new", {
      previousSecret: "old",
      previousExpiresInSeconds: 3600,
    });
    const ok = await handleToken(
      tokenRequest({
        grant_type: "client_credentials",
        client_id: "tmpr_cc4",
        client_secret: "old",
      }),
      db,
    );
    expect(ok.status).toBe(200);

    await seedTemperClient(sql, "tmpr_cc5", "new", {
      previousSecret: "old",
      previousExpiresInSeconds: -1,
    });
    const expired = await handleToken(
      tokenRequest({
        grant_type: "client_credentials",
        client_id: "tmpr_cc5",
        client_secret: "old",
      }),
      db,
    );
    expect(expired.status).toBe(401);
  });

  it("accepts credentials via HTTP Basic", async () => {
    await seedTemperClient(sql, "tmpr_cc6", "basic-secret");
    const basic = Buffer.from("tmpr_cc6:basic-secret").toString("base64");
    const res = await handleToken(
      new Request("https://as/oauth/token", {
        method: "POST",
        headers: { authorization: `Basic ${basic}` },
        body: new URLSearchParams({ grant_type: "client_credentials" }),
      }),
      db,
    );
    expect(res.status).toBe(200);
  });

  it("ignores a scope param on a temper-issued machine client — the tmpr_ claim shape is a wire contract", async () => {
    await seedTemperClient(sql, "tmpr_scope", "s3cr3t");
    const res = await handleToken(
      tokenRequest({
        grant_type: "client_credentials",
        client_id: "tmpr_scope",
        client_secret: "s3cr3t",
        scope: "temper:call",
      }),
      db,
    );
    expect(res.status).toBe(200);
    const jwks = createLocalJWKSet(await getPublicJwks());
    const { payload } = await jwtVerify((await res.json()).access_token as string, jwks, {
      issuer: "https://issuer.test",
      audience: "https://audience.test",
    });
    expect(payload.scope).toBeUndefined();
  });
});

describe("client_credentials grant — DCR (Connect) clients", () => {
  let sql: postgres.Sql;
  let db: NeonClient;

  beforeAll(async () => {
    const { privateKey } = await generateKeyPair("Ed25519", { extractable: true });
    process.env.AS_SIGNING_KEY_PKCS8 = await exportPKCS8(privateKey);
    process.env.AS_SIGNING_KID = "test-kid-1";
    process.env.AS_ISSUER = "https://issuer.test";
    process.env.AS_AUDIENCE = "https://audience.test";
    process.env.AS_ACCESS_TTL_SECONDS = "900";
    ({ sql, db } = makeTestDb());
  });

  const originalConnectEnabled = process.env.AS_DCR_CONNECT_ENABLED;

  afterAll(async () => {
    await sql.end();
    if (originalConnectEnabled === undefined) {
      delete process.env.AS_DCR_CONNECT_ENABLED;
    } else {
      process.env.AS_DCR_CONNECT_ENABLED = originalConnectEnabled;
    }
  });

  beforeEach(async () => {
    await sql`TRUNCATE kb_machine_clients CASCADE`;
    await sql`TRUNCATE kb_oauth_dcr_clients`;
    await sql`DELETE FROM kb_profiles WHERE handle LIKE 'agent-%'`;
    process.env.AS_DCR_CONNECT_ENABLED = "true";
  });

  async function registerConnectClient(): Promise<{ clientId: string; secret: string }> {
    const res = await handleClientRegistration(
      new Request("https://as/oauth/clients", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          client_name: "probe connector",
          redirect_uris: ["https://connect.vercel.com/callback"],
          grant_types: ["client_credentials"],
          token_endpoint_auth_method: "client_secret_basic",
        }),
      }),
      db,
    );
    expect(res.status).toBe(201);
    const body = (await res.json()) as { client_id: string; client_secret: string };
    return { clientId: body.client_id, secret: body.client_secret };
  }

  function mintRequest(clientId: string, secret: string, scope?: string): Request {
    const basic = Buffer.from(`${clientId}:${secret}`).toString("base64");
    return new Request("https://as/oauth/token", {
      method: "POST",
      headers: { authorization: `Basic ${basic}` },
      body: new URLSearchParams({
        grant_type: "client_credentials",
        ...(scope ? { scope } : {}),
      }),
    });
  }

  it("mints with the requested scope carried as the token's scope claim", async () => {
    const { clientId, secret } = await registerConnectClient();

    const res = await handleToken(mintRequest(clientId, secret, "temper:call"), db);
    expect(res.status).toBe(200);
    const body = (await res.json()) as { access_token: string; expires_in: number };
    expect(body.expires_in).toBe(900);

    const jwks = createLocalJWKSet(await getPublicJwks());
    const { payload } = await jwtVerify(body.access_token, jwks, {
      issuer: "https://issuer.test",
      audience: "https://audience.test",
    });
    expect(payload.azp).toBe(clientId);
    expect(payload.gty).toBe("client-credentials");
    expect(payload.sub).toBe(`${clientId}@clients`);
    // The measurement: what was asked for rides the token verbatim — enscoping is Phase 1.
    expect(payload.scope).toBe("temper:call");
  });

  it("mints without a scope claim when none was requested", async () => {
    const { clientId, secret } = await registerConnectClient();

    const res = await handleToken(mintRequest(clientId, secret), db);
    expect(res.status).toBe(200);
    const jwks = createLocalJWKSet(await getPublicJwks());
    const { payload } = await jwtVerify((await res.json()).access_token as string, jwks, {
      issuer: "https://issuer.test",
      audience: "https://audience.test",
    });
    expect(payload.scope).toBeUndefined();
  });

  it("refuses unauthorized_client when the registration lacks the client_credentials grant", async () => {
    // Registered with a non-minting grant set (what a later connector edit could produce);
    // registration itself only ever mints rows whose Connect class includes the grant.
    const clientId = "conn_test-nogrant";
    await sql`
      INSERT INTO kb_oauth_dcr_clients
        (client_id, client_secret_hash, client_name, grant_types, redirect_uris,
         token_endpoint_auth_method)
      VALUES (${clientId}, ${hashToken("s3cr3t")}, 'probe connector',
              ${["authorization_code"]}, ${["https://connect.vercel.com/callback"]},
              'client_secret_basic')
    `;

    const res = await handleToken(mintRequest(clientId, "s3cr3t", "temper:call"), db);
    expect(res.status).toBe(401);
    expect(((await res.json()) as { error: string }).error).toBe("unauthorized_client");
  });

  it("refuses an existing conn_ client with invalid_client once AS_DCR_CONNECT_ENABLED is unset", async () => {
    // Registered while the flag was on: a row and a secret that verifies.
    const { clientId, secret } = await registerConnectClient();
    delete process.env.AS_DCR_CONNECT_ENABLED;

    const res = await handleToken(mintRequest(clientId, secret, "temper:call"), db);
    expect(res.status).toBe(401);
    const body = (await res.json()) as { error: string; access_token?: string };
    expect(body.error).toBe("invalid_client");
    expect(body.access_token).toBeUndefined();
  });

  it("rejects a DCR client presenting a wrong secret with invalid_client", async () => {
    const { clientId } = await registerConnectClient();

    const res = await handleToken(mintRequest(clientId, "wrong"), db);
    expect(res.status).toBe(401);
    expect(((await res.json()) as { error: string }).error).toBe("invalid_client");
  });
});
