import { exportJWK, generateKeyPair, SignJWT } from "jose";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { OidcConnector } from "../../src/oidc/connector.js";
import { clearUpstreamCaches, verifyIdToken } from "../../src/oidc/upstream.js";

const ISSUER = "https://upstream.example.com/";
const connector: OidcConnector = {
  connector_key: "upstream",
  issuer: ISSUER,
  client_id: "client",
  provider_tag: "test",
  verified_email_sub_prefixes: [],
};
const discovery = {
  issuer: ISSUER,
  authorization_endpoint: `${ISSUER}authorize`,
  token_endpoint: `${ISSUER}token`,
  jwks_uri: `${ISSUER}jwks`,
};

describe("the fetch of the provider's keys", () => {
  afterEach(() => {
    clearUpstreamCaches();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  async function idToken() {
    const { privateKey, publicKey } = await generateKeyPair("RS256");
    const token = await new SignJWT({ nonce: "nonce", sub: "someone" })
      .setProtectedHeader({ alg: "RS256", kid: "key" })
      .setIssuer(ISSUER)
      .setAudience("client")
      .setIssuedAt()
      .setExpirationTime("5m")
      .sign(privateKey);
    return { token, key: { ...(await exportJWK(publicKey)), kid: "key", alg: "RS256" } };
  }

  it("is made with jose's own settings: no redirect is followed", async () => {
    const { token, key } = await idToken();
    const fetched = vi.fn(async (_url: unknown, _init?: RequestInit) =>
      Response.json({ keys: [key] }),
    );
    vi.stubGlobal("fetch", fetched);
    await verifyIdToken(token, discovery, connector, "nonce");
    expect(fetched).toHaveBeenCalledTimes(1);
    const [address, init] = fetched.mock.calls[0] ?? [];
    expect(String(address)).toBe(discovery.jwks_uri);
    expect(init).toMatchObject({ method: "GET", redirect: "manual" });
    expect(new Headers(init?.headers).get("accept")).toContain("application/json");
  });

  it("ends when the time limit does, though the provider never answers", async () => {
    const { token } = await idToken();
    const limits: number[] = [];
    vi.spyOn(AbortSignal, "timeout").mockImplementation((ms) => {
      limits.push(ms);
      return AbortSignal.abort(new DOMException("timed out", "TimeoutError"));
    });
    vi.stubGlobal(
      "fetch",
      (_url: unknown, init?: RequestInit) =>
        new Promise((_resolve, reject) => {
          if (init?.signal?.aborted) {
            reject(init.signal.reason);
          }
        }),
    );
    await expect(verifyIdToken(token, discovery, connector, "nonce")).rejects.toThrow();
    expect(limits).toEqual([4_000]);
  }, 2_000);
});
