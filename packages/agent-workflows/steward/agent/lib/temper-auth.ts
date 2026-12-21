import { getToken } from "@vercel/connect";
import {
  BearerToken,
  ClientCredentials,
  isLoopback,
  requireEndpoint,
  type Credentials,
  type TokenResult,
} from "@tasker-systems/temper-ts";

import { fetchWithRetry, type RetryOptions } from "./fetch-retry.js";

/**
 * Machine-identity auth for reaching temper, shared by the MCP connection AND the code schedules so
 * the two can never drift on how they authenticate (they did: the schedules used a Connect-first
 * `temperToken()` while the connection used M2M-first `mintM2mToken`, and on the Auth0-fronted prod
 * instance the Connect connector has no M2M app behind it — so the schedules' REST fetches silently
 * failed while the MCP connection worked).
 *
 * The MINT itself lives in `temper-ts` (`ClientCredentials`), shared with the Ruby gem's
 * `Temper::Credentials` by way of one wire contract (tests/contracts/m2m-token-request.json). What
 * stays here is what is genuinely deployment-specific: the per-principal env names, and the Vercel
 * Connect / static token strategies — eve and Vercel concepts with no business in a general-purpose
 * client.
 *
 * Ordering is **machine-identity-first**, identical to what the connection declares:
 *   1. any `TEMPER_M2M_*` variable present → mint the agent's own token via the OAuth
 *      `client_credentials` grant, with the client id, secret and token URL required together: a partial
 *      set is refused, never skipped past to the next strategy (see [`selectCredentials`]). This is the production path, and it works against BOTH issuers a temper instance can be
 *      fronted by: an external IdP (`temper admin machine provision`, audience required) and temper's
 *      own AS (`temper admin machine issue`, a `tmpr_` client id, audience omitted).
 *   2. else `TEMPER_CONNECT_CONNECTOR` → a Vercel Connect app token (instances where that works).
 *   3. else `TEMPER_TOKEN` (the already-OAuth-obtained token that drives `eve dev`).
 *
 * Since Set 5 this file serves **two principals**, not one. The strategy ordering above is shared;
 * the env NAMES it reads are a parameter ([`CredentialEnv`]), because the citation auditor must
 * authenticate as its own registered machine client. See [`AUDITOR_CREDENTIALS`] for why that is a
 * hard requirement rather than hygiene, and why the auditor has no Connect branch.
 */

/**
 * Which env names one PRINCIPAL's credential is read from.
 *
 * Set 5 made this a parameter rather than a set of hardcoded names, because the citation auditor
 * must authenticate as a **second, separate machine principal** — never the steward's. One
 * credential is one `emitter_entity_id`, so a shared client would leave the ledger unable to tell an
 * audit from the citation it audits, collapsing "assessed by another party" into "asserted by the
 * same party wearing a different label" (spec §5.2; `docs/auth/machine-token-contract.md` §C).
 *
 * `connector` is optional and is the reason this is a shape rather than a prefix string: the
 * auditor has NO Vercel Connect branch. The Connect connector is per-deployment, not per-principal,
 * so an auditor falling back to it would authenticate as the deployment — i.e. as the steward — which
 * is exactly the collapse above, arriving silently through a fallback nobody chose.
 */
export interface CredentialEnv {
  clientId: string;
  clientSecret: string;
  tokenUrl: string;
  audience: string;
  /** Omitted for principals that must never fall back to a deployment-scoped identity. */
  connector?: string;
  staticToken: string;
}

/** The steward's credential env — the names that existed before Set 5, unchanged. */
export const STEWARD_CREDENTIALS: CredentialEnv = {
  clientId: "TEMPER_M2M_CLIENT_ID",
  clientSecret: "TEMPER_M2M_CLIENT_SECRET",
  tokenUrl: "TEMPER_M2M_TOKEN_URL",
  audience: "TEMPER_M2M_AUDIENCE",
  connector: "TEMPER_CONNECT_CONNECTOR",
  staticToken: "TEMPER_TOKEN",
};

/**
 * The citation auditor's credential env — a wholly disjoint name set, so there is no value of the
 * steward's env that can ever authenticate the auditor and no way to "forget" to configure it. With
 * no `TEMPER_AUDITOR_M2M_*` variable and no `TEMPER_AUDITOR_TOKEN`, the auditor has no credential:
 * its tick skips ([`credentialConfigured`]), and its connection and fetch throw rather than quietly
 * borrowing the steward's.
 */
