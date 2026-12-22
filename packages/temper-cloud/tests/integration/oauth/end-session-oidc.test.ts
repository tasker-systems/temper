import { exportPKCS8, generateKeyPair } from "jose";
import type postgres from "postgres";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import type { NeonClient } from "../../../src/db.js";
import { logger } from "../../../src/logger.js";
import {
  handleEndSession,
  handleUpstreamLogoutReturn,
  MAX_CARRIED_STATE_LENGTH,
} from "../../../src/oauth/end-session.js";
import { clearUpstreamCaches, discover } from "../../../src/oidc/upstream.js";
import { makeTestDb, truncateOauthTables } from "../helpers/oauth-db.js";
import { login } from "../helpers/oauth-flows.js";

/**
 * Sign-out on an instance whose active upstream is an OpenID Connect connector.
 *
 * The front channel of `/oauth/logout` sends the browser on to the upstream provider's
 * `end_session_endpoint`, so the provider's session ends too, and the provider sends it back to
 * `/oauth/oidc/logout-callback`. Where the browser finally lands is decided only by
 * `AS_POST_LOGOUT_REDIRECTS`, checked before the upstream leg and again on the way back. Without an
 * active connector, or an upstream that names no end-session address, sign-out is temper's side
 * only, exactly as it is without a connector.
 */

const AS_ISSUER = "https://issuer.test";
const RETURN_ADDRESS = `${AS_ISSUER}/oauth/oidc/logout-callback`;
const UI_HOME = "https://temper.example.com";

const UPSTREAM = "https://upstream.example.com";
const UPSTREAM_ISSUER = `${UPSTREAM}/`;
const DISCOVERY_URL = `${UPSTREAM}/.well-known/openid-configuration`;
const UPSTREAM_END_SESSION = `${UPSTREAM}/oidc/logout`;
const UPSTREAM_CLIENT_ID = "upstream-client";

