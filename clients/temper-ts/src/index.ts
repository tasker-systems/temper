/**
 * The TypeScript client for the Temper knowledge base API. Sibling of `temper-rb` and
 * `temper-py`; the three are pinned to the same wire contracts.
 */

export {
  Ambient,
  BearerToken,
  ClientCredentials,
  type ClientCredentialsOptions,
  type Credentials,
  isAmbient,
  TokenMintError,
  type TokenResult,
} from "./credentials.js";
export { credentialsFromEnv, type CredentialsFromEnv, type EnvSource } from "./credentials-from-env.js";

/**
 * The wire contract, generated from the repo-root `openapi.json` — itself a product of the Axum
 * router. NEVER hand-edited: `cargo make openapi` regenerates it, and `openapi-ts-drift` (in
 * `cargo make check`, and in CI) fails if the committed copy has fallen behind the contract.
 *
 * Public from day one on purpose. temper-ui types its API surface from ts-rs today, and 103 of
 * those 133 types are ALSO OpenAPI schemas — two TypeScript renderings of the same Rust structs.
 * The exit is temper-ui importing these instead; an export it cannot reach would not be a
 * direction, only an intention.
 */
export type { components, operations, paths } from "./generated/schema.js";

export { createAuthedFetch, type AuthedFetchOptions, type FetchLike } from "./auth-fetch.js";
export { createTemperClient, type TemperClientOptions } from "./client.js";
export { retryAfter } from "./rate-limit.js";
export { isLoopback, requireEndpoint } from "./validate.js";

/**
 * The package version, equal to `package.json`'s. The steward logs it on every dispatch tick
 * (`agent/schedules/steward.ts`), which is how production logs confirm the deployed bundle resolved
 * its `file:` dependency on this package — a `file:` dep that silently failed to bundle is exactly
 * the failure the log line exists to catch.
 */
export { TEMPER_TS_VERSION } from "./version.js";
