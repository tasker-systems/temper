/**
 * The one module in this package that reads an environment variable, and only when a caller calls
 * `credentialsFromEnv`. No other module in the package calls it (the package root only re-exports
 * it); the client and the credential classes take their credential as an argument. Kept in a file of its own so the SDK env-read audit
 * (`.github/scripts/audit-sdk-env-reads.sh`) can name exactly this file as the exception.
 */

import { Ambient, BearerToken, ClientCredentials, type Credentials } from "./credentials.js";

/** What `credentialsFromEnv` read: the credential, and the device id that travels with it. */
export interface CredentialsFromEnv {
  readonly credentials: Credentials | Ambient;
  /** `TEMPER_DEVICE_ID`, or `undefined` when it is unset. The helper never mints one. */
  readonly deviceId: string | undefined;
}

/** An environment mapping as `process.env` shapes it. */
export type EnvSource = Readonly<Record<string, string | undefined>>;

const MACHINE_REQUIRED = ["TEMPER_M2M_CLIENT_ID", "TEMPER_M2M_CLIENT_SECRET", "TEMPER_M2M_TOKEN_URL"] as const;
const MACHINE_ALL = [...MACHINE_REQUIRED, "TEMPER_M2M_AUDIENCE"] as const;

/**
 * The headless machine-credential contract, read from an environment mapping. Opt-in: it is the
 * only code in this package that reads an environment variable, it reads only when called, and
 * nothing else in the package calls it. `createTemperClient` and the credential classes never look
 * at the environment, so a credential passed to them explicitly is the one used.
 *
 * In order, each refusal a `TypeError` that names variables and never a token or secret value:
 *
 *   1. `TEMPER_AUTH` set: only `ambient` is accepted, and only with no `TEMPER_TOKEN` and no
 *      `TEMPER_M2M_*` beside it (two custody claims). Another value is echoed only when it is
 *      shaped like a mode name, the CLI's `looks_like_a_mode_name`; anything else may be a secret
 *      pasted into the wrong variable, and is withheld.
 *   2. Any `TEMPER_M2M_*` set: the client id, secret and token URL are required together, and
 *      every missing one is named. With `TEMPER_TOKEN` also set it is refused. Otherwise a
 *      `ClientCredentials`, with `TEMPER_M2M_AUDIENCE` as its audience when that is set.
 *   3. `TEMPER_TOKEN` set: a `BearerToken`.
 *   4. Nothing set: refused, never a missing credential.
 *
 * An empty string is unset, everywhere. A value that is not well-formed text (a lone UTF-16
 * surrogate, or not a string at all) is refused rather than read as unset, because unset falls
 * through to the next rule — the one outcome a misconfiguration must not reach.
 *
 * `env` defaults to the process environment, read at the call and not at import, and to an empty
 * one where there is no `process` (a browser).
 */
export function credentialsFromEnv(env: EnvSource = processEnv()): CredentialsFromEnv {
  const read = (name: string): string | undefined => readEnvVar(env, name);

  const deviceId = read("TEMPER_DEVICE_ID");
  const token = read("TEMPER_TOKEN");
  const machineSet = MACHINE_ALL.filter((name) => read(name) !== undefined);

  const mode = read("TEMPER_AUTH");
  if (mode !== undefined) {
    if (mode !== "ambient") {
      const shown = looksLikeAModeName(mode) ? JSON.stringify(mode) : "<withheld: not a mode name>";
      throw new TypeError(
        `TEMPER_AUTH=${shown} is not a credential mode: the one value is \`ambient\`; ` +
          "unset it to choose a credential from TEMPER_M2M_* or TEMPER_TOKEN",
      );
    }
    const claims = [...(token === undefined ? [] : ["TEMPER_TOKEN"]), ...machineSet];
    if (claims.length > 0) {
      throw new TypeError(
        `TEMPER_AUTH=ambient and ${claims.join(", ")} are both set: two custody claims. ` +
          "Ambient means no credential is in this process; unset one",
      );
    }
    return Object.freeze({ credentials: new Ambient(), deviceId });
  }

  if (machineSet.length > 0) {
    const missing = MACHINE_REQUIRED.filter((name) => read(name) === undefined);
    if (missing.length > 0) {
      throw new TypeError(
        `TEMPER_M2M_* is partly set: ${missing.join(", ")} ${missing.length === 1 ? "is" : "are"} missing. ` +
          "A machine credential needs its client id, client secret and token URL together",
      );
    }
    if (token !== undefined) {
      throw new TypeError("TEMPER_M2M_* and TEMPER_TOKEN are both set: two custody claims; unset one");
    }
    let credentials: ClientCredentials;
    try {
      credentials = new ClientCredentials({
        tokenUrl: read("TEMPER_M2M_TOKEN_URL") as string,
        clientId: read("TEMPER_M2M_CLIENT_ID") as string,
        clientSecret: read("TEMPER_M2M_CLIENT_SECRET") as string,
        audience: read("TEMPER_M2M_AUDIENCE"),
      });
    } catch (err) {
      throw constructorRefusal(err);
    }
    return Object.freeze({ credentials, deviceId });
  }

  if (token !== undefined) {
    return Object.freeze({ credentials: new BearerToken(token), deviceId });
  }

  throw new TypeError(
    "no Temper credential in the environment: set TEMPER_M2M_CLIENT_ID, TEMPER_M2M_CLIENT_SECRET " +
      "and TEMPER_M2M_TOKEN_URL, or TEMPER_TOKEN, or TEMPER_AUTH=ambient",
  );
}

