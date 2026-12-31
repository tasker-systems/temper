// The upstream half of an OpenID Connect sign-in: discovery, the authorization redirect, the code
// exchange, and id_token verification. Endpoints and keys are discovered from the connector's
// pinned issuer and from nowhere else.
import {
  createRemoteJWKSet,
  customFetch,
  errors,
  type FetchImplementation,
  type JWTPayload,
  jwtVerify,
} from "jose";
import { PENDING_FLOW_TTL_SECONDS } from "../oauth/flow.js";
import type { MintedClaims } from "../oauth/mint.js";
import { type CallNotes, traceCall } from "../tracing.js";
import type { OidcConnector } from "./connector.js";

/**
 * Ceiling on each upstream call, so a slow provider fails the sign-in instead of hanging it. A
 * callback makes up to three (discovery, code exchange, JWKS) and then resolves the principal
 * (`INTERNAL_CALL_TIMEOUT_MS` in `../oauth/resolve.ts`), which together have to end before the
 * website's proxy gives up on this server (`UPSTREAM_CONNECT_TIMEOUT_MS` in
 * `packages/temper-ui/src/lib/server/proxy.ts`), or the person is shown the proxy's error instead.
 */
const UPSTREAM_TIMEOUT_MS = 4_000;
/** How long a discovery document is reused before it is fetched again. */
const DISCOVERY_TTL_MS = 10 * 60 * 1000;
/** Clock skew tolerated on an id_token's `exp`, `iat`, `nbf` and `auth_time`, in both directions. */
const CLOCK_TOLERANCE_SECONDS = 60;
/**
 * The oldest an id_token's `iat` may be: the pending flow's lifetime, since a token issued before
 * its flow was created cannot answer that flow's nonce. An `iat` in the future is refused too. Both
 * bounds allow `CLOCK_TOLERANCE_SECONDS` of skew.
 */
const MAX_ID_TOKEN_AGE_SECONDS = PENDING_FLOW_TTL_SECONDS;
/**
 * The id_token signature algorithms accepted: asymmetric only. A symmetric (HS*) token would be
 * keyed by the client secret, which this side also holds, and `none` signs nothing.
 */
export const ACCEPTED_ID_TOKEN_ALGS = [
  "RS256",
  "RS384",
  "RS512",
  "PS256",
  "PS384",
  "PS512",
  "ES256",
  "ES384",
  "ES512",
  "EdDSA",
  "Ed25519",
];
/** The scopes requested upstream. No API audience is requested: only the id_token is used. */
export const UPSTREAM_SCOPE = "openid email profile";

/** The discovery fields sign-in uses. */
export interface OidcDiscovery {
  issuer: string;
  authorization_endpoint: string;
  token_endpoint: string;
  jwks_uri: string;
  token_endpoint_auth_methods_supported?: string[];
  /**
   * Where sign-out sends the browser to end the person's session at the provider (OpenID Connect
   * RP-Initiated Logout). Absent when the provider names none, or names one that is not https.
   */
  end_session_endpoint?: string;
}

/**
 * The provider could not do its part: it did not answer, answered with a failure of its own, or
 * refused this server rather than the person. Any other error says its answer was not accepted.
 */
export class UpstreamUnavailable extends Error {}

/** Runs `call`, reporting whatever it throws as `UpstreamUnavailable` with the same message. */
async function orUnavailable<T>(call: () => Promise<T>): Promise<T> {
  try {
    return await call();
  } catch (err) {
    throw new UpstreamUnavailable(err instanceof Error ? err.message : String(err));
  }
}

/** The token endpoint errors (RFC 6749 §5.2) that refuse this server, not the code it presented. */
const SERVER_REFUSALS = new Set<unknown>([
  "invalid_client",
  "unauthorized_client",
  "unsupported_grant_type",
]);

/**
 * Whether a token endpoint's error answer is about the provider or this server's registration with
 * it, and not about the code presented.
 */
async function isProviderFailure(res: Response): Promise<boolean> {
  if (res.status >= 500 || [401, 408, 429].includes(res.status)) {
    return true;
  }
  const body = (await res.json().catch(() => null)) as { error?: unknown } | null;
  return SERVER_REFUSALS.has(body?.error);
}

/** Whether `jwtVerify` failed to get the provider's keys, rather than refusing the token. */
function isKeyFetchFailure(err: unknown): boolean {
  return (
    !(err instanceof errors.JOSEError) ||
    err instanceof errors.JWKSTimeout ||
    err instanceof errors.JWKSInvalid ||
    // The generic error `createRemoteJWKSet` throws for a JWKS answer that is not a 200 with JSON.
    err.code === errors.JOSEError.code
  );
}

