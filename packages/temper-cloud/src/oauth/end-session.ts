/**
 * `/oauth/logout` — the Authorization Server's end-session endpoint, advertised as
 * `end_session_endpoint` in its RFC 8414 metadata.
 *
 * It has two channels, told apart by whether the request carries a `refresh_token`:
 *
 * - **Back channel** (`POST` with `client_id` and `refresh_token`, sent server to server by a
 *   client such as the web UI). Ends the refresh chain that token belongs to, when that chain was
 *   issued to `client_id`. Holding a token of the chain is the only thing that can end it, and the
 *   answer is `204` whether or not anything was ended, so the endpoint tells a caller nothing about
 *   a token it does not already hold. Access tokens already issued stay valid until they expire.
 * - **Front channel** (a browser `GET`, or a form `POST` without a token; OpenID Connect
 *   RP-Initiated Logout). Ends nothing of temper's. Lands the browser on `post_logout_redirect_uri`
 *   when it is registered exactly for `client_id` in `AS_POST_LOGOUT_REDIRECTS`, returning `state`
 *   unchanged; otherwise on a signed-out page that repeats nothing from the request. When this
 *   instance signs in through an active OpenID Connect connector whose provider names an
 *   end-session address, the browser goes there first, so the provider's session ends too, and
 *   lands on its way back (`handleUpstreamLogoutReturn`).
 *
 * This server keeps no session of its own between logins, so ending the refresh chain is all there
 * is to end on its side. A SAML identity provider's own session is not ended here; the next login
 * there may be silent at the identity provider.
 */

import type { NeonClient } from "../db.js";
import { logger } from "../logger.js";
import { loadActiveConnector } from "../oidc/connector.js";
import { discover } from "../oidc/upstream.js";
import { failedWith, noteClient } from "../tracing.js";
import { requireEnv } from "./env.js";
import { endRefreshChainOfToken } from "./flow.js";
import { isPostLogoutRedirectRegistered, loadPostLogoutRedirects } from "./post-logout.js";

const NO_STORE = { "cache-control": "no-store" };

function refuse(error: "invalid_request" | "temporarily_unavailable", status: number): Response {
  return failedWith(error, Response.json({ error }, { status, headers: NO_STORE }));
}

/** Static: nothing from the request is ever written into it. */
const SIGNED_OUT_PAGE = `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>Signed out</title></head>
<body>
<main>
<h1>You are signed out of Temper</h1>
<p>You can close this window.</p>
<p>If you signed in through your organization's identity provider, your session there may still be active.</p>
</main>
</body>
</html>
`;

function signedOutPage(): Response {
  return new Response(SIGNED_OUT_PAGE, {
    status: 200,
    headers: {
      ...NO_STORE,
      "content-type": "text/html; charset=utf-8",
      "content-security-policy": "default-src 'none'; frame-ancestors 'none'",
      "x-content-type-options": "nosniff",
    },
  });
}

/** Where the browser may land after sign-out: an address registered for a client, with its state. */
interface Destination {
  clientId: string;
  address: string;
  state?: string;
}

/**
 * The destination a request names, or `null` when it names none that `AS_POST_LOGOUT_REDIRECTS`
 * registers exactly for its client. Every landing goes through this check: the front channel's,
 * and the return from the upstream provider's, which re-checks what it carried.
 */
function registeredDestination(
  clientId: unknown,
  address: unknown,
  state: unknown,
): Destination | null {
  if (typeof clientId !== "string" || typeof address !== "string" || !clientId || !address) {
    return null;
  }
  let registered: ReturnType<typeof loadPostLogoutRedirects>;
  try {
    registered = loadPostLogoutRedirects();
  } catch (configErr) {
    logger.error(
      { err: configErr instanceof Error ? configErr.message : String(configErr) },
      "end-session: AS_POST_LOGOUT_REDIRECTS could not be validated; no landing address is used",
    );
    return null;
  }
  if (!isPostLogoutRedirectRegistered(registered, clientId, address)) {
    return null;
  }
  return typeof state === "string" && state ? { clientId, address, state } : { clientId, address };
}

/**
 * The browser's landing: the registered address, with `state` added to its query when one was
 * supplied (unchanged otherwise), or the signed-out page when there is no destination.
 */
