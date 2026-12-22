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
 *   RP-Initiated Logout). Ends nothing. Redirects to `post_logout_redirect_uri` when it is
 *   registered exactly for `client_id` in `AS_POST_LOGOUT_REDIRECTS`, returning `state` unchanged;
 *   otherwise shows a signed-out page that repeats nothing from the request.
 *
 * This server keeps no session of its own between logins, so ending the refresh chain is all there
 * is to end on its side. A SAML identity provider's own session is not ended here; the next login
 * there may be silent at the identity provider.
 */

import type { NeonClient } from "../db.js";
import { logger } from "../logger.js";
import { endRefreshChainOfToken } from "./flow.js";
import { isPostLogoutRedirectRegistered, loadPostLogoutRedirects } from "./post-logout.js";

const NO_STORE = { "cache-control": "no-store" };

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

/**
 * Where the front channel sends the browser: the registered address, with `state` added to its
 * query when one was supplied (unchanged otherwise), or the signed-out page.
 */
function frontChannel(params: URLSearchParams | FormData): Response {
  const clientId = params.get("client_id");
  const address = params.get("post_logout_redirect_uri");
  const state = params.get("state");
  if (typeof clientId !== "string" || typeof address !== "string" || !clientId || !address) {
    return signedOutPage();
  }

  let registered: ReturnType<typeof loadPostLogoutRedirects>;
  try {
    registered = loadPostLogoutRedirects();
  } catch (configErr) {
    logger.error(
      { err: configErr instanceof Error ? configErr.message : String(configErr) },
      "end-session: AS_POST_LOGOUT_REDIRECTS could not be validated; showing the signed-out page instead of redirecting",
    );
    return signedOutPage();
  }
  if (!isPostLogoutRedirectRegistered(registered, clientId, address)) {
    return signedOutPage();
  }

  let location = address;
  if (typeof state === "string" && state) {
    const url = new URL(address);
    url.searchParams.set("state", state);
    location = url.toString();
  }
  return new Response(null, { status: 302, headers: { ...NO_STORE, location } });
}

/** `GET`/`POST /oauth/logout`. */
export async function handleEndSession(req: Request, db: NeonClient): Promise<Response> {
  if (req.method === "GET") {
    return frontChannel(new URL(req.url).searchParams);
  }
  if (req.method !== "POST") {
    return new Response(null, { status: 405, headers: { allow: "GET, POST" } });
  }

  let form: FormData;
  try {
    form = await req.formData();
  } catch {
    return Response.json({ error: "invalid_request" }, { status: 400, headers: NO_STORE });
  }

  const token = form.get("refresh_token");
  if (typeof token !== "string" || !token) {
    return frontChannel(form);
  }
  const clientId = form.get("client_id");
  if (typeof clientId !== "string" || !clientId) {
    return Response.json({ error: "invalid_request" }, { status: 400, headers: NO_STORE });
  }

  let ended: number | null;
  try {
    ended = await endRefreshChainOfToken(db, token, clientId);
  } catch (storeErr) {
    logger.error(
      { err: storeErr instanceof Error ? storeErr.message : String(storeErr) },
      "end-session: the token store did not answer a sign-out — answering temporarily_unavailable",
    );
    return Response.json({ error: "temporarily_unavailable" }, { status: 503, headers: NO_STORE });
  }

  logger.info(
    { client_id: clientId, matched: ended !== null, tokens_revoked: ended ?? 0 },
    ended === null
      ? "end-session: sign-out presented no token of this client — nothing ended"
      : "end-session: sign-out ended a refresh chain",
  );
  return new Response(null, { status: 204, headers: NO_STORE });
}
