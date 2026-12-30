/**
 * Auth0 loopback redirect-uri proxy.
 *
 * Auth0's RFC 8252 loopback port-wildcard matching (Native app → `http://localhost`
 * matches any port) does not work on all tenants — even with OIDC Conformant enabled.
 * Without it, MCP clients like opencode that use `http://127.0.0.1:<port>/callback` as
 * their redirect_uri get a 403 "Callback URL mismatch" from Auth0's `/authorize`.
 *
 * This module solves it by proxying the authorize and token endpoints through
 * temperkb.io. The flow:
 *
 * 1. MCP client → `GET /oauth/authorize` (our proxy)
 *    - `redirect_uri=http://127.0.0.1:<port>/callback`
 *    - We stash the original `redirect_uri` + `state` in an AES-256-GCM encrypted
 *      token, then redirect to Auth0's `/authorize` with `redirect_uri` rewritten
 *      to our relay (`https://<base>/api/auth/mcp-callback`) and `state` set to
 *      the encrypted token.
 *
 * 2. Auth0 → `GET /api/auth/mcp-callback` (our relay)
 *    - Auth0 redirects here with `?code=...&state=<encrypted_token>`.
 *    - We decrypt the token, extract the original `redirect_uri` + `state`,
 *      and redirect the browser to `http://127.0.0.1:<port>/callback?code=...&state=...`.
 *
 * 3. MCP client → `POST /oauth/token` (our proxy)
 *    - The client exchanges the code using `redirect_uri=http://127.0.0.1:<port>/callback`
 *      (what it originally sent). We rewrite it to the relay URL before forwarding
 *      to Auth0, so Auth0 sees the `redirect_uri` it expects.
 *
 * PKCE passes through untouched — the client's `code_challenge` goes to Auth0 in
 * step 1, and the client's `code_verifier` goes to Auth0 in step 3. We never see
 * or touch either.
 *
 * The stashed state is encrypted (not just signed) with AES-256-GCM, so the
 * redirect_uri and client state are not visible to the browser or any
 * intermediary. The encryption key is derived by scrypt (memory-hard KDF) from
 * `MCP_PROXY_SECRET` and nothing else, so the confidentiality of a stashed
 * redirect_uri rests on a value only the operator holds. A deployment without
 * that secret serves no request that needs the key — the loopback branch of
 * `proxyAuthorize` and the relay. The non-loopback pass-through and `proxyToken`
 * stash nothing, need no key, and stay served.
 *
 * This proxy serves instances fronted by an external IdP (Auth0, Okta); instances
 * running the Temper AS use `endpoints.ts` directly. All three entry points read
 * that mode through one name, `isTemperAsMode` in `env.js`, so they cannot drift
 * from each other: `api/oauth/authorize.ts` and `api/oauth/token.ts` dispatch to
 * the AS, and the relay below — which has no AS counterpart to dispatch to —
 * reports itself absent.
 */

import { createCipheriv, createDecipheriv, randomBytes, scryptSync } from "node:crypto";
import {
  type FailureCode,
  failedWith,
  noteClient,
  noteGrantType,
  traceCall,
  wireError,
} from "../tracing.js";
import { isTemperAsMode, optionalEnv, requireEnv } from "./env.js";
import { isProviderFailure } from "./provider-errors.js";

/** The relay URL that Auth0 redirects to after login. */
const RELAY_PATH = "/api/auth/mcp-callback";

/** How long a stashed state token is valid (10 minutes, matching PENDING_FLOW_TTL_SECONDS). */
const STATE_TTL_MS = 10 * 60 * 1000;

/**
 * Ceiling on the token call to Auth0, from sending it to reading the last of its answer. It is the only
 * call of its request, and Auth0 may have spent the code or rotated the refresh token by the time it
 * is abandoned, so it is given longer than the 10 s the website waits on a provider. It ends before
 * the website's proxy gives up on this server (`UPSTREAM_CONNECT_TIMEOUT_MS`, 20 s, in
 * `packages/temper-ui/src/lib/server/proxy.ts`), so that the caller gets this server's answer.
 */
export const TOKEN_CALL_LIMIT_MS = 15_000;