function land(destination: Destination | null): Response {
  if (!destination) {
    return signedOutPage();
  }
  let location = destination.address;
  if (destination.state) {
    const url = new URL(destination.address);
    url.searchParams.set("state", destination.state);
    location = url.toString();
  }
  return new Response(null, { status: 302, headers: { ...NO_STORE, location } });
}

/** The path the upstream provider sends the browser back to; registered there, exactly. */
export const UPSTREAM_LOGOUT_RETURN_PATH = "/oauth/oidc/logout-callback";

/** The longest the front channel waits to learn the upstream end-session address, all told. */
const UPSTREAM_BUDGET_MS = 3000;

/**
 * The longest client `state` carried across the upstream round trip. A longer one is dropped,
 * never the sign-out: the person still lands on the registered address, without it.
 */
export const MAX_CARRIED_STATE_LENGTH = 512;

/** A carried destination is never longer than this once encoded; anything longer is not one. */
const MAX_CARRIED_LENGTH = 4096;

/**
 * The destination encoded for the upstream `state` parameter: base64url JSON, unsigned. Nothing
 * rests on it being genuine. The return re-checks it against the registry, so a forged one reaches
 * only what a direct request to the front channel already can: a registered address, with a state
 * of the sender's choosing.
 */
function encodeCarried(destination: Destination): string | null {
  const encode = (value: Record<string, string>) =>
    Buffer.from(JSON.stringify(value), "utf8").toString("base64url");
  const base = { client_id: destination.clientId, post_logout_redirect_uri: destination.address };
  if (destination.state && destination.state.length <= MAX_CARRIED_STATE_LENGTH) {
    const withState = encode({ ...base, state: destination.state });
    if (withState.length <= MAX_CARRIED_LENGTH) {
      return withState;
    }
  }
  // Over either cap, the client state is what is dropped; a destination too long even without
  // it is not carried, and the return shows the signed-out page.
  const bare = encode(base);
  return bare.length <= MAX_CARRIED_LENGTH ? bare : null;
}

/** A carried destination, read strictly: anything but exactly that shape is no destination. */
function decodeCarried(raw: string | null): Destination | null {
  if (!raw || raw.length > MAX_CARRIED_LENGTH || !/^[A-Za-z0-9_-]+$/.test(raw)) {
    return null;
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(Buffer.from(raw, "base64url").toString("utf8"));
  } catch {
    return null;
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    return null;
  }
  const fields = parsed as Record<string, unknown>;
  const allowed = new Set(["client_id", "post_logout_redirect_uri", "state"]);
  if (Object.keys(fields).some((key) => !allowed.has(key))) {
    return null;
  }
  const state = fields.state;
  if (
    state !== undefined &&
    (typeof state !== "string" || state.length > MAX_CARRIED_STATE_LENGTH)
  ) {
    return null;
  }
  return registeredDestination(fields.client_id, fields.post_logout_redirect_uri, state);
}

/** Settles with `step`, or with `undefined` once `ms` has passed. */
async function within<T>(step: Promise<T>, ms: number): Promise<T | undefined> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const expired = new Promise<undefined>((resolve) => {
    timer = setTimeout(() => resolve(undefined), ms);
  });
  try {
    return await Promise.race([step, expired]);
  } finally {
    clearTimeout(timer);
  }
}

/** The upstream end-session address and the client id to present there. */
interface UpstreamEndSession {
  endpoint: string;
  clientId: string;
}

/** The active connector's provider end-session address, or `null` when there is none to use. */
async function findUpstreamEndSession(db: NeonClient): Promise<UpstreamEndSession | null> {
  const connector = await loadActiveConnector(db);
  if (!connector) {
    return null;
  }
  const endpoint = (await discover(connector.issuer)).end_session_endpoint;
  return endpoint ? { endpoint, clientId: connector.client_id } : null;
}

/**
 * The upstream provider's end-session address, when this instance signs in through an active
 * OpenID Connect connector whose provider names one; otherwise `null`, and sign-out is temper's
 * side only. The address comes only from discovery on the connector's pinned issuer. Reading the
 * connector and discovery share one budget; a failure of either, or the budget running out, is
 * `null`, never a failed sign-out.
 */
