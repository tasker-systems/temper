// `/oauth/oidc/login` and `/oauth/oidc/callback`: the upstream OpenID Connect round trip for a flow
// `/oauth/authorize` started while an OIDC connector is active. Thin HTTP glue over
// `./connector.ts`, `./flow.ts`, `./upstream.ts` and the shared flow store.
import { createHash } from "node:crypto";
import type { NeonClient } from "../db.js";
import { logger } from "../logger.js";
import { isLoopback, sharedMcpClientId } from "../oauth/clients.js";
import { issuerUrl } from "../oauth/env.js";
import { bindCodeToFlow, CODE_TTL_SECONDS, NoPendingFlow } from "../oauth/flow.js";
import { type MintedClaims, newOpaqueToken } from "../oauth/mint.js";
import {
  RESOLVE_CHANNEL,
  recordChannelFailure,
  recordChannelSuccess,
} from "../oauth/reconcile-health.js";
import { resolvePrincipal } from "../oauth/resolve.js";
import { failedWith } from "../tracing.js";
import { bindBrowser, browserStartedAt, unbindBrowser } from "./browser-binding.js";
import { loadActiveConnector, type ServableConnector, servableConnector } from "./connector.js";
import { failSignIn, failureOfUpstreamError } from "./failure.js";
import { type FlowClient, readFlowClient, readUpstreamFlow, stampUpstreamSecrets } from "./flow.js";
import {
  buildAuthorizationUrl,
  discover,
  exchangeCode,
  mapIdTokenToClaims,
  requireFreshSignIn,
  UpstreamUnavailable,
  verifyIdToken,
} from "./upstream.js";

/** The path the upstream provider redirects back to; registered with it as the redirect URI. */
export const CALLBACK_PATH = "/oauth/oidc/callback";

function redirect(location: string, setCookie: string): Response {
  return new Response(null, { status: 302, headers: { location, "set-cookie": setCookie } });
}

/** The absolute callback URL, on this authorization server's issuer. */
export function callbackUrl(): string {
  return issuerUrl(CALLBACK_PATH);
}

/**
 * Whether the flow requires a fresh upstream sign-in. While there is a shared MCP client id
 * (`sharedMcpClientId`), only for a flow it started whose redirect is not an `http` loopback address,
 * which is a remote connector. The provider is asked for one (`prompt=login` and `max_age=0`) rather
 * than a session already open in that browser, and the callback refuses an id_token that does not
 * show it. Every other client, the MCP client on a loopback redirect included, may use the
 * provider's open session.
 *
 * While there is none, a remote connector cannot be told from any other client, so every redirect
 * that is not an `http` loopback address requires one.
 */
