// The cookie that ties an upstream sign-in to the browser it was started in. `/oauth/oidc/login`
// sets one per flow and `/oauth/oidc/callback` accepts the flow's answer only beside it.
//
// The value is `<started_at>.<mac>`: the second the browser was sent upstream, and an HMAC of it and
// the relay state keyed by the flow's own PKCE verifier. No browser is ever given the verifier (only
// its challenge passes through one, and only the provider's token endpoint is sent the verifier), so
// holding a callback URL is not enough to make the cookie, and the start time it carries can be
// trusted as this server's own. A second visit to the login
// replaces the verifier, so only the newest visit's cookie matches.
import { createHash, createHmac, timingSafeEqual } from "node:crypto";
import { isLoopback } from "../oauth/clients.js";
import { requireEnv } from "../oauth/env.js";
import { PENDING_FLOW_TTL_SECONDS } from "../oauth/flow.js";

/**
 * What every cookie name here starts with, after any `__Host-`. The website's reverse proxy forwards
 * cookies of this name, and no others, to the callback (`packages/temper-ui/src/lib/server/proxy.ts`).
 */
const COOKIE_BASE = "temper_oidc_";

/**
 * Whether the cookie is `Secure` with a `__Host-` name: always, except when this authorization
 * server's issuer is an `http` loopback address, where a browser may refuse to store one.
 */
function isSecureOrigin(): boolean {
  return !isLoopback(new URL(requireEnv("AS_ISSUER").trim()));
}

/** One cookie per flow, so sign-ins in two tabs do not overwrite each other. */
function cookieName(relayState: string): string {
  const flow = createHash("sha256").update(relayState).digest("base64url").slice(0, 22);
  return `${isSecureOrigin() ? "__Host-" : ""}${COOKIE_BASE}${flow}`;
}

/** `Lax`, not `Strict`: the callback is a cross-site top-level GET. */
function setCookie(relayState: string, value: string, maxAge: number): string {
  const secure = isSecureOrigin() ? "; Secure" : "";
  return `${cookieName(relayState)}=${value}; Path=/; Max-Age=${maxAge}; HttpOnly; SameSite=Lax${secure}`;
}

function mac(relayState: string, codeVerifier: string, startedAt: string): string {
  return createHmac("sha256", codeVerifier)
    .update(`temper-oidc-browser\n${relayState}\n${startedAt}`)
    .digest("base64url");
}

/** The `Set-Cookie` value that ties the flow to the browser being sent upstream now. */
export function bindBrowser(relayState: string, codeVerifier: string): string {
  const startedAt = String(Math.floor(Date.now() / 1000));
  const value = `${startedAt}.${mac(relayState, codeVerifier, startedAt)}`;
  return setCookie(relayState, value, PENDING_FLOW_TTL_SECONDS);
}

/** The `Set-Cookie` value that removes the flow's cookie. */
export function unbindBrowser(relayState: string): string {
  return setCookie(relayState, "", 0);
}

/**
 * When (Unix seconds) this browser was sent upstream for the flow, or `null` when the request
 * carries no cookie for it or one this server did not set for the flow's current verifier.
 */
export function browserStartedAt(
  req: Request,
  relayState: string,
  codeVerifier: string,
): number | null {
  const prefix = `${cookieName(relayState)}=`;
  const value = (req.headers.get("cookie") ?? "")
    .split(";")
    .map((pair) => pair.trim())
    .find((pair) => pair.startsWith(prefix))
    ?.slice(prefix.length);
  const [startedAt, presented] = value?.split(".") ?? [];
  if (!startedAt || !presented) {
    return null;
  }
  const given = Buffer.from(presented);
  const expected = Buffer.from(mac(relayState, codeVerifier, startedAt));
  return given.length === expected.length && timingSafeEqual(given, expected)
    ? Number(startedAt)
    : null;
}