/** AES-256-GCM key length in bytes. */
const KEY_LEN = 32;

/** AES-GCM IV length (96 bits, per NIST SP 800-38D). */
const IV_LEN = 12;

/** scrypt salt — static, not secret. Its purpose is domain separation. */
const SCRYPT_SALT = "temper-mcp-proxy-v1";

/**
 * Minimum accepted length of `MCP_PROXY_SECRET`, in characters.
 *
 * This is a truncation guard, not an entropy measure: it counts characters, and
 * scrypt stretches whatever it is handed, so no threshold here can make a weak
 * secret strong. What it catches is a value that was cut short in transit — a
 * clipped paste, a shell-quoted fragment — which is the failure an operator hits
 * and cannot see. Generating the value the way both playbooks say
 * (`openssl rand -base64 48`, 64 characters) clears it with room to spare.
 */
const MIN_PROXY_SECRET_LEN = 32;

/**
 * The derived key, held for the life of the process so the KDF cost is paid once
 * at cold start rather than per request. Only a success is cached: a deployment
 * with no secret re-reads one environment variable per request and pays nothing.
 */
let cachedKey: Buffer | undefined;

/**
 * The AES-256 key for the proxy's state tokens, derived from `MCP_PROXY_SECRET`
 * by scrypt — or `undefined` when that secret is absent or shorter than
 * `MIN_PROXY_SECRET_LEN`, which are the only two configurations that yield
 * `undefined`.
 *
 * scrypt is intentionally computationally expensive, satisfying the password-hash
 * effort requirement that CodeQL checks for.
 *
 * The key has exactly one input and no substitute for it, which is why this
 * returns an option rather than a key. Reporting the absence is the caller's
 * job, because only the caller knows the right shape for it: a handler turns it
 * into a 503 naming the variable, which is the one form of the answer an
 * operator can act on. Throwing here would surface as an unattributed platform
 * 500 from `proxyAuthorize`, and `handleMcpCallback` would report a
 * configuration fault as a 400 blaming the client's state token.
 */
export function stateKey(): Buffer | undefined {
  if (cachedKey) return cachedKey;

  const secret = optionalEnv("MCP_PROXY_SECRET");
  if (!secret || secret.length < MIN_PROXY_SECRET_LEN) return undefined;

  cachedKey = scryptSync(secret, SCRYPT_SALT, KEY_LEN);
  return cachedKey;
}

/** The stashed data we carry through Auth0's `state` parameter. */
interface StashedState {
  /** Original redirect_uri from the MCP client (e.g. `http://127.0.0.1:19876/mcp/oauth/callback`). */
  r: string;
  /** Original state from the MCP client (CSRF token). */
  s: string;
  /** Expiry (epoch ms). */
  e: number;
}

function b64url(input: Buffer): string {
  return input.toString("base64url");
}

function fromB64url(input: string): Buffer {
  return Buffer.from(input, "base64url");
}

/**
 * Encrypts `{r, s, e}` into an AES-256-GCM sealed token:
 * `base64url(iv).base64url(ciphertext).base64url(authTag)`.
 *
 * Both confidentiality and integrity are provided by GCM — no separate HMAC needed.
 */
export function encodeStashedState(key: Buffer, redirectUri: string, oauthState: string): string {
  const payload: StashedState = {
    r: redirectUri,
    s: oauthState,
    e: Date.now() + STATE_TTL_MS,
  };

  const iv = randomBytes(IV_LEN);
  const cipher = createCipheriv("aes-256-gcm", key, iv);
  const plaintext = Buffer.from(JSON.stringify(payload), "utf8");
  const ciphertext = Buffer.concat([cipher.update(plaintext), cipher.final()]);
  const authTag = cipher.getAuthTag();

  return `${b64url(iv)}.${b64url(ciphertext)}.${b64url(authTag)}`;
}

