/**
 * Per-client token lifetimes for the Authorization Server.
 *
 * `AS_CLIENT_LIFETIMES` lets an operator give one registered client its own access-token TTL,
 * refresh-token TTL and refresh-chain bound. It is JSON keyed by `client_id`, read the way
 * `AS_CLIENTS` is:
 *
 * ```json
 * { "temper-cli": { "access_ttl_seconds": 86400 },
 *   "temper-ui":  { "refresh_ttl_seconds": 1296000, "refresh_chain_max_seconds": 2592000 } }
 * ```
 *
 * The three fields are the per-client form of `AS_ACCESS_TTL_SECONDS`, `AS_REFRESH_TTL_SECONDS`
 * and `AS_REFRESH_CHAIN_MAX_SECONDS`. `refresh_ttl_seconds` is the idle lifetime, since every
 * rotation mints a successor with a fresh one; `refresh_chain_max_seconds` is the absolute
 * lifetime, fixed at the last full login. A field left out takes the global value, and with the
 * variable unset or empty every client takes the global values.
 *
 * **The value is refused as a whole, never in part.** A malformed entry, an unknown field, a
 * value that is not a whole number of seconds in range, or a key that `AS_CLIENTS` does not
 * register all throw. A lifetime is a number an operator states at an offboarding review, so a
 * typo that silently left a client on the global value would make what was deployed and what was
 * reported differ with nothing anywhere disagreeing. The key rule is what catches a misspelled
 * client id: every client that can hold a refresh chain passed `/oauth/authorize`, which admits
 * only `AS_CLIENTS` keys, so a key outside that set could never apply to anything.
 *
 * Machine (`tmpr_`) and DCR (`conn_`) clients are not `AS_CLIENTS` keys, so they cannot be named
 * here and always mint with the global access TTL.
 */

import { loadClientRegistry } from "./clients.js";
import { optionalEnv } from "./env.js";

/**
 * Ceiling on any configured lifetime — ten years. Not a policy, a units check: anything above it
 * is a seconds-vs-milliseconds slip, and past ~1e13 seconds `new Date(...)` overflows.
 */
export const MAX_LIFETIME_SECONDS = 315360000;

/** One client's overrides. An absent field means "the global value". */
export interface ClientLifetimes {
  accessTtlSeconds?: number;
  refreshTtlSeconds?: number;
  refreshChainMaxSeconds?: number;
}

/** Validated `AS_CLIENT_LIFETIMES`, keyed by `client_id`. */
export type ClientLifetimeMap = Readonly<Record<string, Readonly<ClientLifetimes>>>;

const FIELDS: Readonly<Record<string, keyof ClientLifetimes>> = {
  access_ttl_seconds: "accessTtlSeconds",
  refresh_ttl_seconds: "refreshTtlSeconds",
  refresh_chain_max_seconds: "refreshChainMaxSeconds",
};

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * Parses an `AS_CLIENT_LIFETIMES` value against the client ids `AS_CLIENTS` registers. Pure: it
 * reads no environment, so a renderer can check a value before it is deployed.
 *
 * Unset or empty yields `{}`. Anything else that is not a fully valid map throws an `Error` naming
 * the variable and, where there is one, the client and field at fault. Messages never echo a
 * configured value.
 */
export function parseClientLifetimes(
  raw: string | undefined,
  registeredClientIds: readonly string[],
): ClientLifetimeMap {
  if (!raw) {
    return {};
  }

  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    throw new Error("AS_CLIENT_LIFETIMES must be JSON {clientId: {field: seconds}}");
  }
  if (!isPlainObject(parsed)) {
    throw new Error("AS_CLIENT_LIFETIMES must be JSON {clientId: {field: seconds}}");
  }

  const registered = new Set(registeredClientIds);
  // Null prototype: a client id is operator text, and `__proto__` must stay an ordinary key.
  const out: Record<string, ClientLifetimes> = Object.create(null);
  for (const [clientId, entry] of Object.entries(parsed)) {
    if (!registered.has(clientId)) {
      throw new Error(
        `AS_CLIENT_LIFETIMES names client ${JSON.stringify(clientId)}, which AS_CLIENTS does not register`,
      );
    }
    if (!isPlainObject(entry)) {
      throw new Error(
        `AS_CLIENT_LIFETIMES entry for client ${JSON.stringify(clientId)} must be an object`,
      );
    }
    const lifetimes: ClientLifetimes = {};
    for (const [field, value] of Object.entries(entry)) {
      if (!Object.hasOwn(FIELDS, field)) {
        throw new Error(
          `AS_CLIENT_LIFETIMES entry for client ${JSON.stringify(clientId)} has unknown field ` +
            `${JSON.stringify(field)}; allowed: ${Object.keys(FIELDS).join(", ")}`,
        );
      }
      if (
        typeof value !== "number" ||
        !Number.isSafeInteger(value) ||
        value <= 0 ||
        value > MAX_LIFETIME_SECONDS
      ) {
        throw new Error(
          `AS_CLIENT_LIFETIMES ${field} for client ${JSON.stringify(clientId)} must be a whole ` +
            `number of seconds from 1 to ${MAX_LIFETIME_SECONDS}`,
        );
      }
      lifetimes[FIELDS[field] as keyof ClientLifetimes] = value;
    }
    out[clientId] = lifetimes;
  }
  return out;
}

/**
 * Reads and validates `AS_CLIENT_LIFETIMES` from the environment. Throws as `parseClientLifetimes`.
 *
 * `AS_CLIENTS` is read only when there is something to check against it, so with this variable
 * unset the token endpoint depends on `AS_CLIENTS` no more than it otherwise does: a malformed
 * allowlist stops new logins at authorize and leaves live sessions refreshing.
 */
export function loadClientLifetimes(): ClientLifetimeMap {
  const raw = optionalEnv("AS_CLIENT_LIFETIMES");
  if (!raw) {
    return {};
  }
  return parseClientLifetimes(raw, Object.keys(loadClientRegistry()));
}
