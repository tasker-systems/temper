/**
 * Shared environment-variable access for the OAuth Authorization Server modules.
 */

/**
 * Read an environment variable without its surrounding whitespace, or `undefined` when it is unset,
 * empty or only whitespace.
 *
 * Every variable these modules read goes through here or `requireEnv`. The Rust surfaces read the
 * variables they share with this server the same way (`parse_auth_config` and `shared_secret` in
 * `crates/temper-auth/src/config.rs`, `DiscoveryConfig` in `crates/temper-mcp-server`), so a value
 * pasted with a trailing newline means one thing on both sides. The one exception is
 * `AUTH_PROVIDER_NAME`, which `ApiConfig` reads as written because stored links carry its value.
 * Trimmed here, a padded one would pass for the connector's provider tag while the API resolved
 * subjects under another name, so `servableConnector` refuses it (`hasSurroundingWhitespace`).
 */
export function optionalEnv(name: string): string | undefined {
  return process.env[name]?.trim() || undefined;
}

/** Whether a variable's value as written differs from the one `optionalEnv` trims it to. */
export function hasSurroundingWhitespace(name: string): boolean {
  const written = process.env[name];
  return written !== undefined && written !== written.trim();
}

/** `optionalEnv` for a required variable: throws, naming it, when there is no value. */
export function requireEnv(name: string): string {
  const value = optionalEnv(name);
  if (!value) {
    throw new Error(`Missing required environment variable: ${name}`);
  }
  return value;
}

/**
 * True when this instance runs its own authorization server — the mode that backs
 * SAML SSO and temper-issued machine credentials. False when an external IdP
 * (Auth0, Okta) fronts it.
 *
 * `AS_ISSUER`'s presence is the mode signal, and this is the name for reading it.
 * The Rust surfaces parse the same signal once into `AuthMode`
 * (`crates/temper-services/src/auth_config.rs`) so temper-api and temper-mcp
 * cannot drift; this is that name on the TypeScript side, so the OAuth entry
 * points cannot drift from each other either.
 */
export function isTemperAsMode(): boolean {
  return optionalEnv("AS_ISSUER") !== undefined;
}

/**
 * The absolute URL of `path` on this authorization server's issuer: the origin the upstream provider
 * returns the browser to, and so the one a cookie has to be set on to come back with it.
 */
export function issuerUrl(path: string): string {
  return `${requireEnv("AS_ISSUER").replace(/\/+$/, "")}${path}`;
}

/**
 * The RFC 8707 resource indicators this authorization server serves tokens for: the instance
 * audience (AS_AUDIENCE) and, when configured, the MCP surface's own resource indicator
 * (MCP_AUDIENCE). Unset/empty MCP_AUDIENCE collapses the set to the one instance audience —
 * the exact fallback every consumer of this set resolves identically.
 *
 * The one home for this set because three readers must not drift: `/oauth/authorize` validates a
 * requested `resource` against it fail-closed, the PRM advertises the MCP member of it, and
 * `storeRefreshToken` refuses to persist a chain audience outside it (the write-time check that
 * keeps an audience minted at chain start the same one every rotation hands back). The Rust
 * counterpart is `AuthConfig`'s resolved audience pair (crates/temper-services/src/auth_config.rs).
 */
export function servedAudiences(): string[] {
  const asAudience = requireEnv("AS_AUDIENCE");
  const mcpAudience = optionalEnv("MCP_AUDIENCE") ?? asAudience;
  return mcpAudience === asAudience ? [asAudience] : [asAudience, mcpAudience];
}