/** Decrypts and validates the token, returning the stashed state. Throws on failure. */
function decodeStashedState(key: Buffer, token: string): StashedState {
  const parts = token.split(".");
  if (parts.length !== 3) throw new Error("malformed state token");

  const iv = fromB64url(parts[0]);
  const ciphertext = fromB64url(parts[1]);
  const authTag = fromB64url(parts[2]);

  if (iv.length !== IV_LEN) throw new Error("malformed state token");

  const decipher = createDecipheriv("aes-256-gcm", key, iv);
  decipher.setAuthTag(authTag);

  let plaintext: Buffer;
  try {
    plaintext = Buffer.concat([decipher.update(ciphertext), decipher.final()]);
  } catch {
    throw new Error("invalid or tampered state token");
  }

  const payload = JSON.parse(plaintext.toString("utf8")) as StashedState;
  if (Date.now() > payload.e) throw new Error("expired state token");
  return payload;
}

function redirect(location: string): Response {
  return new Response(null, { status: 302, headers: { location } });
}

function badRequest(reason: string): Response {
  return new Response(reason, { status: 400 });
}

/**
 * The refusal a request meets when this instance has no `MCP_PROXY_SECRET` to
 * derive its state-token key from. 503 rather than 500: the request is
 * well-formed and the fault is the instance's, so the status says so and the
 * body names the one variable that resolves it. Following the AS config errors,
 * it prescribes the relation and prints no value.
 */
function proxySecretUnavailable(): Response {
  return failedWith(
    "misconfigured",
    new Response(
      `MCP_PROXY_SECRET is unset or shorter than ${MIN_PROXY_SECRET_LEN} characters. ` +
        "The Auth0 loopback proxy derives its state-token key from that secret alone, " +
        "and serves no request that needs the key without it.",
      { status: 503, headers: { "cache-control": "no-store" } },
    ),
  );
}

function isValidUrl(value: string): boolean {
  try {
    new URL(value);
    return true;
  } catch {
    return false;
  }
}

/** True if a redirect_uri is a loopback address that needs proxying. */
function isLoopbackRedirect(uri: string): boolean {
  try {
    const u = new URL(uri);
    return (
      u.protocol === "http:" &&
      (u.hostname === "localhost" || u.hostname === "127.0.0.1" || u.hostname === "[::1]")
    );
  } catch {
    return false;
  }
}

/**
 * The event every authorize census line carries. An authorize line records what a caller
 * asked for, not what happened: `/oauth/authorize` is unauthenticated, so anyone can write a
 * line pairing any client_id with any redirect_uri. These lines are unverified claims.
 */
export const REDIRECT_CENSUS_EVENT = "oauth.authorize.redirect_census";

/**
 * The event every token census line carries. `proxyToken` emits one only when Auth0 answers an
 * `authorization_code` exchange with 200, which takes a real login. Its `redirect_checked`
 * says whether Auth0 also compared the logged redirect_uri with the one the login used: true
 * when the proxy forwarded the client's single redirect_uri unchanged, false for a loopback one
 * the proxy replaced with the relay, for an exchange with no redirect_uri, and for a request
 * that repeats `grant_type`, `client_id`, `redirect_uri` or `code`. Only token lines with
 * `redirect_checked: true` may seed a redirect_uri allowlist; every other census line is a
 * candidate to read.
 */
export const REDIRECT_CENSUS_TOKEN_EVENT = "oauth.token.redirect_census";

/**
 * The end of the redirect census window, exclusive: the first instant of 2027-02-01 UTC.
 *
 * The census records which redirect_uri families clients use on Auth0-fronted instances, so
 * the Temper AS can allowlist each one before it serves them. It is an observation with a
 * fixed span, not standing telemetry: from this instant on neither line is emitted, so a
 * build nobody revisits stops logging by itself.
 */
export const REDIRECT_CENSUS_WINDOW_END_MS = Date.UTC(2027, 1, 1);

/** The most characters of `client_id` a census line carries. */
export const CENSUS_CLIENT_ID_CAP = 128;

/** The most characters of a redirect_uri's path a census line carries. */
export const CENSUS_PATH_CAP = 256;

/** The most characters of a redirect_uri's logged host a census line carries. */
export const CENSUS_HOST_CAP = 256;

/** The most characters of a redirect_uri's scheme a census line carries. */
export const CENSUS_SCHEME_CAP = 32;