describe("end-session with an OIDC upstream", () => {
  let sql: postgres.Sql;
  let db: NeonClient;
  let discovery: Record<string, unknown>;
  let discoveryResponse: (() => Promise<Response>) | undefined;
  let fetched: string[];
  let errorLog: ReturnType<typeof vi.spyOn>;

  function frontChannel(params: Record<string, string>): Promise<Response> {
    const url = new URL("https://as/oauth/logout");
    url.search = new URLSearchParams(params).toString();
    return handleEndSession(new Request(url), db);
  }

  function uiSignOut(state?: string): Promise<Response> {
    return frontChannel({
      client_id: "ui",
      post_logout_redirect_uri: UI_HOME,
      ...(state === undefined ? {} : { state }),
    });
  }

  function returnWith(query: string): Response {
    return handleUpstreamLogoutReturn(new Request(`${RETURN_ADDRESS}${query}`));
  }

  function carried(value: unknown): string {
    return Buffer.from(JSON.stringify(value)).toString("base64url");
  }

  async function insertConnector(active = true) {
    await sql`INSERT INTO kb_oidc_idp (connector_key, is_active, issuer, client_id, provider_tag,
                verified_email_sub_prefixes)
              VALUES ('upstream', ${active}, ${UPSTREAM_ISSUER}, ${UPSTREAM_CLIENT_ID}, 'test-provider',
                ${["google-oauth2|"]})`;
  }

  /** The upstream redirect a response makes, or a failure naming where it went instead. */
  function upstreamLeg(res: Response): URL {
    expect(res.status).toBe(302);
    const location = new URL(res.headers.get("location") as string);
    expect(`${location.origin}${location.pathname}`).toBe(UPSTREAM_END_SESSION);
    return location;
  }

  function isSignedOutPage(res: Response): void {
    expect(res.status).toBe(200);
    expect(res.headers.get("location")).toBeNull();
    expect(res.headers.get("content-type")).toMatch(/^text\/html/);
  }

  beforeAll(async () => {
    const { privateKey } = await generateKeyPair("Ed25519", { extractable: true });
    process.env.AS_SIGNING_KEY_PKCS8 = await exportPKCS8(privateKey);
    process.env.AS_SIGNING_KID = "test-kid-1";
    process.env.AS_ISSUER = AS_ISSUER;
    process.env.AS_AUDIENCE = "https://audience.test";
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
    clearUpstreamCaches();
    process.env.AS_POST_LOGOUT_REDIRECTS = JSON.stringify({ ui: [UI_HOME] });
    discovery = {
      issuer: UPSTREAM_ISSUER,
      authorization_endpoint: `${UPSTREAM}/authorize`,
      token_endpoint: `${UPSTREAM}/oauth/token`,
      jwks_uri: `${UPSTREAM}/.well-known/jwks.json`,
      end_session_endpoint: UPSTREAM_END_SESSION,
    };
    discoveryResponse = undefined;
    fetched = [];
    errorLog = vi.spyOn(logger, "error");
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: string | URL | Request) => {
        const url =
          typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
        fetched.push(url);
        if (url === DISCOVERY_URL) {
          return discoveryResponse ? discoveryResponse() : Response.json(discovery);
        }
        return new Response("unexpected", { status: 599 });
      }),
    );
  });

  afterEach(() => {
    errorLog.mockRestore();
    vi.unstubAllGlobals();
  });

  describe("without an active connector", () => {
    it("redirects to the registered address and calls nothing upstream", async () => {
      const res = await uiSignOut("s1");
      expect(res.status).toBe(302);
      expect(res.headers.get("location")).toBe(`${UI_HOME}/?state=s1`);
      expect(fetched).toEqual([]);
    });

    it("treats an inactive connector as none", async () => {
      await insertConnector(false);
      const res = await uiSignOut();
      expect(res.headers.get("location")).toBe(UI_HOME);
      expect(fetched).toEqual([]);
    });
  });

  describe("the upstream leg", () => {
    beforeEach(async () => {
      await insertConnector();
    });

    it("sends the browser to the upstream end-session address, carrying where it lands", async () => {
      const leg = upstreamLeg(await uiSignOut("s1"));
      expect(leg.searchParams.get("client_id")).toBe(UPSTREAM_CLIENT_ID);
      expect(leg.searchParams.get("post_logout_redirect_uri")).toBe(RETURN_ADDRESS);
      expect(leg.searchParams.has("id_token_hint")).toBe(false);
      const state = leg.searchParams.get("state") as string;
      expect(JSON.parse(Buffer.from(state, "base64url").toString("utf8"))).toEqual({
        client_id: "ui",
        post_logout_redirect_uri: UI_HOME,
        state: "s1",
      });
    });

    it("still goes upstream for an address that is not registered, carrying nothing", async () => {
      const leg = upstreamLeg(
        await frontChannel({ client_id: "ui", post_logout_redirect_uri: "https://evil.example" }),
      );
      expect(leg.searchParams.has("state")).toBe(false);
    });

    it("still goes upstream when no client or address is named, carrying nothing", async () => {
      const leg = upstreamLeg(await frontChannel({}));
      expect(leg.searchParams.has("state")).toBe(false);
    });

    it("still goes upstream when the registered addresses are unusable, carrying nothing", async () => {
      process.env.AS_POST_LOGOUT_REDIRECTS = "{not json";
      const leg = upstreamLeg(await uiSignOut());
      expect(leg.searchParams.has("state")).toBe(false);
      expect(
        errorLog.mock.calls.some((call) => String(call[1]).includes("AS_POST_LOGOUT_REDIRECTS")),
      ).toBe(true);
    });

    it("drops a client state over the cap, and keeps the sign-out and the address", async () => {
      const leg = upstreamLeg(await uiSignOut("x".repeat(MAX_CARRIED_STATE_LENGTH + 1)));
      const state = leg.searchParams.get("state") as string;
      expect(JSON.parse(Buffer.from(state, "base64url").toString("utf8"))).toEqual({
        client_id: "ui",
        post_logout_redirect_uri: UI_HOME,
      });
    });

    it("keeps a client state at the cap", async () => {
      const full = "x".repeat(MAX_CARRIED_STATE_LENGTH);
      const leg = upstreamLeg(await uiSignOut(full));
      const state = leg.searchParams.get("state") as string;
      expect(JSON.parse(Buffer.from(state, "base64url").toString("utf8")).state).toBe(full);
    });

    it("replaces any client_id or state the upstream address already carries", async () => {
      discovery.end_session_endpoint = `${UPSTREAM_END_SESSION}?client_id=other&state=stale&ui=1`;
      const leg = upstreamLeg(await uiSignOut("s1"));
      expect(leg.searchParams.getAll("client_id")).toEqual([UPSTREAM_CLIENT_ID]);
      expect(leg.searchParams.getAll("state")).toHaveLength(1);
      expect(leg.searchParams.get("state")).not.toBe("stale");
      expect(leg.searchParams.get("ui")).toBe("1");

      const bare = upstreamLeg(
        await frontChannel({ client_id: "ui", post_logout_redirect_uri: "https://evil.example" }),
      );
      expect(bare.searchParams.has("state")).toBe(false);
    });

    it("drops a client state whose encoding would be too long, and still lands", async () => {
      const leg = upstreamLeg(await uiSignOut("\u0001".repeat(MAX_CARRIED_STATE_LENGTH)));
      const state = leg.searchParams.get("state") as string;
      expect(JSON.parse(Buffer.from(state, "base64url").toString("utf8"))).toEqual({
        client_id: "ui",
        post_logout_redirect_uri: UI_HOME,
      });
      expect(returnWith(`?state=${state}`).headers.get("location")).toBe(UI_HOME);
    });

    it("takes a form POST without a token the same way", async () => {
      const res = await handleEndSession(
        new Request("https://as/oauth/logout", {
          method: "POST",
          body: new URLSearchParams({ client_id: "ui", post_logout_redirect_uri: UI_HOME }),
        }),
        db,
      );
      upstreamLeg(res);
    });

    it("leaves the back channel alone: it ends the chain and calls nothing upstream", async () => {
      const issued = await login(db, {
        relay: "rs-oidc-back",
        code: "c-oidc-back",
        profileId: null,
      });
      const res = await handleEndSession(
        new Request("https://as/oauth/logout", {
          method: "POST",
          body: new URLSearchParams({
            client_id: "cli",
            refresh_token: issued.refresh_token as string,
          }),
        }),
        db,
      );
      expect(res.status).toBe(204);
      expect(fetched).toEqual([]);
    });
  });

  describe("a connector that cannot be read", () => {
    function signOutWith(store: NeonClient): Promise<Response> {
      const url = new URL("https://as/oauth/logout");
      url.search = new URLSearchParams({
        client_id: "ui",
        post_logout_redirect_uri: UI_HOME,
      }).toString();
      return handleEndSession(new Request(url), store);
    }

    it("fails: sign-out is temper's side only", async () => {
      const failing = (() => Promise.reject(new Error("store down"))) as unknown as NeonClient;
      const res = await signOutWith(failing);
      expect(res.headers.get("location")).toBe(UI_HOME);
      expect(
        errorLog.mock.calls.some((call) =>
          String(call[1]).includes("ending temper's session only"),
        ),
      ).toBe(true);
    });

    it("does not answer: sign-out finishes within a bounded time", async () => {
      const hung = (() => new Promise(() => {})) as unknown as NeonClient;
      const started = Date.now();
      const res = await signOutWith(hung);
      expect(Date.now() - started).toBeLessThan(5000);
      expect(res.headers.get("location")).toBe(UI_HOME);
    }, 10_000);
  });

  describe("an upstream that cannot take part", () => {
    beforeEach(async () => {
      await insertConnector();
    });

    it("names no end-session address: sign-out is temper's side only", async () => {
      delete discovery.end_session_endpoint;
      const res = await uiSignOut();
      expect(res.headers.get("location")).toBe(UI_HOME);
    });

    it("names an end-session address that is not https: treated as none", async () => {
      discovery.end_session_endpoint = "http://upstream.example.com/oidc/logout";
      const res = await uiSignOut();
      expect(res.headers.get("location")).toBe(UI_HOME);
    });

    it("fails discovery: sign-out is temper's side only", async () => {
      discoveryResponse = async () => new Response("down", { status: 500 });
      const res = await uiSignOut();
      expect(res.headers.get("location")).toBe(UI_HOME);
    });

    it("does not answer discovery: sign-out finishes within a bounded time", async () => {
      discoveryResponse = () => new Promise<Response>(() => {});
      const started = Date.now();
      const res = await uiSignOut();
      expect(Date.now() - started).toBeLessThan(5000);
      expect(res.headers.get("location")).toBe(UI_HOME);
    }, 10_000);
  });

  it("sign-in discovery ignores an end-session address that is not https", async () => {
    discovery.end_session_endpoint = "http://upstream.example.com/oidc/logout";
    const doc = await discover(UPSTREAM_ISSUER);
    expect(doc.end_session_endpoint).toBeUndefined();
    expect(doc.authorization_endpoint).toBe(`${UPSTREAM}/authorize`);
  });

  describe("the return from upstream", () => {
    it("lands on the carried address, returning the client state, with no connector at all", async () => {
      const res = returnWith(
        `?state=${carried({ client_id: "ui", post_logout_redirect_uri: UI_HOME, state: "s1" })}`,
      );
      expect(res.status).toBe(302);
      expect(res.headers.get("location")).toBe(`${UI_HOME}/?state=s1`);
      expect(fetched).toEqual([]);
    });

    it("re-checks the address: one no longer registered shows the signed-out page", async () => {
      const state = carried({ client_id: "ui", post_logout_redirect_uri: UI_HOME });
      process.env.AS_POST_LOGOUT_REDIRECTS = JSON.stringify({ ui: ["https://other.example.com"] });
      isSignedOutPage(returnWith(`?state=${state}`));
    });

    it("never redirects to an address the registry does not hold for that client", async () => {
      for (const value of [
        { client_id: "ui", post_logout_redirect_uri: "https://evil.example" },
        { client_id: "cli", post_logout_redirect_uri: UI_HOME },
      ]) {
        isSignedOutPage(returnWith(`?state=${carried(value)}`));
      }
    });

    it("shows the signed-out page for a state it cannot read", async () => {
      for (const query of [
        "",
        "?state=",
        "?state=%%%",
        `?state=${Buffer.from("not json").toString("base64url")}`,
        `?state=${carried(["ui", UI_HOME])}`,
        `?state=${carried({ client_id: "ui", post_logout_redirect_uri: UI_HOME, extra: "x" })}`,
        `?state=${Buffer.from(`{"client_id":"ui","post_logout_redirect_uri":"${UI_HOME}","__proto__":{"state":"x"}}`).toString("base64url")}`,
        `?state=${carried({ client_id: "ui", post_logout_redirect_uri: 7 })}`,
        `?state=${carried({ client_id: "ui", post_logout_redirect_uri: UI_HOME, state: 1 })}`,
        `?state=${carried({ client_id: "ui", post_logout_redirect_uri: UI_HOME, state: "x".repeat(MAX_CARRIED_STATE_LENGTH + 1) })}`,
        `?state=${"A".repeat(8192)}`,
      ]) {
        isSignedOutPage(returnWith(query));
      }
    });

    it("never starts another upstream leg, even with a connector active", async () => {
      await insertConnector();
      isSignedOutPage(returnWith(""));
      const res = returnWith(
        `?state=${carried({ client_id: "ui", post_logout_redirect_uri: UI_HOME })}`,
      );
      expect(res.headers.get("location")).toBe(UI_HOME);
      expect(fetched).toEqual([]);
    });

    it("completes the round trip the leg started", async () => {
      await insertConnector();
      const leg = upstreamLeg(await uiSignOut("s1"));
      const back = returnWith(`?state=${leg.searchParams.get("state")}`);
      expect(back.headers.get("location")).toBe(`${UI_HOME}/?state=s1`);
    });
  });
});
