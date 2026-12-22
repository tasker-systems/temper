import { exportPKCS8, generateKeyPair } from "jose";
import type postgres from "postgres";
import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import type { NeonClient } from "../../../src/db.js";
import { logger } from "../../../src/logger.js";
import { handleEndSession } from "../../../src/oauth/end-session.js";
import { hashToken } from "../../../src/oauth/mint.js";
import { makeTestDb, truncateOauthTables } from "../helpers/oauth-db.js";
import {
  login,
  refresh,
  type TokenErrorBody,
  type TokenSuccessBody,
} from "../helpers/oauth-flows.js";

/**
 * The end-session endpoint (`/oauth/logout`), both of its channels.
 *
 * The back channel (a POST carrying `refresh_token`) ends the refresh chain that token belongs to,
 * and only for the client that chain was issued to; possession of a token of the chain is the only
 * thing that can end it, and every request gets the same answer whether or not it ended anything.
 * The front channel (a browser GET, or a POST without a token) ends nothing and redirects only to
 * an address registered exactly for the client, otherwise showing a page that echoes nothing.
 */

const UI_HOME = "https://temper.example.com";

describe("end-session endpoint", () => {
  let sql: postgres.Sql;
  let db: NeonClient;

  function backChannel(fields: Record<string, string>): Promise<Response> {
    return handleEndSession(
      new Request("https://as/oauth/logout", {
        method: "POST",
        body: new URLSearchParams(fields),
      }),
      db,
    );
  }

  function frontChannel(params: Record<string, string>): Promise<Response> {
    const url = new URL("https://as/oauth/logout");
    url.search = new URLSearchParams(params).toString();
    return handleEndSession(new Request(url), db);
  }

  async function liveTokensOfChainOf(refreshToken: string): Promise<number> {
    const rows = await sql`
      SELECT count(*)::int AS n FROM kb_oauth_refresh_tokens
       WHERE revoked_at IS NULL
         AND chain_id = (SELECT chain_id FROM kb_oauth_refresh_tokens
                          WHERE token_hash = ${hashToken(refreshToken)})`;
    return (rows[0] as { n: number }).n;
  }

  beforeAll(async () => {
    const { privateKey } = await generateKeyPair("Ed25519", { extractable: true });
    process.env.AS_SIGNING_KEY_PKCS8 = await exportPKCS8(privateKey);
    process.env.AS_SIGNING_KID = "test-kid-1";
    process.env.AS_ISSUER = "https://issuer.test";
    process.env.AS_AUDIENCE = "https://audience.test";
    process.env.AS_ACCESS_TTL_SECONDS = "900";
    process.env.AS_REFRESH_TTL_SECONDS = "2592000";
    process.env.AS_REFRESH_CHAIN_MAX_SECONDS = "7776000";
    process.env.AS_CLIENTS = JSON.stringify({
      cli: ["http://localhost/cb"],
      ui: ["http://localhost/cb"],
    });
    ({ sql, db } = makeTestDb());
  });

  afterAll(async () => {
    delete process.env.AS_POST_LOGOUT_REDIRECTS;
    await sql.end();
  });

  beforeEach(async () => {
    await truncateOauthTables(sql);
    process.env.AS_POST_LOGOUT_REDIRECTS = JSON.stringify({ ui: [UI_HOME] });
  });

  describe("back channel", () => {
    it("ends the chain of a live token, so it no longer refreshes", async () => {
      const issued = await login(db, { relay: "rs-live", code: "c-live", profileId: null });

      const res = await backChannel({
        client_id: "cli",
        refresh_token: issued.refresh_token as string,
      });
      expect(res.status).toBe(204);
      expect(await liveTokensOfChainOf(issued.refresh_token as string)).toBe(0);

      const after = await refresh(db, issued.refresh_token);
      expect(after.status).toBe(400);
      expect((await after.json()) as TokenErrorBody).toEqual({ error: "invalid_grant" });
    });

    it("ends the chain when presented an already-rotated token of it", async () => {
      // A request racing a refresh can leave the previous token in the client's session; signing
      // out with it must still end the session the successor carries.
      const first = await login(db, { relay: "rs-rot", code: "c-rot", profileId: null });
      const second = (await (await refresh(db, first.refresh_token)).json()) as TokenSuccessBody;

      const res = await backChannel({
        client_id: "cli",
        refresh_token: first.refresh_token as string,
      });
      expect(res.status).toBe(204);
      expect(await liveTokensOfChainOf(second.refresh_token as string)).toBe(0);
      expect((await refresh(db, second.refresh_token)).status).toBe(400);
    });

    it("ends nothing for a token presented under another client, and says nothing different", async () => {
      const issued = await login(db, { relay: "rs-wrong", code: "c-wrong", profileId: null });

      const res = await backChannel({
        client_id: "ui",
        refresh_token: issued.refresh_token as string,
      });
      expect(res.status).toBe(204);
      expect(await res.text()).toBe("");
      expect(await liveTokensOfChainOf(issued.refresh_token as string)).toBe(1);
      expect((await refresh(db, issued.refresh_token)).status).toBe(200);
    });

    it("answers an unknown token exactly as it answers a known one", async () => {
      const issued = await login(db, { relay: "rs-unk", code: "c-unk", profileId: null });

      const res = await backChannel({
        client_id: "cli",
        refresh_token: "not-a-token-this-server-issued",
      });
      expect(res.status).toBe(204);
      expect(await res.text()).toBe("");
      expect(res.headers.get("cache-control")).toBe("no-store");
      expect(await liveTokensOfChainOf(issued.refresh_token as string)).toBe(1);
    });

    it("refuses a token without a client id", async () => {
      const issued = await login(db, { relay: "rs-noc", code: "c-noc", profileId: null });
      const res = await backChannel({ refresh_token: issued.refresh_token as string });
      expect(res.status).toBe(400);
      expect(await liveTokensOfChainOf(issued.refresh_token as string)).toBe(1);
    });
  });

  describe("front channel", () => {
    it("redirects to an address registered exactly for the client, returning state unchanged", async () => {
      const res = await frontChannel({
        client_id: "ui",
        post_logout_redirect_uri: UI_HOME,
        state: "s t&=1",
      });
      expect(res.status).toBe(302);
      const location = new URL(res.headers.get("location") as string);
      expect(`${location.origin}${location.pathname}`).toBe(`${UI_HOME}/`);
      expect(location.searchParams.get("state")).toBe("s t&=1");
    });

    it("redirects without a state parameter when none is supplied", async () => {
      const res = await frontChannel({ client_id: "ui", post_logout_redirect_uri: UI_HOME });
      expect(res.status).toBe(302);
      expect(new URL(res.headers.get("location") as string).searchParams.has("state")).toBe(false);
    });

    it.each([
      [
        "an unregistered address",
        { client_id: "ui", post_logout_redirect_uri: "https://evil.test" },
      ],
      ["another client's address", { client_id: "cli", post_logout_redirect_uri: UI_HOME }],
      ["a near miss", { client_id: "ui", post_logout_redirect_uri: `${UI_HOME}.evil.test` }],
      ["no client", { post_logout_redirect_uri: UI_HOME }],
      ["no address", { client_id: "ui", state: "probe-state" }],
    ])("shows the signed-out page for %s, echoing nothing", async (_label, params) => {
      const res = await frontChannel(params as Record<string, string>);
      expect(res.status).toBe(200);
      expect(res.headers.get("content-type")).toMatch(/^text\/html/);
      expect(res.headers.get("location")).toBeNull();
      const body = await res.text();
      for (const value of Object.values(params)) {
        expect(body).not.toContain(value);
      }
    });

    it("shows the signed-out page, not an error, when the registered addresses are unusable", async () => {
      process.env.AS_POST_LOGOUT_REDIRECTS = JSON.stringify({ ui: ["http://temper.example.com"] });
      const errorSpy = vi.spyOn(logger, "error").mockImplementation(() => undefined);
      try {
        const res = await frontChannel({ client_id: "ui", post_logout_redirect_uri: UI_HOME });
        expect(res.status).toBe(200);
        expect(res.headers.get("location")).toBeNull();
        expect(
          errorSpy.mock.calls.some((call) => String(call[1]).includes("AS_POST_LOGOUT_REDIRECTS")),
        ).toBe(true);
      } finally {
        errorSpy.mockRestore();
      }
    });

    it("ends nothing, whatever it is sent", async () => {
      const issued = await login(db, { relay: "rs-front", code: "c-front", profileId: null });
      await frontChannel({
        client_id: "cli",
        post_logout_redirect_uri: UI_HOME,
        refresh_token: issued.refresh_token as string,
      });
      expect(await liveTokensOfChainOf(issued.refresh_token as string)).toBe(1);
    });

    it("treats a form POST without a token as the front channel", async () => {
      const res = await backChannel({ client_id: "ui", post_logout_redirect_uri: UI_HOME });
      expect(res.status).toBe(302);
      expect(res.headers.get("location")).toBe(UI_HOME);
    });
  });
});
