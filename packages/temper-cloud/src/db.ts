import { type NeonQueryFunction, neon, neonConfig } from "@neondatabase/serverless";
import { traceDb } from "./tracing.js";

/**
 * Ceiling on one database statement, from sending it to reading the last of its answer. A statement
 * that passes it fails as a lost connection does.
 *
 * Seven seconds is as long as the refresh grant allows. A rotation whose answer is lost may still have
 * been made, and a client that waits `ROTATION_RETRY_AFTER_SECONDS` (`./oauth/endpoints.ts`, which also
 * says when this does not hold) then usually returns inside the replay grace window, so that its retry
 * is not recorded as a replay. The limit is also well above what Neon needs to wake an idle database,
 * usually a few hundred milliseconds, and below the 10 s for which the website waits for a token.
 *
 * Giving up does not undo a statement. It may have been made, or be made later, so a caller treats a
 * failure as "not known", and none sends the statement again by itself.
 */
export const DB_CALL_LIMIT_MS = 7_000;

// Set here because the driver calls it once per statement. A signal among a client's own options would
// start counting when the client is made, and fail every statement after the limit. A redirect is
// refused, since the request carries the database credentials.
neonConfig.fetchFunction = (url: string, init: RequestInit): Promise<Response> =>
  fetch(url, { ...init, redirect: "error", signal: AbortSignal.timeout(DB_CALL_LIMIT_MS) });

export function getDb(): NeonQueryFunction<false, false> {
  const databaseUrl = process.env.DATABASE_URL;
  if (!databaseUrl) {
    throw new Error("DATABASE_URL environment variable is required");
  }
  return traceDb(neon(databaseUrl));
}

export type NeonClient = NeonQueryFunction<false, false>;