export const AUDITOR_CREDENTIALS: CredentialEnv = {
  clientId: "TEMPER_AUDITOR_M2M_CLIENT_ID",
  clientSecret: "TEMPER_AUDITOR_M2M_CLIENT_SECRET",
  tokenUrl: "TEMPER_AUDITOR_M2M_TOKEN_URL",
  audience: "TEMPER_AUDITOR_M2M_AUDIENCE",
  staticToken: "TEMPER_AUDITOR_TOKEN",
};

/**
 * Is a credential for this principal configured on this deployment AT ALL?
 *
 * **"Not configured" and "configured but broken" are different states and must stay
 * distinguishable.** [`build`] throws on both — correctly, because the alternative is borrowing
 * another principal's identity — but a caller that can meaningfully *skip* needs to tell them
 * apart. This answers only the first question; it never relaxes the second.
 *
 * Deliberately derived from the same [`CredentialEnv`] `build` reads, and in the same order, so the
 * two cannot drift on what "configured" means. A partially-configured principal (any variable of its
 * machine set present, another absent) reads as **configured** here and then throws in `build` — which is the point: that
 * is a misconfiguration, not an absence, and it must be loud.
 *
 * Empty-string env vars count as absent, matching [`requireEnv`] and `build`'s own truthiness
 * checks — Vercel surfaces a declared-but-empty variable as `""`, not `undefined`.
 */
export function credentialConfigured(names: CredentialEnv = STEWARD_CREDENTIALS, env: EnvSource = process.env): boolean {
  const connector = names.connector ? env[names.connector] : undefined;
  return Boolean(machineCredentialSelected(names, env) || connector || env[names.staticToken]);
}

/** An environment mapping as `process.env` shapes it. */
export type EnvSource = Readonly<Record<string, string | undefined>>;

/** This principal's machine-set variables that are set (non-empty), audience included. */
function machineVariablesSet(names: CredentialEnv, env: EnvSource): string[] {
  return [names.clientId, names.clientSecret, names.tokenUrl, names.audience].filter((name) => Boolean(env[name]));
}

/**
 * Whether this principal's env selects the client-credentials mint: ANY variable of its machine set,
 * not the client id alone. The MCP connections choose their `auth` by this too, so a partial set
 * reaches the mint and its refusal rather than falling through to Connect or the static token.
 */
export function machineCredentialSelected(
  names: CredentialEnv = STEWARD_CREDENTIALS,
  env: EnvSource = process.env,
): boolean {
  return machineVariablesSet(names, env).length > 0;
}

/** One cached credential per principal, keyed by its client-id env name. */
const cache = new Map<string, Credentials>();

/**
 * `<PREFIX>_AUDIENCE` is read but NOT required. Auth0 demands an audience; temper's own AS ignores
 * a request-supplied one entirely and mints with its server-side `AS_AUDIENCE`. So a temper-issued
 * (`tmpr_`) credential must be able to omit it — requiring it here is precisely what made this agent
 * unable to consume one.
 */
function credentials(names: CredentialEnv = STEWARD_CREDENTIALS): Credentials {
  const hit = cache.get(names.clientId);
  if (hit !== undefined) {
    return hit;
  }

  const built = build(names);
  cache.set(names.clientId, built);
  return built;
}

/**
 * Every strategy [`build`] selects, wrapped so no consumer of [`credentials`] — `fetchAs`,
 * [`temperToken`], the eve `getToken`s — can be handed a token that is not a non-empty string.
 */
function build(names: CredentialEnv): Credentials {
  const { strategy, source } = selectCredentials(names);
  return refusingUnusableTokens(strategy, source);
}

/**
 * The strategy this principal's env selects, and the name of its source for a refusal.
 *
 * Any variable of the machine set present selects the mint, and then the client id, secret and token
 * URL are all required: a missing one is refused, naming every missing variable and never a value.
 * Keying on the client id alone let a secret or token URL set without it be silently ignored, so a
 * deployment that meant to run as its own machine principal authenticated through Connect or a static
 * token instead. The precedence after that is unchanged: Connect (steward only), then the static token.
 */