export function upstreamPrompt(flow: FlowClient): "login" | undefined {
  const mcpClientId = sharedMcpClientId();
  if (mcpClientId && flow.clientId !== mcpClientId) {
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

let missingMcpClientIdLogged = false;

/** Logs, once per server instance, that there is no shared MCP client id. */
function logMissingMcpClientId(): void {
  if (missingMcpClientIdLogged || sharedMcpClientId()) {
    return;
  }
  missingMcpClientIdLogged = true;
  logger.error(
    {},
    "OIDC login: MCP_CLIENT_ID is not set to a client id that AS_CLIENTS registers, or AS_CLIENTS cannot be read, so every sign-in whose redirect is not an http loopback address must be a fresh one",
  );
}

/** Lets this instance log the missing MCP client id again. Tests use it; nothing else needs to. */
export function resetMissingMcpClientIdLog(): void {
  missingMcpClientIdLogged = false;
}

const messageOf = (err: unknown): string => (err instanceof Error ? err.message : String(err));

/**
 * The active connector with its secret or, when there is none that can serve a sign-in, what the
 * request's span calls that.
 */
async function activeServableConnector(
  db: NeonClient,
  where: string,
): Promise<ServableConnector | "no_active_connection" | "temporarily_unavailable"> {
  let connector: Awaited<ReturnType<typeof loadActiveConnector>>;
  try {
    connector = await loadActiveConnector(db);
  } catch (err) {
    logger.error({ err: messageOf(err) }, `${where}: the OIDC connector could not be read`);
    return "temporarily_unavailable";
  }
  if (!connector) {
    logger.error({}, `${where}: no OIDC connector is active`);
    return "no_active_connection";
  }
  const servable = servableConnector(connector);
  if ("refused" in servable) {
    logger.error(
      { connector_key: connector.connector_key, reason: servable.refused },
      `${where}: the OIDC connector cannot serve a sign-in`,
    );
    return "temporarily_unavailable";
  }
  return servable.servable;
}

/** Answers a request this server itself failed on as an unavailable sign-in. */
async function orUnavailable(where: string, answer: () => Promise<Response>): Promise<Response> {
  try {
    return await answer();
  } catch (err) {
    logger.error({ err: messageOf(err) }, `${where}: the sign-in could not be served`);
    return failSignIn("unavailable", null);
  }
}

/**
 * `GET /oauth/oidc/login?rs=<relay_state>` — stamps a fresh nonce and PKCE verifier on the pending
 * flow and redirects the browser to the upstream provider's authorization endpoint. The flow is
 * stamped before anything is fetched upstream, so an unknown relay state costs no outbound call. The
 * redirect sets the cookie the callback requires (`./browser-binding.ts`). A failure is answered as
 * `./failure.ts` says.
 */
export function handleOidcLogin(req: Request, db: NeonClient): Promise<Response> {
  return orUnavailable("OIDC login", () => login(req, db));
}

async function login(req: Request, db: NeonClient): Promise<Response> {
  const rs = new URL(req.url).searchParams.get("rs");
  if (!rs) {
    return failSignIn("expired", null);
  }

  const active = await activeServableConnector(db, "OIDC login");
  if (typeof active === "string") {
    return failedWith(active, failSignIn("unavailable", await readFlowClient(db, rs)));
  }
  const { connector } = active;

  const nonce = newOpaqueToken();
  const codeVerifier = newOpaqueToken();
  const flow = await stampUpstreamSecrets(db, rs, { nonce, codeVerifier });
  if (!flow) {
    return failSignIn("expired", null);
  }
  logMissingMcpClientId();

  let discovery: Awaited<ReturnType<typeof discover>>;
  try {
    discovery = await discover(connector.issuer);
  } catch (err) {
    logger.error({ err: messageOf(err) }, "OIDC login: upstream discovery failed");
    return failedWith("provider_failed", failSignIn("unavailable", flow));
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
 *
 * A failure is answered as `./failure.ts` says. It leaves the flow and its cookie as they are, so a
 * repeated or superseded callback cannot end a sign-in that is still going well.
 */
export function handleOidcCallback(req: Request, db: NeonClient): Promise<Response> {
  return orUnavailable("OIDC callback", () => callback(req, db));
}

async function callback(req: Request, db: NeonClient): Promise<Response> {
  const params = new URL(req.url).searchParams;
  const relayState = params.get("state");
  const flow = relayState ? await readUpstreamFlow(db, relayState) : null;
  const startedAt =
    relayState && flow ? browserStartedAt(req, relayState, flow.codeVerifier) : null;

  const upstreamError = params.get("error");
  if (upstreamError !== null) {
    logger.warn(
      { error: upstreamError.slice(0, 64) },
      "OIDC callback: the upstream provider answered with an error",
    );
    const failure = failureOfUpstreamError(upstreamError);
    const answer = failSignIn(failure, startedAt === null ? null : flow);
    if (failure !== "unavailable") {
      return answer;
    }
    // Anyone can start a sign-in and open this address with an `error`, so nothing here shows that
    // the provider sent it. What this server learns from the provider itself is `provider_failed`.
    return failedWith("unverified_provider_failure", answer);
  }

  if (!relayState || !flow) {
    return failSignIn("expired", null);
  }
  if (startedAt === null) {
    logger.warn({}, "OIDC callback: the browser does not carry this sign-in's cookie");
    return failSignIn("other-browser", null);
  }
  const code = params.get("code");
  if (!code) {
    logger.warn({}, "OIDC callback: the provider sent neither a code nor an error");
    return failSignIn("rejected", flow);
  }

  const active = await activeServableConnector(db, "OIDC callback");
  if (typeof active === "string") {
    return failedWith(active, failSignIn("unavailable", flow));
  }
  const { connector, clientSecret } = active;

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
    const unavailable = err instanceof UpstreamUnavailable;
    logger.error(
      { err: messageOf(err) },
      unavailable
        ? "OIDC callback: the upstream provider could not finish the sign-in"
        : "OIDC callback: sign-in rejected",
    );
    return unavailable
      ? failedWith("provider_failed", failSignIn("unavailable", flow))
      : failSignIn("rejected", flow);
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
      { err: messageOf(resolveErr) },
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
    logger.error({ err: messageOf(err) }, "OIDC callback: the flow could not be bound");
    return err instanceof NoPendingFlow
      ? failSignIn("expired", null)
      : failSignIn("unavailable", flow);
  }

  const u = new URL(bound.redirectUri);
  u.searchParams.set("code", authCode);
  u.searchParams.set("state", bound.oauthState);
  return redirect(u.toString(), unbindBrowser(relayState));
}