/**
 * What a census line says about one redirect_uri.
 *
 * - `unparseable`: absent, or not a URL.
 * - `opaque`: a URL with no host whose path does not start with `/` (`mailto:`, `data:`,
 *   `urn:`), which keeps its scheme and drops the rest.
 * - `loopback: true`: a loopback redirect_uri the proxy relays; the host form, never the port.
 * - `loopback: false`: the scheme, the host (a port only when it is not the scheme's default
 *   and the host is not a loopback name; null for a private-use URI such as
 *   `com.example.app:/oauth2redirect`, which has none), and the path (empty for a host-only
 *   URI such as `com.example.app://cb`).
 */
export type RedirectCensusShape =
  | { unparseable: true }
  | { opaque: true; scheme: string }
  | { loopback: true; host: string; path: string }
  | { loopback: false; host: string | null; scheme: string; path: string };

/**
 * The fields both census lines share: the redirect_uri's shape and the requested client_id.
 *
 * The code drops every value it can: the query, the fragment, userinfo, the loopback port and
 * every other request parameter. `client_id`, `scheme`, `host` and `path` are what the caller
 * sent, capped at `CENSUS_CLIENT_ID_CAP`, `CENSUS_SCHEME_CAP`, `CENSUS_HOST_CAP` and
 * `CENSUS_PATH_CAP` characters with `truncated: true` when any is cut. They are caller-chosen
 * text, not identifiers this code vouches for: a client that puts a secret in its redirect
 * path or a custom scheme's host has that secret logged, up to the cap.
 */
export type RedirectCensusFields = RedirectCensusShape & {
  client_id: string | null;
  truncated?: true;
};

/** Why the proxy refused an authorize request. */
export type AuthorizeRefusal =
  | "invalid_redirect_uri"
  | "missing_state"
  | "proxy_secret_unavailable";

/** What the proxy did with an authorize request: sent it on to Auth0, or refused it. */
export type AuthorizeOutcome =
  | { outcome: "redirected" }
  | { outcome: "refused"; refusal: AuthorizeRefusal };

/** One authorize census line. */
export type AuthorizeCensusRecord = { event: typeof REDIRECT_CENSUS_EVENT } & RedirectCensusFields &
  AuthorizeOutcome;

/** One token census line. */
export type TokenCensusRecord = {
  event: typeof REDIRECT_CENSUS_TOKEN_EVENT;
  redirect_checked: boolean;
} & RedirectCensusFields;

/**
 * True for the hostnames that name this machine, whatever the scheme around them: `localhost`
 * and its subdomains (with or without a trailing dot), 127.0.0.0/8, `[::1]`, and 127.0.0.0/8
 * mapped into IPv6 (`[::ffff:127.0.0.1]` normalises to `[::ffff:7f00:1]`).
 */
function isLoopbackHostname(hostname: string): boolean {
  return (
    /^(?:[^.]+\.)*localhost\.?$/.test(hostname) ||
    /^127\.\d+\.\d+\.\d+$/.test(hostname) ||
    hostname === "[::1]" ||
    /^\[::ffff:7f[0-9a-f]{2}:[0-9a-f]{1,4}\]$/.test(hostname)
  );
}

/**
 * True for a URL with no host whose path does not start with `/`: what follows the scheme is
 * opaque data (`mailto:alice@example.com`), not a host and path. A private-use redirect_uri
 * with a path (`com.example.app:/oauth2redirect`) or a host (`com.example.app://cb`) is not
 * opaque.
 */
function isOpaqueUrl(u: URL): boolean {
  return u.host === "" && !u.pathname.startsWith("/");
}

/** `value` cut to `limit` characters, and whether it was cut. */
function capped(value: string, limit: number): [string, boolean] {
  return value.length > limit ? [value.slice(0, limit), true] : [value, false];
}

