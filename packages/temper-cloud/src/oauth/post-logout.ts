/**
 * Registered post-logout redirect addresses for the Authorization Server's end-session endpoint.
 *
 * `AS_POST_LOGOUT_REDIRECTS` is JSON keyed by an `AS_CLIENTS` client id, each mapping to the exact
 * addresses that client may ask to be sent back to after sign-out:
 *
 * ```json
 * { "temper-ui": ["https://temper.example.com"] }
 * ```
 *
 * It is separate from `AS_CLIENTS` on purpose: an `AS_CLIENTS` entry is an address an
 * authorization code may be delivered to, and a page a user lands on after signing out should not
 * become one. Unset or empty means no client is registered, and the end-session endpoint shows its
 * own signed-out page rather than redirecting.
 *
 * **The value is refused as a whole, never in part**, exactly as `AS_CLIENT_LIFETIMES` is: a
 * malformed entry, an address that is not `https` (or `http` on a loopback host), an address with a
 * fragment, or a key `AS_CLIENTS` does not register all throw. Matching is exact, so a refused
 * value would otherwise widen or narrow the set in a way nobody wrote down.
 */

import { loadClientRegistry } from "./clients.js";
import { optionalEnv } from "./env.js";

/** Validated `AS_POST_LOGOUT_REDIRECTS`, keyed by `client_id`. */
export type PostLogoutRedirects = Readonly<Record<string, readonly string[]>>;

const LOOPBACK_HOSTS = new Set(["127.0.0.1", "[::1]", "localhost"]);

const SHAPE = "AS_POST_LOGOUT_REDIRECTS must be JSON {clientId: string[]}";

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** `https`, or `http` on a loopback host; absolute; no fragment. */
function isAcceptableAddress(address: string): boolean {
  let url: URL;
  try {
    url = new URL(address);
  } catch {
    return false;
  }
  if (address.includes("#")) {
    return false;
  }
  return (
    url.protocol === "https:" || (url.protocol === "http:" && LOOPBACK_HOSTS.has(url.hostname))
  );
}

/**
 * Parses an `AS_POST_LOGOUT_REDIRECTS` value against the client ids `AS_CLIENTS` registers. Pure:
 * it reads no environment, so a renderer can check a value before it is deployed.
 *
 * Unset or empty yields `{}`. Anything else that is not fully valid throws an `Error` naming the
 * variable and, where there is one, the client at fault. Messages never echo a configured address.
 */
export function parsePostLogoutRedirects(
  raw: string | undefined,
  registeredClientIds: readonly string[],
): PostLogoutRedirects {
  if (!raw) {
    return {};
  }

  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    throw new Error(SHAPE);
  }
  if (!isPlainObject(parsed)) {
    throw new Error(SHAPE);
  }

  const registered = new Set(registeredClientIds);
  // Null prototype: a client id is operator text, and `__proto__` must stay an ordinary key.
  const out: Record<string, readonly string[]> = Object.create(null);
  for (const [clientId, addresses] of Object.entries(parsed)) {
    if (!registered.has(clientId)) {
      throw new Error(
        `AS_POST_LOGOUT_REDIRECTS names client ${JSON.stringify(clientId)}, which AS_CLIENTS does not register`,
      );
    }
    if (!Array.isArray(addresses) || !addresses.every((a) => typeof a === "string")) {
      throw new Error(SHAPE);
    }
    if (!addresses.every(isAcceptableAddress)) {
      throw new Error(
        `AS_POST_LOGOUT_REDIRECTS for client ${JSON.stringify(clientId)} must list absolute ` +
          "https addresses (http only on a loopback host) with no fragment",
      );
    }
    out[clientId] = [...addresses];
  }
  return out;
}

/**
 * Reads and validates `AS_POST_LOGOUT_REDIRECTS` from the environment. Throws as
 * `parsePostLogoutRedirects`. `AS_CLIENTS` is read only when this variable is set.
 */
export function loadPostLogoutRedirects(): PostLogoutRedirects {
  const raw = optionalEnv("AS_POST_LOGOUT_REDIRECTS");
  if (!raw) {
    return {};
  }
  return parsePostLogoutRedirects(raw, Object.keys(loadClientRegistry()));
}

/**
 * Whether `address` is registered, exactly, for `clientId`. Own keys only: both arguments are
 * request text.
 */
export function isPostLogoutRedirectRegistered(
  redirects: PostLogoutRedirects,
  clientId: string,
  address: string,
): boolean {
  return Object.hasOwn(redirects, clientId) && (redirects[clientId]?.includes(address) ?? false);
}
