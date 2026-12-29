// `/oauth/oidc/login` and `/oauth/oidc/callback`: the upstream OpenID Connect round trip for a flow
// `/oauth/authorize` started while an OIDC connector is active. Thin HTTP glue over
// `./connector.ts`, `./flow.ts`, `./upstream.ts` and the shared flow store.
import { createHash } from "node:crypto";
import type { NeonClient } from "../db.js";
import { logger } from "../logger.js";
import { isLoopback } from "../oauth/clients.js";
import { issuerUrl, optionalEnv } from "../oauth/env.js";
import { bindCodeToFlow, CODE_TTL_SECONDS } from "../oauth/flow.js";
import { type MintedClaims, newOpaqueToken } from "../oauth/mint.js";
import {
  RESOLVE_CHANNEL,
  recordChannelFailure,
  recordChannelSuccess,
} from "../oauth/reconcile-health.js";
import { resolvePrincipal } from "../oauth/resolve.js";
import { bindBrowser, browserStartedAt, unbindBrowser } from "./browser-binding.js";
import { loadActiveConnector, type ServableConnector, servableConnector } from "./connector.js";
import { readUpstreamFlow, type StampedFlow, stampUpstreamSecrets } from "./flow.js";
import {
  buildAuthorizationUrl,
  discover,
  exchangeCode,
  mapIdTokenToClaims,
  requireFreshSignIn,
  verifyIdToken,
} from "./upstream.js";

/** The path the upstream provider redirects back to; registered with it as the redirect URI. */
export const CALLBACK_PATH = "/oauth/oidc/callback";

function badRequest(reason: string): Response {
  return new Response(reason, { status: 400 });
}

function serviceUnavailable(reason: string): Response {
  return new Response(reason, { status: 503 });
}

function redirect(location: string, setCookie: string): Response {
  return new Response(null, { status: 302, headers: { location, "set-cookie": setCookie } });
}

/** The absolute callback URL, on this authorization server's issuer. */
export function callbackUrl(): string {
  return issuerUrl(CALLBACK_PATH);
}

/**
 * Whether the flow requires a fresh upstream sign-in: only for a flow
 * started by the shared MCP client id (`MCP_CLIENT_ID`) whose redirect is not an `http` loopback
 * address, which is a remote connector. The provider is asked for one (`prompt=login` and
 * `max_age=0`) rather than a session already open in that browser, and the callback refuses an
 * id_token that does not show it. Every other client, the MCP client on a loopback redirect
 * included, may use the provider's open session.
 */
export function upstreamPrompt(flow: StampedFlow): "login" | undefined {
  const mcpClientId = optionalEnv("MCP_CLIENT_ID");
  if (!mcpClientId || flow.clientId !== mcpClientId) {
    return undefined;
  }
  let redirect: URL;
  try {
    redirect = new URL(flow.redirectUri);
  } catch {
    return "login";
  }
  return isLoopback(redirect) ? undefined : "login";
}

/**
 * The active connector with its secret, or the 503 that refuses to serve a sign-in without one.
 * Callers tell the two apart with `instanceof Response`.
 */
async function activeServableConnector(
  db: NeonClient,
  where: string,
): Promise<ServableConnector | Response> {
  const connector = await loadActiveConnector(db);
  if (!connector) {
    return serviceUnavailable("no active OIDC connector configured");
  }
  const servable = servableConnector(connector);
  if ("refused" in servable) {
    logger.error(
      { connector_key: connector.connector_key, reason: servable.refused },
      `${where}: the OIDC connector cannot serve a sign-in`,
    );
    return serviceUnavailable("OIDC sign-in is not configured");
  }
  return servable.servable;
}

/**
 * `GET /oauth/oidc/login?rs=<relay_state>` — stamps a fresh nonce and PKCE verifier on the pending
 * flow and redirects the browser to the upstream provider's authorization endpoint. The flow is
 * stamped before anything is fetched upstream, so an unknown relay state costs no outbound call. The
 * redirect sets the cookie the callback requires (`./browser-binding.ts`).
 */