/** The census fields for a requested client_id and redirect_uri. Pure: no clock, no I/O. */
export function redirectCensusFields(
  clientId: string | null,
  redirectUri: string | null,
): RedirectCensusFields {
  const [client_id, clientIdCut] =
    clientId === null ? [null, false] : capped(clientId, CENSUS_CLIENT_ID_CAP);
  const shape = redirectCensusShape(redirectUri);
  let cut = clientIdCut;
  if ("path" in shape) {
    const [path, pathCut] = capped(shape.path, CENSUS_PATH_CAP);
    shape.path = path;
    cut ||= pathCut;
  }
  if ("host" in shape && shape.host !== null) {
    const [host, hostCut] = capped(shape.host, CENSUS_HOST_CAP);
    shape.host = host;
    cut ||= hostCut;
  }
  if ("scheme" in shape) {
    const [scheme, schemeCut] = capped(shape.scheme, CENSUS_SCHEME_CAP);
    shape.scheme = scheme;
    cut ||= schemeCut;
  }
  return { client_id, ...shape, ...(cut ? { truncated: true as const } : {}) };
}

function redirectCensusShape(raw: string | null): RedirectCensusShape {
  let u: URL | undefined;
  try {
    u = raw === null ? undefined : new URL(raw);
  } catch {
    u = undefined;
  }
  if (raw === null || u === undefined) return { unparseable: true };

  const scheme = u.protocol.replace(/:$/, "");
  if (isOpaqueUrl(u)) return { opaque: true, scheme };

  if (isLoopbackRedirect(raw)) return { loopback: true, host: u.hostname, path: u.pathname };

  // `u.host` carries a port only when it is not the scheme's default. A loopback name under
  // another scheme or spelling (`https://localhost:<port>`) still has an ephemeral port, so
  // it keeps the hostname alone.
  const hostPart = isLoopbackHostname(u.hostname) ? u.hostname : u.host;
  return {
    loopback: false,
    host: hostPart ? `${u.protocol}//${hostPart}` : null,
    scheme,
    path: u.pathname,
  };
}

/** True while the census window is open at `nowMs`. */
export function censusWindowOpen(nowMs: number): boolean {
  return nowMs < REDIRECT_CENSUS_WINDOW_END_MS;
}

/**
 * Emits one census line while the window is open. Building the record happens inside the
 * guard, and any failure is swallowed: the census observes a request and never changes its
 * answer.
 */
function emitCensus(nowMs: number, build: () => AuthorizeCensusRecord | TokenCensusRecord): void {
  try {
    if (!censusWindowOpen(nowMs)) return;
    console.info(JSON.stringify(build()));
  } catch {
    // The census is best-effort; the request proceeds whatever happens here.
  }
}

/** The proxy's answer to an authorize request, and the outcome its census line reports. */
interface AuthorizeDecision {
  response: Response;
  census: AuthorizeOutcome;
}

function refused(refusal: AuthorizeRefusal, response: Response): AuthorizeDecision {
  return { response, census: { outcome: "refused", refusal } };
}

function redirected(location: string): AuthorizeDecision {
  return { response: redirect(location), census: { outcome: "redirected" } };
}

/**
 * `GET /oauth/authorize` — Auth0 proxy entry point.
 *
 * If the client's `redirect_uri` is a loopback URL, rewrites it to the relay and
 * stashes the original in an encrypted `state` token. If it's already a non-loopback
 * URL (e.g. `https://claude.ai/api/mcp/auth_callback`), passes through to Auth0
 * unchanged — those work fine with Auth0's exact-match allowlist.
 *
 * Every request the proxy answers, redirected or refused, emits one authorize census line
 * while the census window is open (see `REDIRECT_CENSUS_WINDOW_END_MS`).
 */
export async function proxyAuthorize(req: Request): Promise<Response> {
  const url = new URL(req.url);
  const params = url.searchParams;
  const clientId = params.get("client_id");
  const redirectUri = params.get("redirect_uri");

  noteClient(req, clientId);
  const { response, census } = decideAuthorize(params);
  emitCensus(Date.now(), () => ({
    event: REDIRECT_CENSUS_EVENT,
    ...redirectCensusFields(clientId, redirectUri),
    ...census,
  }));
  return response;
}