/**
 * A response body parsed as a JSON object. A body that is not one is refused with a fixed message:
 * a parser's own message quotes the body, and a token response's body holds credentials.
 */
async function readJsonObject(res: Response, what: string): Promise<Record<string, unknown>> {
  let parsed: unknown;
  try {
    parsed = await res.json();
  } catch {
    throw new UpstreamUnavailable(`${what} answered a body that is not JSON`);
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    throw new UpstreamUnavailable(`${what} answered a body that is not a JSON object`);
  }
  return parsed as Record<string, unknown>;
}

const discoveryCache = new Map<string, { doc: OidcDiscovery; fetchedAt: number }>();
const jwksCache = new Map<string, ReturnType<typeof createRemoteJWKSet>>();

/** Clears the per-instance discovery and JWKS caches. Tests use it; nothing else needs to. */
export function clearUpstreamCaches(): void {
  discoveryCache.clear();
  jwksCache.clear();
}

/**
 * An optional endpoint: its https URL, or `undefined` when it is absent or unusable. Sign-in does
 * not use it, so a bad value never refuses a sign-in; it only leaves that feature out.
 */
function optionalHttpsUrl(doc: Record<string, unknown>, field: string): string | undefined {
  try {
    return doc[field] === undefined ? undefined : requireHttpsUrl(doc, field);
  } catch {
    return undefined;
  }
}

function requireHttpsUrl(doc: Record<string, unknown>, field: string): string {
  const value = doc[field];
  if (typeof value !== "string") {
    throw new Error(`OIDC discovery: ${field} is missing`);
  }
  let url: URL;
  try {
    url = new URL(value);
  } catch {
    throw new Error(`OIDC discovery: ${field} is not a URL`);
  }
  if (url.protocol !== "https:") {
    throw new Error(`OIDC discovery: ${field} is not https`);
  }
  return value;
}

/**
 * The provider's discovery document, fetched from `<issuer>/.well-known/openid-configuration`. The
 * document's `issuer` must equal the connector's issuer byte for byte (OpenID Connect Discovery
 * §4.3), and every endpoint it names must be https. Throws only `UpstreamUnavailable`.
 */
export async function discover(issuer: string): Promise<OidcDiscovery> {
  const cached = discoveryCache.get(issuer);
  if (cached && Date.now() - cached.fetchedAt < DISCOVERY_TTL_MS) {
    return cached.doc;
  }
  const doc = await orUnavailable(() =>
    traceCall(
      "oidc discovery",
      (notes) => fetchDiscovery(issuer, notes),
      () => "unavailable",
    ),
  );
  discoveryCache.set(issuer, { doc, fetchedAt: Date.now() });
  return doc;
}

async function fetchDiscovery(issuer: string, notes: CallNotes): Promise<OidcDiscovery> {
  const url = `${issuer.replace(/\/+$/, "")}/.well-known/openid-configuration`;
  const res = await fetch(url, {
    headers: { accept: "application/json" },
    redirect: "error",
    signal: AbortSignal.timeout(UPSTREAM_TIMEOUT_MS),
  });
  notes.status(res.status);
  if (!res.ok) {
    throw new Error(`OIDC discovery answered ${res.status}`);
  }
  const raw = await readJsonObject(res, "OIDC discovery");
  if (raw.issuer !== issuer) {
    throw new Error("OIDC discovery: the document's issuer differs from the connector's issuer");
  }
  const methods = raw.token_endpoint_auth_methods_supported;
  return {
    issuer,
    authorization_endpoint: requireHttpsUrl(raw, "authorization_endpoint"),
    token_endpoint: requireHttpsUrl(raw, "token_endpoint"),
    jwks_uri: requireHttpsUrl(raw, "jwks_uri"),
    token_endpoint_auth_methods_supported: Array.isArray(methods)
      ? methods.filter((m): m is string => typeof m === "string")
      : undefined,
    end_session_endpoint: optionalHttpsUrl(raw, "end_session_endpoint"),
  };
}

/** jose's own fetch of the provider's keys, with a span. */
function fetchKeys(...[url, options]: Parameters<FetchImplementation>): Promise<Response> {
  return traceCall(
    "oidc keys",
    async (notes) => {
      const res = await fetch(url, options);
      notes.status(res.status);
      if (res.status !== 200) {
        notes.failed("unavailable");
      }
      return res;
    },
    () => "unavailable",
  );
}