export function selectCredentials(
  names: CredentialEnv,
  env: EnvSource = process.env,
): { strategy: Credentials; source: string } {
  const set = machineVariablesSet(names, env);
  if (set.length > 0) {
    const missing = [names.clientId, names.clientSecret, names.tokenUrl].filter((name) => !env[name]);
    if (missing.length > 0) {
      throw new Error(
        `${missing.join(", ")} ${missing.length === 1 ? "is" : "are"} missing while ` +
          `${set.join(", ")} ${set.length === 1 ? "is" : "are"} set: a machine credential needs its client ` +
          "id, client secret and token URL together, and a partial one is refused rather than skipped",
      );
    }
    return {
      source: `${names.clientId} (client-credentials mint)`,
      strategy: new ClientCredentials({
        tokenUrl: requireEnv(names.tokenUrl, env),
        clientId: requireEnv(names.clientId, env),
        clientSecret: requireEnv(names.clientSecret, env),
        audience: env[names.audience] || undefined,
      }),
    };
  }

  const connector = names.connector ? env[names.connector] : undefined;
  if (names.connector && connector) {
    return {
      source: connectSource(names.connector),
      strategy: {
        // Connect can hand out a fresh app token on demand, so a 401 IS worth one retry here.
        canRefresh: true,
        token: () => getToken(connector, { subject: { type: "app" } }),
        tokenResult: async () => ({
          token: await getToken(connector, { subject: { type: "app" } }),
          expiresAt: Number.POSITIVE_INFINITY,
        }),
        refresh: async () => ({
          token: await getToken(connector, { subject: { type: "app" } }),
          expiresAt: Number.POSITIVE_INFINITY,
        }),
      },
    };
  }

  return { source: names.staticToken, strategy: new BearerToken(requireEnv(names.staticToken, env)) };
}

/**
 * How a refusal names a Vercel Connect source: the env variable that selected it, never the
 * connector it holds. Shared with the MCP connection's own Connect branch.
 */
export function connectSource(envName: string): string {
  return `${envName} (Vercel Connect app token)`;
}

/**
 * The token a source handed over, or a refusal before any request leaves. A source that resolves
 * to "", undefined or null has failed to authenticate, and sending the request anyway puts
 * "Bearer", "Bearer undefined" or "Bearer null" on the wire. `Credentials` promises a string, but
 * nothing checks that at run time: Vercel Connect's `getToken` checks that its token is a string
 * and not that it is non-empty, and the Connect strategy here is a plain object.
 *
 * The same refusal temper-ts's `createAuthedFetch` makes: a TypeError naming the source and the
 * shape of what came back, never the value, which may be a secret or stringify to one.
 */
export function requireToken(token: unknown, source: string): string {
  if (typeof token !== "string" || token === "") {
    const shape =
      token === "" ? "an empty string" : token === null ? "null" : Array.isArray(token) ? "an array" : typeof token;
    throw new TypeError(
      `token source ${source} must resolve to a non-empty string, got ${shape}; no request is sent without a token`,
    );
  }
  return token;
}

/** [`requireToken`] over an eve-shaped `getToken`, for a connection's `auth`. */
export function requiringToken<I, R extends { token: string }>(
  getTokenFn: (input: I) => Promise<R>,
  source: string,
): (input: I) => Promise<R> {
  return async (input) => {
    const result = await getTokenFn(input);
    requireToken(result.token, source);
    return result;
  };
}

function refusingUnusableTokens(inner: Credentials, source: string): Credentials {
  const checked = async (pending: Promise<TokenResult>): Promise<TokenResult> => {
    const result = await pending;
    requireToken(result.token, source);
    return result;
  };
  return {
    canRefresh: inner.canRefresh,
    token: async () => requireToken(await inner.token(), source),
    tokenResult: () => checked(inner.tokenResult()),
    refresh: () => checked(inner.refresh()),
  };
}

/**
 * The token + its ABSOLUTE expiry, handed straight to eve's `auth.getToken` by the MCP connection so
 * eve can refresh ahead of a 401. Name and shape are load-bearing — `connections/temper.ts` passes
 * this function itself as `getToken`.
 */
export async function mintM2mToken(): Promise<TokenResult> {
  return credentials().tokenResult();
}

/**
 * The auditor's twin of [`mintM2mToken`], passed as `getToken` by the auditor subagent's own MCP
 * connection (`agent/subagents/auditor/connections/temper.ts`). Separate function rather than an
 * argument, for the same reason the connection is separate: eve's connection config takes a
 * zero-arg `getToken`, and a shared one would have to pick a principal from ambient state.
 */
export async function mintAuditorM2mToken(): Promise<TokenResult> {
  return credentials(AUDITOR_CREDENTIALS).tokenResult();
}

/** A bearer token string for imperative temper REST/MCP `fetch`es from the code schedules. */
export async function temperToken(): Promise<string> {
  return credentials().token();
}

/**
 * `fetch` against temper, authenticated, with the 5xx cold-start retry AND a single re-mint on 401.
 *
 * The 401 branch is the fix for a bug the Ruby port documented against this very file: a schedule
 * resolves ONE token and then holds it across N parallel fetches, so a token that dies mid-tick
 * takes the tick down with it and nothing recovers. Refresh-ahead-of-expiry cannot help — the token
 * was live when it was checked. Temper's AS mints 900-second tokens by default, which makes a tick
 * outliving its token ordinary rather than exotic.
 *
 * Exactly ONE re-mint: a 401 that survives a fresh token is a real authorization failure (a revoked
 * credential, missing reach), and retrying it forever would only bury the error.
 *
 * A strategy that CANNOT mint (`TEMPER_TOKEN` under `eve dev`) gets its 401 back untouched. Calling
 * `refresh()` on it would throw "BearerToken cannot refresh" — replacing temper's real answer, body
 * and all, with a message about the client's own plumbing, on the one path a human actually reads.
 */