/** Each `ClientCredentials` option, and the variable that carried it. */
const OPTION_VARIABLES: Readonly<Record<string, string>> = {
  tokenUrl: "TEMPER_M2M_TOKEN_URL",
  clientId: "TEMPER_M2M_CLIENT_ID",
  clientSecret: "TEMPER_M2M_CLIENT_SECRET",
  audience: "TEMPER_M2M_AUDIENCE",
};

/**
 * The constructor refusals this helper knows, each recognised by its whole tail (the text after the
 * option name) and restated by a sentence of the helper's own. Matching is exact, so a message that
 * gains anything, a quoted value included, is no longer recognised and gets the generic text.
 */
const KNOWN_REFUSALS: ReadonlyArray<{ tail: string; restate: (variable: string) => string }> = [
  { tail: "must be a non-empty string", restate: (v) => `${v} must be a non-empty string` },
  {
    tail: "must not contain whitespace or control characters",
    restate: (v) => `${v} must not contain whitespace or control characters`,
  },
  { tail: "is not a parseable URL", restate: (v) => `${v} is not a parseable URL` },
  { tail: "must be an absolute http(s) URL", restate: (v) => `${v} must be an absolute http(s) URL` },
  {
    tail: "must not carry userinfo (user:password@); pass credentials to ClientCredentials or BearerToken instead",
    restate: (v) =>
      `${v} must not carry userinfo (user:password@); the client id and secret belong in ` +
      "TEMPER_M2M_CLIENT_ID and TEMPER_M2M_CLIENT_SECRET",
  },
  {
    tail: "must be an origin (optionally with a path prefix), not a URL with a query or fragment",
    restate: (v) => `${v} must not carry a query or a fragment`,
  },
  {
    tail:
      "is plaintext http to a non-loopback host, which would put the bearer token and client_secret " +
      "on the wire in the clear; use https, or pass allowInsecureHttp: true to accept that deliberately",
    restate: (v) => `${v} must be an https URL; plaintext http is accepted only to a loopback host`,
  },
];

const GENERIC_REFUSAL = "TEMPER_M2M_* could not build a client-credentials strategy";

/**
 * A `ClientCredentials` constructor refusal, restated in terms of the variable that carried the
 * refused value. Exported for its tests; the package root does not re-export it.
 *
 * Only a known refusal is restated, by a sentence the helper owns: nothing of the constructor's
 * text reaches the caller, so a constructor message that someday quoted a value could not leak it
 * through here. Anything unrecognised gets the generic text. The plaintext-http and userinfo
 * sentences also drop the constructor's advice, which names arguments (an insecure-http opt-out,
 * passing credentials directly) this helper does not take.
 *
 * The original error is NOT kept as `cause`. Under node, `util.inspect` (and so `console.log`)
 * prints a cause with its message, as does `JSON.stringify` with an own-property-names replacer, so
 * a cause would carry the constructor's text, value and all, past the restatement.
 */
export function constructorRefusal(err: unknown): TypeError {
  const message = err instanceof Error ? err.message : "";
  for (const [option, variable] of Object.entries(OPTION_VARIABLES)) {
    if (!message.startsWith(`${option} `)) {
      continue;
    }
    const tail = message.slice(option.length + 1);
    const known = KNOWN_REFUSALS.find((refusal) => refusal.tail === tail);
    return new TypeError(known === undefined ? GENERIC_REFUSAL : known.restate(variable));
  }
  return new TypeError(GENERIC_REFUSAL);
}

function processEnv(): EnvSource {
  return (globalThis as { process?: { env?: EnvSource } }).process?.env ?? {};
}

/** A lone high surrogate, or a low surrogate with no high one before it. */
const LONE_SURROGATE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/;

/** `undefined` when unset or empty; refused when present but not well-formed text. */
function readEnvVar(env: EnvSource, name: string): string | undefined {
  const value: unknown = env[name];
  if (value === undefined || value === "") {
    return undefined;
  }
  if (typeof value !== "string" || LONE_SURROGATE.test(value)) {
    throw new TypeError(`${name} is set but is not valid text; fix or unset it`);
  }
  return value;
}

/**
 * Short and shaped like an identifier, so safe to echo in a refusal: the CLI's
 * `looks_like_a_mode_name` (`temper-client`'s `auth` module).
 */
function looksLikeAModeName(value: string): boolean {
  return value.length <= 32 && /^[a-z0-9_-]+$/.test(value);
}
