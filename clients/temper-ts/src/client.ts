import createClient, { type Client, defaultPathSerializer } from "openapi-fetch";

import { createAuthedFetch, type FetchLike } from "./auth-fetch.js";
import type { Ambient, Credentials } from "./credentials.js";
import { requireEndpoint } from "./validate.js";
import type { paths } from "./generated/schema.js";

export interface TemperClientOptions {
  /** The instance origin — e.g. `https://temperkb.io`. No trailing path. */
  baseUrl: string;
  /** A strategy holding a token, or `Ambient` when an egress proxy attaches the credential. */
  credentials: Credentials | Ambient;
  /** The fetch to wrap — compose here to keep a caller-specific retry. Default: global `fetch`. */
  fetch?: FetchLike;
  /**
   * Accept a plaintext `http` origin off the loopback interface, deliberately —
   * for a private network where TLS terminates elsewhere. Every request puts
   * the bearer token on this URL; see `requireEndpoint`.
   */
  allowInsecureHttp?: boolean;
}

/**
 * openapi-fetch's own path serializer, refusing any result that holds a `.` or `..` segment.
 *
 * `encodeURIComponent` leaves `.` alone, and encoding it would not help: the WHATWG URL parser
 * behind `fetch` reads `%2E%2E` as a dot segment too, so a `name` of `..` would reach the parent
 * route with the caller's token. No encoding survives the parse, so such a path is refused before a
 * request exists. The check runs on the SERIALIZED path, segment by segment and percent-decoded,
 * because that is what the parser sees: an array value `[".."]` serializes to `..` as surely as the
 * string does. Every other path is exactly what the default serializer produces.
 */
function refusingDotSegments(pathname: string, pathParams: Record<string, unknown>): string {
  const serialized = defaultPathSerializer(pathname, pathParams);
  for (const segment of serialized.split("/")) {
    let decoded = segment;
    try {
      decoded = decodeURIComponent(segment);
    } catch {
      // Not valid percent-encoding, so not a dot segment in disguise; judge it as written.
    }
    if (decoded === "." || decoded === "..") {
      throw new TypeError(
        `a path value makes ${pathname} into ${serialized}, whose \`${decoded}\` segment would address the parent route`,
      );
    }
  }
  return serialized;
}

/**
 * A fully typed client over every path in the contract.
 *
 * There are deliberately NO per-endpoint methods here. The gem hand-writes `Resources`,
 * `Contexts`, `CognitiveMaps` because Ruby has no type inference — someone must write
 * `create(title:, context:)` by hand. TypeScript infers: `createClient<paths>` types every path,
 * its params, and its responses PER STATUS, straight off the generated schema. A hand-written
 * `resources.create()` would be a second, worse spelling of something already correct — and a
 * place for the two to drift.
 *
 * HTTP errors are the contract's too — but ONLY those. `openapi-fetch` does not throw for a
 * status: it returns `{ data, error, response }` with `error` typed from the spec's own error
 * responses per status, so a 404 or a 422 is a value, not an exception, and no hand-written error
 * hierarchy (the gem's `errors.rb`, which exists because Faraday raises) belongs alongside it.
 *
 * What DOES throw is everything the contract never described. The authed fetch is the injected
 * fetch, and openapi-fetch rethrows whatever its fetch throws — there is no `onError` middleware
 * catching it. So a bad `clientSecret` throws `TokenMintError` before a request is ever sent, and
 * an unreachable host throws a network `TypeError`. Both are the client's own plumbing failing,
 * which is exactly the thing that has no per-status entry in the spec. Wrap the call in a `try`;
 * `if (error)` alone will not see them.
 */
export function createTemperClient(opts: TemperClientOptions): Client<paths> {
  // Checked here, once, before any request exists to carry the token — a
  // plaintext origin refused at creation rather than flagged per request.
  requireEndpoint(opts.baseUrl, "baseUrl", { allowInsecureHttp: opts.allowInsecureHttp });
  return createClient<paths>({
    baseUrl: opts.baseUrl,
    pathSerializer: refusingDotSegments,
    fetch: createAuthedFetch({
      credentials: opts.credentials,
      fetch: opts.fetch,
    }),
  });
}