function decideAuthorize(params: URLSearchParams): AuthorizeDecision {
  const redirectUri = params.get("redirect_uri");
  const state = params.get("state");

  if (!redirectUri || !isValidUrl(redirectUri))
    return refused(
      "invalid_redirect_uri",
      badRequest("redirect_uri is required and must be a valid URL"),
    );
  if (!state) return refused("missing_state", badRequest("state is required"));

  const auth0Domain = requireEnv("AUTH_ISSUER").replace(/\/+$/, "");
  const relayUri = `${requireEnv("MCP_BASE_URL")}${RELAY_PATH}`;

  if (isLoopbackRedirect(redirectUri)) {
    // Only this branch stashes anything, so only this branch needs the key. A
    // non-loopback redirect_uri below is forwarded to Auth0 untouched and stays
    // served, which keeps a missing secret from taking down browser clients that
    // never used the proxy's crypto.
    const key = stateKey();
    if (!key) return refused("proxy_secret_unavailable", proxySecretUnavailable());

    // Stash original redirect_uri + state, rewrite redirect_uri to our relay.
    const stashed = encodeStashedState(key, redirectUri, state);

    const auth0Params = new URLSearchParams(params);
    auth0Params.set("redirect_uri", relayUri);
    auth0Params.set("state", stashed);

    return redirected(`${auth0Domain}/authorize?${auth0Params.toString()}`);
  }

  // Non-loopback redirect (Claude Desktop's HTTPS callback, etc.) — pass through.
  return redirected(`${auth0Domain}/authorize?${params.toString()}`);
}

/**
 * `GET /api/auth/mcp-callback` — relay that Auth0 redirects to after login.
 *
 * Decrypts the state token, extracts the original redirect_uri + state,
 * and redirects the browser to the MCP client's local callback server with the
 * authorization code.
 */
export function handleMcpCallback(req: Request): Response {
  // The relay is part of the Auth0 proxy, and the proxy serves Auth0-fronted
  // instances. In AS mode `endpoints.ts` owns the authorization code flow end to
  // end and redirects no client here, so the endpoint is absent rather than
  // merely unused — the treatment `handleJwks` gives `/oauth/jwks` on an
  // instance fronted by an external IdP. Its two sibling entry points read the
  // same `isTemperAsMode` and dispatch to the AS; this one has no AS counterpart
  // to dispatch to, so absence is the whole of its answer.
  if (isTemperAsMode()) {
    return new Response("Not Found", { status: 404 });
  }

  const url = new URL(req.url);

  const error = url.searchParams.get("error");
  if (error) {
    const description = url.searchParams.get("error_description") ?? "unknown error";
    return failedWith(
      isProviderFailure(error) ? "unverified_provider_failure" : "provider_refused",
      new Response(`Authentication failed: ${error} — ${description}`, { status: 400 }),
    );
  }

  const code = url.searchParams.get("code");
  const stashed = url.searchParams.get("state");
  if (!code || !stashed) return badRequest("Missing code or state parameter");

  // Before the decode, not inside its catch: that catch reports a bad token as
  // the client's fault, and a missing secret is the instance's.
  const key = stateKey();
  if (!key) return proxySecretUnavailable();

  let original: StashedState;
  try {
    original = decodeStashedState(key, stashed);
  } catch {
    return failedWith("flow_expired", badRequest("Invalid or expired state token"));
  }

  // Defense-in-depth: even if the encryption key were compromised, the relay must
  // never redirect to a non-loopback URL. The authorize proxy only stashes
  // loopback redirect_uris, so a valid token should always carry one — but this
  // check ensures a forged or tampered token cannot turn the relay into an open
  // redirect.
  if (!isLoopbackRedirect(original.r)) {
    return badRequest("Invalid redirect_uri in state token");
  }

  const target = new URL(original.r);
  target.searchParams.set("code", code);
  target.searchParams.set("state", original.s);

  return redirect(target.toString());
}

const providerIsFailing = (status: number): boolean => status >= 500 || status === 429;

/** What a token request Auth0 answered with an error is called in the request's span. */
function tokenFailure(status: number, body: string): FailureCode {
  return providerIsFailing(status) ? "provider_failed" : (wireError(body) ?? "provider_refused");
}

/** The answer to a token request Auth0 did not answer. */
async function providerUnavailable(err: unknown): Promise<Response> {
  const { logger } = await import("../logger.js");
  logger.error(
    { err: err instanceof Error ? err.message : String(err) },
    "token proxy: the external provider did not answer",
  );
  return failedWith(
    "provider_failed",
    Response.json(
      { error: "temporarily_unavailable" },
      { status: 503, headers: { "cache-control": "no-store" } },
    ),
  );
}

