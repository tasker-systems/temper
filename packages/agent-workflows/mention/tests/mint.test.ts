import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { LINK_STATE_DOOR, MINT_DOOR, signRequestV2 } from "../agent/lib/link.js";
import { requestMintedToken } from "../agent/lib/mint.js";

describe("requestMintedToken", () => {
  /** A 4-segment principal — the shape most likely to be silently mangled by a parse. */
  const PRINCIPAL = "slack:T012AB3CD:bot:U024BE7LH";

  /** Distinct on purpose: every secret assertion below is vacuous if these are equal. */
  const MINT_SECRET = "mint-s3cret";
  const LINK_SECRET = "link-s3cret";

  /** Stub the endpoint with a fixed JSON body and capture what the agent sent. */
  function stubFetch(status: number, body: unknown) {
    const fetchMock = vi.fn(async () => new Response(JSON.stringify(body), { status }));
    vi.stubGlobal("fetch", fetchMock);
    return fetchMock;
  }

  function sentInit(fetchMock: ReturnType<typeof stubFetch>) {
    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    return { url, init, headers: init.headers as Record<string, string> };
  }

  beforeEach(() => {
    vi.stubEnv("TEMPER_API_URL", "https://temper.test/");
    vi.stubEnv("SLACK_MINT_SECRET", MINT_SECRET);
    // Present, and WRONG for this route. If the module reaches for it, the signature tests fail.
    vi.stubEnv("SLACK_LINK_SECRET", LINK_SECRET);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    vi.unstubAllEnvs();
  });

  // FAILS IF: the distinctness assert is not WIRED into the mint call.
  //
  // This is the necessary complement to the signing test below, which can only distinguish the two
  // keys in an environment that already HAS them distinct — the `beforeEach` above supplies that,
  // and production may not. `getToken` (`lib/mcp-auth.ts`) reaches this function without going
  // through `requestLinkState`, so the mint path needs its own assert rather than inheriting one.
  // Fails CLOSED: the most privileged call in the agent is not made at all.
  it("makes no mint call when the two secrets collide", async () => {
    vi.stubEnv("SLACK_LINK_SECRET", MINT_SECRET); // the copy-paste an operator actually makes
    const fetchMock = stubFetch(200, { status: "refused", reason: "not_vaulted", authorize_url: "https://idp.test/authorize?state=n" });

    await expect(requestMintedToken(PRINCIPAL)).rejects.toThrow(/same value/);
    expect(fetchMock).not.toHaveBeenCalled();
  });

  // FAILS IF: the module signs with SLACK_LINK_SECRET (or any key other than SLACK_MINT_SECRET).
  // This is the one that catches a reuse of the link key — the privilege split at
  // config.rs:32-48 is the whole reason `/internal/slack/mint` has its own router and layer.
  // temper's own e2e `mint_refuses_the_link_state_key` is the server-side half of this pair.
  it("signs with SLACK_MINT_SECRET, never SLACK_LINK_SECRET", async () => {
    const fetchMock = stubFetch(200, { status: "refused", reason: "not_vaulted", authorize_url: "https://idp.test/authorize?state=n" });

    await requestMintedToken(PRINCIPAL);

    const { init, headers } = sentInit(fetchMock);
    const timestamp = headers["X-Temper-Timestamp"];

    // The v2 signature: the mint key, the mint door, this request's nonce.
    const nonce = headers["X-Temper-Nonce"];
    expect(nonce).toMatch(/^[0-9a-f]{32}$/);
    const v2 = (secret: string, door: string) =>
      signRequestV2(secret, "POST", door, timestamp, nonce, init.body as string);
    expect(headers["X-Temper-Signature-V2"]).toBe(v2(MINT_SECRET, MINT_DOOR));
    expect(headers["X-Temper-Signature-V2"]).not.toBe(v2(LINK_SECRET, MINT_DOOR));
    expect(headers["X-Temper-Signature-V2"]).not.toBe(v2(MINT_SECRET, LINK_STATE_DOOR));
  });

  // FAILS IF: SLACK_MINT_SECRET stops being required — e.g. someone "helpfully" falls back to
  // SLACK_LINK_SECRET when it is unset. With the link secret stubbed and non-empty, a fallback
  // would sign happily instead of throwing, so this asserts the absence of that fallback.
  it("throws when SLACK_MINT_SECRET is missing rather than falling back", async () => {
    vi.stubEnv("SLACK_MINT_SECRET", "");
    stubFetch(200, { status: "refused", reason: "not_vaulted", authorize_url: "https://idp.test/authorize?state=n" });

    await expect(requestMintedToken(PRINCIPAL)).rejects.toThrow("SLACK_MINT_SECRET");
  });

  // FAILS IF: expires_at_ms is treated as seconds anywhere on this side — a `/ 1000` or a
  // `new Date(secs)` would land the expiry in 1970 while still "having a value". Asserting
  // presence would pass in that world; asserting MAGNITUDE and the resulting year does not.
  it("carries expires_at_ms through as epoch MILLISECONDS, unscaled", async () => {
    // 2026-07-20T00:00:00Z in ms. As seconds this instant is 1970-01-20.
    const EXPIRES_AT_MS = 1_784_505_600_000;
    stubFetch(200, { status: "token", access_token: "at-abc", expires_at_ms: EXPIRES_AT_MS });

    const outcome = await requestMintedToken(PRINCIPAL);

    if (outcome.status !== "token") throw new Error("expected the token arm");
    expect(outcome.expires_at_ms).toBe(EXPIRES_AT_MS);
    // Millisecond magnitude: epoch-seconds for any plausible date is < 1e11.
    expect(outcome.expires_at_ms).toBeGreaterThan(1e12);
    expect(new Date(outcome.expires_at_ms).getUTCFullYear()).toBe(2026);
  });

  // FAILS IF: the token arm loses its token, or the union stops narrowing on `status` — the
  // contract with the Rust `#[serde(tag = "status")]` enum at slack_mint.rs:38-57.
  it("returns the token arm with the access token", async () => {
    stubFetch(200, { status: "token", access_token: "at-abc", expires_at_ms: 1_784_505_600_000 });

    const outcome = await requestMintedToken(PRINCIPAL);

    if (outcome.status !== "token") throw new Error("expected the token arm");
    expect(outcome.access_token).toBe("at-abc");
  });

  // FAILS IF: a refusal is mapped onto an error. Every one of these is a 200 — "the request
  // was fine; there is nothing to mint, and here is why" — so throwing would collapse a fact
  // the user needs a specific sentence for into the generic retry line.
  //
  // FAILS ALSO IF: the nested tags are flattened or dropped on the way through. `status`,
  // `reason` and `kind` are three DISTINCT discriminators precisely so they nest without
  // collision (`temper-core/src/types/slack.rs`, on why `Standing` is a struct variant under a
  // `reason` tag rather than a newtype under `kind`), and the `standing` arm is the only one
  // that carries a payload — so it is the one a careless re-shape would silently lose.
  it.each([
    [{ status: "refused", reason: "not_linked" }],
    [{ status: "refused", reason: "not_vaulted", authorize_url: "https://idp.test/authorize?state=n" }],
    [{ status: "refused", reason: "standing", refusal: { kind: "denied" } }],
    [{ status: "refused", reason: "standing", refusal: { kind: "requested" } }],
    [{ status: "refused", reason: "standing", refusal: { kind: "revoked" } }],
    [{ status: "refused", reason: "standing", refusal: { kind: "deactivated" } }],
    [{ status: "refused", reason: "standing", refusal: { kind: "no_standing" } }],
    [
      {
        status: "refused",
        reason: "standing",
        refusal: { kind: "unrecognized_standing", raw: "quarantined" },
      },
    ],
  ])("returns %j as a value, not a throw, and preserves every tag", async (body) => {
    stubFetch(200, body);

    await expect(requestMintedToken(PRINCIPAL)).resolves.toEqual(body);
  });

  // FAILS IF: the mint body stops being held to the `SlackMintResponse` arms at the boundary —
  // an unrecognized `status` (a server arm this agent has never heard of) would be cast to
  // MintOutcome and flow into the channel's `status` branching as if it were one of the two arms.
  it("throws on a drifted status instead of returning it as a MintOutcome", async () => {
    stubFetch(200, { status: "quarantined" });

    await expect(requestMintedToken(PRINCIPAL)).rejects.toThrow(
      "mint returned an unrecognized response (status: quarantined",
    );
  });

  // FAILS IF: a `not_vaulted` refusal is accepted without its re-link URL. The reply for that arm
  // is built around the URL; accepting it bare would hand `notVaultedPrompt` `undefined` and put
  // the literal string "undefined" where the remedy should be.
  it("throws when not_vaulted arrives without its re-link URL, naming the likely skew", async () => {
    stubFetch(200, { status: "refused", reason: "not_vaulted" });

    await expect(requestMintedToken(PRINCIPAL)).rejects.toThrow(
      /reason: not_vaulted, authorize_url: undefined\) — not_vaulted without authorize_url: is temper-api older than this agent\?/,
    );
  });

  // FAILS IF: an EMPTY re-link URL is accepted. The reply would read "Reconnect your account: "
  // with nothing after it — a remedy-shaped sentence with no remedy.
  it("throws when not_vaulted carries an empty re-link URL", async () => {
    stubFetch(200, { status: "refused", reason: "not_vaulted", authorize_url: "" });

    await expect(requestMintedToken(PRINCIPAL)).rejects.toThrow(/reason: not_vaulted/);
  });

  // FAILS IF: the error text ever carries the body. It is logged by the channel's catch, and a
  // malformed body may still hold a credential.
  it("never puts the response body into the error", async () => {
    stubFetch(200, { status: "refused", reason: "standing", note: "secret-nonce" });

    const err = (await requestMintedToken(PRINCIPAL).catch((e: unknown) => e)) as Error;
    expect(err.message).not.toContain("secret-nonce");
    expect(err.message).toContain("reason: standing");
  });

  // FAILS IF: the token arm is accepted with its credential or expiry missing — the cache would
  // store a token-less outcome and a later call would present `undefined` as a bearer token.
  it("throws when the token arm is missing its token or expiry", async () => {
    stubFetch(200, { status: "token" });

    await expect(requestMintedToken(PRINCIPAL)).rejects.toThrow(
      "mint returned an unrecognized response (status: token",
    );
  });

  // FAILS IF: the principal is split/reordered, the route path drifts from /internal/slack/mint
  // (e.g. copied as link-state), or the base URL's trailing slash is doubled up.
  it("posts the WHOLE principal to the mint route with no trailing-slash dupe", async () => {
    const fetchMock = stubFetch(200, { status: "refused", reason: "not_vaulted", authorize_url: "https://idp.test/authorize?state=n" });

    await requestMintedToken(PRINCIPAL);

    const { url, init, headers } = sentInit(fetchMock);
    expect(url).toBe("https://temper.test/internal/slack/mint");
    expect(init.body).toBe(JSON.stringify({ slack_principal_id: PRINCIPAL }));
    expect(headers["X-Temper-Timestamp"]).toMatch(/^\d+$/);
    // FAILS IF: the retired `"{timestamp}.{body}"` construction rides beside v2 again. On this door
    // it is a request for a human's token, and it binds neither the door nor the occasion.
    expect(headers).not.toHaveProperty("X-Temper-Signature");
  });

  it("sends whichever names it was given beside the principal", async () => {
    const fetchMock = stubFetch(200, { status: "refused", reason: "not_linked" });

    await requestMintedToken(PRINCIPAL, { slack_user_name: "Dana" });

    const [, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(init.body).toBe(
      JSON.stringify({ slack_principal_id: PRINCIPAL, slack_user_name: "Dana" }),
    );
  });

  // FAILS IF: a non-2xx is swallowed and returned as an outcome. A 401 here means the mint
  // secret drifted from temper-api's; silence would leave the user with nothing.
  it("throws on a non-2xx", async () => {
    stubFetch(401, {});

    await expect(requestMintedToken(PRINCIPAL)).rejects.toThrow("mint failed: 401");
  });
});