export async function handleOidcLogin(req: Request, db: NeonClient): Promise<Response> {
  const rs = new URL(req.url).searchParams.get("rs");
  if (!rs) {
    return badRequest("rs is required");
  }

  const active = await activeServableConnector(db, "OIDC login");
  if (active instanceof Response) {
    return active;
  }
  const { connector } = active;

  const nonce = newOpaqueToken();
  const codeVerifier = newOpaqueToken();
  const flow = await stampUpstreamSecrets(db, rs, { nonce, codeVerifier });
  if (!flow) {
    return badRequest("unknown or expired sign-in");
  }

  let discovery: Awaited<ReturnType<typeof discover>>;
  try {
    discovery = await discover(connector.issuer);
  } catch (err) {
    logger.error(
      { err: err instanceof Error ? err.message : String(err) },
      "OIDC login: upstream discovery failed",
    );
    return serviceUnavailable("the upstream sign-in provider is unavailable");
  }

  return redirect(
    buildAuthorizationUrl(discovery, connector, {
      redirectUri: callbackUrl(),
      state: rs,
      nonce,
      codeChallenge: createHash("sha256").update(codeVerifier).digest("base64url"),
      prompt: upstreamPrompt(flow),
    }),
    bindBrowser(rs, codeVerifier),
  );
}

/**
 * `GET /oauth/oidc/callback?code=…&state=<relay_state>` — redeems the upstream code, verifies the
 * id_token, and binds a fresh authorization code to the pending flow before redirecting back to
 * the client's redirect_uri. Only the browser the login sent upstream is served: any other is
 * refused before the upstream code is spent, so the flow stays open to the one that started it.
 */
export async function handleOidcCallback(req: Request, db: NeonClient): Promise<Response> {
  const params = new URL(req.url).searchParams;
  const upstreamError = params.get("error");
  if (upstreamError !== null) {
    logger.warn(
      { error: upstreamError.slice(0, 64) },
      "OIDC callback: the upstream provider refused the sign-in",
    );
    return badRequest("OIDC sign-in refused upstream");
  }
  const code = params.get("code");
  const relayState = params.get("state");
  if (!code || !relayState) {
    return badRequest("code and state are required");
  }

  const active = await activeServableConnector(db, "OIDC callback");
  if (active instanceof Response) {
    return active;
  }
  const { connector, clientSecret } = active;

  const flow = await readUpstreamFlow(db, relayState);
  if (!flow) {
    return badRequest("unknown or expired sign-in");
  }
  const startedAt = browserStartedAt(req, relayState, flow.codeVerifier);
  if (startedAt === null) {
    logger.warn({}, "OIDC callback: the browser does not carry this sign-in's cookie");
    return badRequest(
      "This sign-in was not started in this browser. Finish it in the browser you started it in, " +
        "or start again from the app you are signing in to, with cookies allowed.",
    );
  }

  let claims: MintedClaims;
  try {
    const discovery = await discover(connector.issuer);
    const idToken = await exchangeCode(discovery, connector, {
      code,
      codeVerifier: flow.codeVerifier,
      redirectUri: callbackUrl(),
      clientSecret,
    });
    const payload = await verifyIdToken(idToken, discovery, connector, flow.nonce);
    if (upstreamPrompt(flow)) {
      requireFreshSignIn(payload, startedAt);
    }
    claims = mapIdTokenToClaims(payload, connector);
  } catch (err) {
    // Only the message: never the id_token, the code or the token response.
    logger.error(
      { err: err instanceof Error ? err.message : String(err) },
      "OIDC callback: sign-in rejected",
    );
    return badRequest("OIDC sign-in rejected");
  }

  // Who this login is, for the refresh chain the token endpoint is about to mint. Fail-open, as at
  // the SAML ACS: a principal that cannot be named still signs in, and its chain is bounded by its
  // absolute lifetime until a rotation re-resolves it.
  let profileId: string | null = null;
  try {
    profileId = (
      await resolvePrincipal({
        external_user_id: claims.sub,
        email: claims.email,
        email_verified: claims.email_verified,
      })
    ).profile_id;
    await recordChannelSuccess(db, RESOLVE_CHANNEL);
  } catch (resolveErr) {
    logger.error(
      { err: resolveErr instanceof Error ? resolveErr.message : String(resolveErr) },
      "OIDC callback: principal resolve failed (fail-open, login proceeds without a chain owner)",
    );
    await recordChannelFailure(db, RESOLVE_CHANNEL, resolveErr);
  }

  const authCode = newOpaqueToken();
  let bound: Awaited<ReturnType<typeof bindCodeToFlow>>;
  try {
    bound = await bindCodeToFlow(db, relayState, {
      code: authCode,
      claims,
      expiresAt: new Date(Date.now() + CODE_TTL_SECONDS * 1000),
      profileId,
      pendingStatus: "pending_oidc",
    });
  } catch (err) {
    logger.error(
      { err: err instanceof Error ? err.message : String(err) },
      "OIDC callback: the flow could not be bound",
    );
    return badRequest("unknown or expired sign-in");
  }

  const u = new URL(bound.redirectUri);
  u.searchParams.set("code", authCode);
  u.searchParams.set("state", bound.oauthState);
  return redirect(u.toString(), unbindBrowser(relayState));
}
