// How a failed upstream sign-in is answered. When the flow and its client are known, the client is
// told with an OAuth error (RFC 6749 §4.1.2.1) at its registered redirect_uri, so an app waiting for
// the sign-in learns at once that it is over. Otherwise the person gets a short page.
//
// Every word sent is fixed here. The upstream provider's own error text goes to the log at most.
import { logger } from "../logger.js";
import { isRedirectUriAllowed, loadClientRegistry } from "../oauth/clients.js";
import { optionalEnv } from "../oauth/env.js";
import { isProviderFailure } from "../oauth/provider-errors.js";
import { type FailureCode, failedWith } from "../tracing.js";
import type { FlowClient } from "./flow.js";

/** Where the website receives its sign-ins, and where it starts one. */
const WEBSITE_CALLBACK_PATH = "/auth/callback";
const WEBSITE_LOGIN_PATH = "/auth/login";

const NO_STORE = { "cache-control": "no-store" };

interface FailureAnswer {
  status: 400 | 503;
  /** The OAuth error the client is given. */
  error: "access_denied" | "temporarily_unavailable";
  title: string;
  detail: string;
}

const FAILURES = {
  /** The provider turned the person away, or they cancelled there. */
  refused: {
    status: 400,
    error: "access_denied",
    title: "Sign-in was cancelled or refused",
    detail: "The sign-in service did not sign you in.",
  },
  /** The provider answered, and its answer was not accepted. */
  rejected: {
    status: 400,
    error: "access_denied",
    title: "Sign-in was not accepted",
    detail: "The sign-in service answered, but Temper could not accept its answer.",
  },
  /** There is no such sign-in in progress. */
  expired: {
    status: 400,
    error: "access_denied",
    title: "This sign-in can no longer be finished",
    detail: "It took too long, was already used, or is not one Temper started.",
  },
  /** The sign-in belongs to another browser, or this one did not keep its cookie. */
  "other-browser": {
    status: 400,
    error: "access_denied",
    title: "This sign-in was not started in this browser",
    detail: "Finish it in the browser you started it in, with cookies allowed.",
  },
  /** The provider, or this server, could not do its part. Nothing was decided about the person. */
  unavailable: {
    status: 503,
    error: "temporarily_unavailable",
    title: "Sign-in is not available right now",
    detail:
      "The sign-in service did not answer or is not working. Nothing is wrong with your account. " +
      "Wait a moment before you try again.",
  },
} as const satisfies Record<string, FailureAnswer>;

export type SignInFailure = keyof typeof FAILURES;

/** What each failure is called in the request's span. */
const FAILURE_CODES: Record<SignInFailure, FailureCode> = {
  refused: "provider_refused",
  rejected: "provider_answer_rejected",
  expired: "flow_expired",
  "other-browser": "other_browser",
  unavailable: "temporarily_unavailable",
};

/** What an `error` the provider sent the browser back with means here. */
export function failureOfUpstreamError(error: string): SignInFailure {
  return isProviderFailure(error) ? "unavailable" : "refused";
}

/** `AS_CLIENTS`, or `null` when it cannot be read: then no address in it is used. */
function registeredClients(): ReturnType<typeof loadClientRegistry> | null {
  try {
    return loadClientRegistry();
  } catch (configErr) {
    logger.error(
      { err: configErr instanceof Error ? configErr.message : String(configErr) },
      "OIDC sign-in: AS_CLIENTS could not be read; no client address is used",
    );
    return null;
  }
}

/**
 * Where the website starts a sign-in, when `AS_CLIENTS` registers exactly one address that is a
 * website's callback. `null` otherwise: the page then says it in words only.
 */
function websiteLogin(): string | null {
  const found = new Set<string>();
  for (const [clientId, addresses] of Object.entries(registeredClients() ?? {})) {
    if (clientId === optionalEnv("MCP_CLIENT_ID")) {
      continue;
    }
    for (const address of addresses) {
      let url: URL;
      try {
        url = new URL(address);
      } catch {
        continue;
      }
      if (/^https?:$/.test(url.protocol) && url.pathname === WEBSITE_CALLBACK_PATH) {
        found.add(new URL(WEBSITE_LOGIN_PATH, url.origin).href);
      }
    }
  }
  return found.size === 1 ? ([...found][0] as string) : null;
}

function escapeHtml(text: string): string {
  return text
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

/** The page for a person whose client cannot be told. */
export function failurePage(failure: SignInFailure): Response {
  const { status, title, detail } = FAILURES[failure];
  const website = websiteLogin();
  const link = website
    ? `<p><a href="${escapeHtml(website)}">Sign in to the Temper website</a></p>\n`
    : "";
  const page = `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>${title}</title></head>
<body>
<h1>${title}</h1>
<p>${detail}</p>
<p>To start again, go back to the app you were signing in to and sign in from there.</p>
${link}</body>
</html>
`;
  const response = new Response(page, {
    status,
    headers: {
      ...NO_STORE,
      "content-type": "text/html; charset=utf-8",
      "content-security-policy": "default-src 'none'; frame-ancestors 'none'",
      "x-content-type-options": "nosniff",
    },
  });
  return failedWith(FAILURE_CODES[failure], response);
}

/**
 * Answers a failed sign-in: an OAuth error to the client the flow was started for, at the address
 * the flow holds, or the page when that address is not (or is no longer) registered for it. The
 * caller passes a flow only to a browser that may finish it.
 */
export function failSignIn(failure: SignInFailure, flow: FlowClient | null): Response {
  if (!flow || !isRedirectUriAllowed(registeredClients() ?? {}, flow.clientId, flow.redirectUri)) {
    return failurePage(failure);
  }
  const { error, title } = FAILURES[failure];
  const location = new URL(flow.redirectUri);
  location.searchParams.set("error", error);
  location.searchParams.set("error_description", title);
  location.searchParams.set("state", flow.oauthState);
  return failedWith(
    FAILURE_CODES[failure],
    new Response(null, { status: 302, headers: { ...NO_STORE, location: location.href } }),
  );
}