function jwksFor(jwksUri: string): ReturnType<typeof createRemoteJWKSet> {
  let jwks = jwksCache.get(jwksUri);
  if (!jwks) {
    jwks = createRemoteJWKSet(new URL(jwksUri), {
      timeoutDuration: UPSTREAM_TIMEOUT_MS,
      [customFetch]: fetchKeys,
    });
    jwksCache.set(jwksUri, jwks);
  }
  return jwks;
}

/** What the authorization redirect carries for one flow. */
export interface AuthorizationRequest {
  redirectUri: string;
  state: string;
  nonce: string;
  codeChallenge: string;
  /**
   * `login` asks the provider for a fresh sign-in rather than its open session. It is sent with
   * `max_age=0`, which obliges the provider to state `auth_time` (OpenID Connect Core §3.1.2.1), so
   * that `requireFreshSignIn` can check it.
   */
  prompt?: "login";
}

/** The upstream authorization URL: authorization code with PKCE S256 and a nonce. */
export function buildAuthorizationUrl(
  discovery: OidcDiscovery,
  connector: OidcConnector,
  req: AuthorizationRequest,
): string {
  const url = new URL(discovery.authorization_endpoint);
  url.searchParams.set("response_type", "code");
  url.searchParams.set("client_id", connector.client_id);
  url.searchParams.set("redirect_uri", req.redirectUri);
  url.searchParams.set("scope", UPSTREAM_SCOPE);
  url.searchParams.set("state", req.state);
  url.searchParams.set("nonce", req.nonce);
  url.searchParams.set("code_challenge", req.codeChallenge);
  url.searchParams.set("code_challenge_method", "S256");
  if (req.prompt) {
    url.searchParams.set("prompt", req.prompt);
    url.searchParams.set("max_age", "0");
  }
  return url.toString();
}

/** What the code exchange presents for one flow. */
export interface CodeExchange {
  code: string;
  codeVerifier: string;
  redirectUri: string;
  clientSecret: string;
}

/**
 * Redeems the upstream authorization code at the discovered token endpoint and answers the
 * id_token. The client authenticates with `client_secret_post` when the provider lists it, and
 * otherwise with `client_secret_basic`, the method a provider that lists none supports by default
 * (OpenID Connect Discovery §3). Throws `UpstreamUnavailable` when the provider could not answer, and
 * another error when it refused the code.
 */
export function exchangeCode(
  discovery: OidcDiscovery,
  connector: OidcConnector,
  exchange: CodeExchange,
): Promise<string> {
  return traceCall(
    "oidc code exchange",
    (notes) => postCode(discovery, connector, exchange, notes),
    (err) => (err instanceof UpstreamUnavailable ? "unavailable" : "rejected"),
  );
}

async function postCode(
  discovery: OidcDiscovery,
  connector: OidcConnector,
  exchange: CodeExchange,
  notes: CallNotes,
): Promise<string> {
  const body = new URLSearchParams({
    grant_type: "authorization_code",
    code: exchange.code,
    redirect_uri: exchange.redirectUri,
    code_verifier: exchange.codeVerifier,
  });
  const headers: Record<string, string> = {
    "content-type": "application/x-www-form-urlencoded",
    accept: "application/json",
  };
  const methods = discovery.token_endpoint_auth_methods_supported;
  if (methods?.includes("client_secret_post")) {
    body.set("client_id", connector.client_id);
    body.set("client_secret", exchange.clientSecret);
  } else if (!methods || methods.includes("client_secret_basic")) {
    const user = encodeURIComponent(connector.client_id);
    const pass = encodeURIComponent(exchange.clientSecret);
    headers.authorization = `Basic ${Buffer.from(`${user}:${pass}`).toString("base64")}`;
  } else {
    throw new UpstreamUnavailable(
      "OIDC token endpoint supports neither client_secret_post nor client_secret_basic",
    );
  }
  // Never followed: a redirected POST would carry the code, the verifier and the secret elsewhere.
  const res = await orUnavailable(() =>
    fetch(discovery.token_endpoint, {
      method: "POST",
      headers,
      body: body.toString(),
      redirect: "error",
      signal: AbortSignal.timeout(UPSTREAM_TIMEOUT_MS),
    }),
  );
  notes.status(res.status);
  if (!res.ok) {
    const answered = `OIDC token endpoint answered ${res.status}`;
    throw (await isProviderFailure(res)) ? new UpstreamUnavailable(answered) : new Error(answered);
  }
  const json = await readJsonObject(res, "OIDC token endpoint");
  if (typeof json.id_token !== "string" || json.id_token === "") {
    throw new Error("OIDC token response carries no id_token");
  }
  return json.id_token;
}