/**
 * `POST /oauth/token` — Auth0 proxy token endpoint.
 *
 * For `authorization_code` grants, rewrites `redirect_uri` from the client's
 * loopback URL to the relay URL so Auth0 sees the `redirect_uri` it received
 * during `/authorize`. For `refresh_token` and `client_credentials` grants,
 * passes through to Auth0 unchanged (neither carries a `redirect_uri`).
 *
 * When Auth0 answers an `authorization_code` exchange with 200, emits one token census line
 * for the client's own redirect_uri while the census window is open (see
 * `REDIRECT_CENSUS_TOKEN_EVENT`). Its `client_id` is the form body's: the `Authorization`
 * header is not forwarded to Auth0, so a client_id carried there is never checked.
 *
 * When Auth0 does not answer, the client is told `temporarily_unavailable`, never `invalid_grant`:
 * nothing is known about its grant. The call is not made again here, since Auth0 may have honoured it.
 */
export async function proxyToken(req: Request): Promise<Response> {
  const auth0Domain = requireEnv("AUTH_ISSUER").replace(/\/+$/, "");
  const relayUri = `${requireEnv("MCP_BASE_URL")}${RELAY_PATH}`;

  const body = await req.text();
  const params = new URLSearchParams(body);
  const grantType = params.get("grant_type");
  // The client's own values, read before the loopback rewrite below replaces redirect_uri.
  const clientId = params.get("client_id");
  const clientRedirectUri = params.get("redirect_uri");
  noteGrantType(req, grantType);
  noteClient(req, clientId);
  // Auth0 compares a redirect_uri only when exactly one is sent and forwarded unchanged. When a
  // parameter the line reads or relies on is repeated, the logged first value may not be the
  // one Auth0 read.
  const repeated = ["grant_type", "client_id", "redirect_uri", "code"].some(
    (name) => params.getAll(name).length > 1,
  );
  let redirectChecked = !repeated && params.getAll("redirect_uri").length === 1;

  if (grantType === "authorization_code") {
    const redirectUri = params.get("redirect_uri");
    if (redirectUri && isLoopbackRedirect(redirectUri)) {
      params.set("redirect_uri", relayUri);
      redirectChecked = false;
    }
  }

  const answered = await traceCall(
    "token proxy",
    async (notes) => {
      const tokenResp = await fetch(`${auth0Domain}/oauth/token`, {
        method: "POST",
        headers: { "content-type": "application/x-www-form-urlencoded" },
        body: params.toString(),
        // Never followed: a redirected POST would carry the code or the refresh token elsewhere.
        redirect: "error",
        signal: AbortSignal.timeout(TOKEN_CALL_LIMIT_MS),
      });
      notes.status(tokenResp.status);
      if (!tokenResp.ok) {
        notes.failed(providerIsFailing(tokenResp.status) ? "unavailable" : "rejected");
      }
      return { tokenResp, respBody: await tokenResp.text() };
    },
    () => "unavailable",
  ).catch(providerUnavailable);
  if (answered instanceof Response) {
    return answered;
  }
  const { tokenResp, respBody } = answered;

  // A 200 to an authorization_code exchange took a real login. Auth0 compared the
  // redirect_uri only when the proxy forwarded it unchanged; a loopback one reached Auth0 as
  // the relay, so its logged path is the client's claim.
  if (grantType === "authorization_code" && tokenResp.status === 200) {
    emitCensus(Date.now(), () => ({
      event: REDIRECT_CENSUS_TOKEN_EVENT,
      redirect_checked: redirectChecked,
      ...redirectCensusFields(clientId, clientRedirectUri),
    }));
  }

  const response = new Response(respBody, {
    status: tokenResp.status,
    headers: {
      "content-type": tokenResp.headers.get("content-type") ?? "application/json",
      "cache-control": "no-store",
    },
  });
  return tokenResp.ok ? response : failedWith(tokenFailure(tokenResp.status, respBody), response);
}