export async function temperFetch(
  url: string,
  init: RequestInit,
  opts: RetryOptions = {},
): Promise<Response> {
  return fetchAs(STEWARD_CREDENTIALS, url, init, opts);
}

/**
 * [`temperFetch`] as the CITATION AUDITOR — same retry and re-mint behavior, a different principal.
 *
 * The auditor's dispatch tick must run under the auditor's own credential, not the steward's,
 * because `audit_drift_sweep` is principal-scoped: the queue it fills is exactly what that principal
 * can read, and it is the same principal the audit write gate will later evaluate. Sweeping as one
 * identity and writing as another would hand the session work it is about to be refused.
 */
export async function auditorFetch(
  url: string,
  init: RequestInit,
  opts: RetryOptions = {},
): Promise<Response> {
  return fetchAs(AUDITOR_CREDENTIALS, url, init, opts);
}

async function fetchAs(
  names: CredentialEnv,
  url: string,
  init: RequestInit,
  opts: RetryOptions,
): Promise<Response> {
  const creds = credentials(names);
  const headers = new Headers(init.headers);

  headers.set("authorization", `Bearer ${await creds.token()}`);
  const res = await fetchWithRetry(url, { ...init, headers }, opts);
  if (res.status !== 401 || !creds.canRefresh) {
    return res;
  }

  const refreshed = await creds.refresh();
  console.log(`[temper-auth] ${opts.label ?? url} returned 401; re-minted and retrying once`);
  headers.set("authorization", `Bearer ${refreshed.token}`);
  return fetchWithRetry(url, { ...init, headers }, opts);
}

export function requireEnv(name: string, env: EnvSource = process.env): string {
  const value = env[name];
  if (!value) {
    throw new Error(`${name} is required — this agent's targets/credentials are never hardcoded`);
  }
  return value;
}

/**
 * [`requireEnv`] for a URL this agent will put a credential on — `TEMPER_MCP_URL` (the connection's
 * M2M bearer) and `TEMPER_API_URL` (every `temperFetch`/`auditorFetch`). The value is env-chosen, so
 * nothing else stops an operator's `http://` from sending the bearer in the clear.
 *
 * Plaintext http is refused off loopback, naming the variable; loopback http (local dev) passes —
 * see `refusePlaintextOffLoopback`. The structural checks (parseable, no userinfo, no query) are
 * temper-ts's `requireEndpoint`, the same one `ClientCredentials` applies to the token URL. Its
 * `allowInsecureHttp` opt-out is deliberately not exposed — an env var that downgrades a server-side
 * credential path is the class `TEMPER_ALLOW_INSECURE_HTTP` was deleted for.
 * Returns the value as written, so callers' trailing-slash handling is unchanged.
 * `tests/endpoint-env.test.ts` holds every read of these variables to this function.
 */
export function requireEndpointEnv(name: string): string {
  const value = requireEnv(name);
  refusePlaintextOffLoopback(value, name);
  requireEndpoint(value, name);
  return value;
}

/**
 * The plaintext half of the check, owned here rather than left to `requireEndpoint` for two
 * reasons. Its refusal names the remedy this agent actually has (temper-ts's names an
 * `allowInsecureHttp` opt-out that is not exposed, and a `client_secret`). And it is stricter:
 * `*.localhost` and the fully-qualified `localhost.` are refused, because this runs on a server
 * runtime whose resolver may send either to DNS rather than pinning it to loopback — only
 * `localhost`, 127.0.0.0/8 and `[::1]` are known to stay on the machine. An unparseable value falls through to
 * `requireEndpoint`, which reports it.
 */
function refusePlaintextOffLoopback(value: string, name: string): void {
  let url: URL;
  try {
    url = new URL(value);
  } catch {
    return;
  }
  const host = url.hostname.toLowerCase();
  if (url.protocol === "http:" && (!isLoopback(host) || host.endsWith(".localhost") || host.endsWith("."))) {
    throw new TypeError(
      `${name} is plaintext http to a non-loopback host, which would put this agent's credentials ` +
        "on the wire in the clear; use https (http is accepted only for localhost, 127.0.0.0/8 and [::1])",
    );
  }
}