/**
 * Verifies an id_token (OpenID Connect Core §3.1.3.7): an accepted asymmetric signature by a key in
 * the discovered JWKS, `iss` equal to the connector's issuer, `aud` containing its client id, an
 * unexpired `exp`, an `iat` neither in the future nor older than a pending flow, any `nbf` passed,
 * and a `nonce` equal to the one this flow sent. A token addressed to
 * several audiences must name this client as its `azp`, and any `azp` present must be this client.
 * Throws `UpstreamUnavailable` when the provider's keys could not be had.
 */
export async function verifyIdToken(
  idToken: string,
  discovery: OidcDiscovery,
  connector: OidcConnector,
  expectedNonce: string,
): Promise<JWTPayload> {
  const { payload } = await jwtVerify(idToken, jwksFor(discovery.jwks_uri), {
    issuer: connector.issuer,
    audience: connector.client_id,
    algorithms: ACCEPTED_ID_TOKEN_ALGS,
    requiredClaims: ["sub", "exp", "iat", "nonce"],
    clockTolerance: CLOCK_TOLERANCE_SECONDS,
    maxTokenAge: MAX_ID_TOKEN_AGE_SECONDS,
  }).catch((err: unknown) => {
    if (isKeyFetchFailure(err)) {
      throw new UpstreamUnavailable(err instanceof Error ? err.message : String(err));
    }
    throw err;
  });
  if (payload.nonce !== expectedNonce) {
    throw new Error("id_token nonce differs from the flow's nonce");
  }
  const multipleAudiences = Array.isArray(payload.aud) && payload.aud.length > 1;
  if ((multipleAudiences || payload.azp !== undefined) && payload.azp !== connector.client_id) {
    throw new Error("id_token azp is not this client");
  }
  return payload;
}

/**
 * Refuses a verified id_token unless its `auth_time` shows the person signed in at the provider
 * after `startedAt` (Unix seconds), when this server sent the browser there. The authorization
 * request passes through that browser, so what it asked for proves nothing on its own. An absent
 * `auth_time` is refused.
 *
 * `auth_time` is the provider's word about its own sign-in. A provider that itself federates to
 * another one may state the time of that exchange, whether or not the person was prompted there.
 */
export function requireFreshSignIn(payload: JWTPayload, startedAt: number): void {
  const authTime = payload.auth_time;
  if (typeof authTime !== "number") {
    throw new Error("id_token carries no auth_time, and this client requires a fresh sign-in");
  }
  if (authTime < startedAt - CLOCK_TOLERANCE_SECONDS) {
    throw new Error("id_token auth_time is earlier than this sign-in");
  }
  if (authTime > Math.floor(Date.now() / 1000) + CLOCK_TOLERANCE_SECONDS) {
    throw new Error("id_token auth_time is in the future");
  }
}

/**
 * Whether a verified id_token's email counts as verified: only when the upstream asserts
 * `email_verified: true` (the boolean; an absent or any other value is false) AND the `sub` starts
 * with one of the connector's `verified_email_sub_prefixes`. A provider can assert
 * `email_verified` for an address its own sign-up never proved, so the claim is believed only for
 * the subject families whose provider proves it.
 */
export function believedEmailVerified(payload: JWTPayload, connector: OidcConnector): boolean {
  const sub = payload.sub;
  return (
    payload.email_verified === true &&
    typeof sub === "string" &&
    connector.verified_email_sub_prefixes.some((prefix) => prefix !== "" && sub.startsWith(prefix))
  );
}

/**
 * The claims a verified id_token signs a person in with. `sub` passes through unchanged, so a
 * subject resolves to the same principal it always has. An email is required, and it counts as
 * verified only as `believedEmailVerified` says.
 */
export function mapIdTokenToClaims(payload: JWTPayload, connector: OidcConnector): MintedClaims {
  const sub = payload.sub;
  if (typeof sub !== "string" || sub === "") {
    throw new Error("id_token carries no sub");
  }
  const email = payload.email;
  if (typeof email !== "string" || email === "") {
    throw new Error("id_token carries no email");
  }
  return { sub, email, email_verified: believedEmailVerified(payload, connector) };
}