async function upstreamEndSession(db: NeonClient): Promise<UpstreamEndSession | null> {
  try {
    const found = await within(findUpstreamEndSession(db), UPSTREAM_BUDGET_MS);
    if (found === undefined) {
      logger.error(
        {},
        "end-session: the OIDC connector or upstream discovery did not answer in time; ending temper's session only",
      );
      return null;
    }
    return found;
  } catch (upstreamErr) {
    logger.error(
      { err: upstreamErr instanceof Error ? upstreamErr.message : String(upstreamErr) },
      "end-session: the OIDC connector or upstream discovery failed; ending temper's session only",
    );
    return null;
  }
}

/**
 * The front channel. Ends nothing of temper's. With an upstream that takes part, it sends the
 * browser to the provider's end-session address so that session ends too, carrying the checked
 * destination (or nothing, when the request names none that is registered); the provider sends
 * the browser back to `UPSTREAM_LOGOUT_RETURN_PATH`. No `id_token_hint` is sent (none is kept),
 * so the provider decides for itself whether to ask the person first — the same as for any link
 * to its end-session address.
 */
async function frontChannel(params: URLSearchParams | FormData, db: NeonClient): Promise<Response> {
  const destination = registeredDestination(
    params.get("client_id"),
    params.get("post_logout_redirect_uri"),
    params.get("state"),
  );
  const upstream = await upstreamEndSession(db);
  if (!upstream) {
    return land(destination);
  }
  const leg = new URL(upstream.endpoint);
  leg.searchParams.set("client_id", upstream.clientId);
  leg.searchParams.set(
    "post_logout_redirect_uri",
    `${requireEnv("AS_ISSUER").replace(/\/+$/, "")}${UPSTREAM_LOGOUT_RETURN_PATH}`,
  );
  const carried = destination ? encodeCarried(destination) : null;
  if (carried) {
    leg.searchParams.set("state", carried);
  } else {
    leg.searchParams.delete("state");
  }
  return new Response(null, { status: 302, headers: { ...NO_STORE, location: leg.toString() } });
}

/**
 * `GET /oauth/oidc/logout-callback` — the upstream provider's return from its end-session address.
 * Lands the browser on the destination its `state` carries, once that destination checks out
 * against `AS_POST_LOGOUT_REDIRECTS` again; otherwise shows the signed-out page. It reads no
 * connector and calls nothing upstream, so it never starts another upstream leg, and a connector
 * removed mid-sign-out still lands the person.
 */
export function handleUpstreamLogoutReturn(req: Request): Response {
  if (req.method !== "GET") {
    return new Response(null, { status: 405, headers: { allow: "GET" } });
  }
  return land(decodeCarried(new URL(req.url).searchParams.get("state")));
}

/** `GET`/`POST /oauth/logout`. */
export async function handleEndSession(req: Request, db: NeonClient): Promise<Response> {
  if (req.method === "GET") {
    return frontChannel(new URL(req.url).searchParams, db);
  }
  if (req.method !== "POST") {
    return new Response(null, { status: 405, headers: { allow: "GET, POST" } });
  }

  let form: FormData;
  try {
    form = await req.formData();
  } catch {
    return refuse("invalid_request", 400);
  }

  const token = form.get("refresh_token");
  if (typeof token !== "string" || !token) {
    return frontChannel(form, db);
  }
  const clientId = form.get("client_id");
  noteClient(req, typeof clientId === "string" ? clientId : null);
  if (typeof clientId !== "string" || !clientId) {
    return refuse("invalid_request", 400);
  }

  let ended: number | null;
  try {
    ended = await endRefreshChainOfToken(db, token, clientId);
  } catch (storeErr) {
    logger.error(
      { err: storeErr instanceof Error ? storeErr.message : String(storeErr) },
      "end-session: the token store did not answer a sign-out — answering temporarily_unavailable",
    );
    return refuse("temporarily_unavailable", 503);
  }

  logger.info(
    { client_id: clientId, matched: ended !== null, tokens_revoked: ended ?? 0 },
    ended === null
      ? "end-session: sign-out presented no token of this client — nothing ended"
      : "end-session: sign-out ended a refresh chain",
  );
  return new Response(null, { status: 204, headers: NO_STORE });
}
