/**
 * The upstream OAuth errors (RFC 6749 §4.1.2.1) that say the provider failed, or refused how this
 * server asked, rather than turned the person away.
 */
const PROVIDER_FAILURES = new Set([
  "temporarily_unavailable",
  "server_error",
  "invalid_request",
  "invalid_scope",
  "unauthorized_client",
  "unsupported_response_type",
]);

/** Whether an `error` the provider sent the browser back with is the provider's failure. */
export function isProviderFailure(error: string): boolean {
  return PROVIDER_FAILURES.has(error);
}
