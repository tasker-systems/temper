/** An IMF-fixdate, the one HTTP-date form RFC 9110 has senders generate. */
const HTTP_DATE = /^(Mon|Tue|Wed|Thu|Fri|Sat|Sun), \d{2} (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) \d{4} \d{2}:\d{2}:\d{2} GMT$/;

/**
 * The wait, in whole seconds, a 429's `Retry-After` named; `undefined` when the response is not a
 * 429 or named no wait.
 *
 * This package never re-sends a 429, read or write: sent again inside the server's `Retry-After`, a
 * request meets the same refusal. The 429 comes back in `response`, as any other answer does, and
 * this reads its wait. Both forms RFC 9110 allows are read: delay-seconds, which temper's server
 * sends, and an HTTP-date, which an intermediary may send and which counts down from now (a
 * part-second rounds up, a date already past is `0`). Anything else, such as a negative or
 * fractional number or prose, names no wait, and neither does a missing header, which a 429 from in
 * front of the API (an edge limit, a proxy) may carry. Send the request again no sooner than this
 * many seconds from now. The error body's `error.code` is `"TOO_MANY_REQUESTS"` when the refusal is
 * temper's own per-principal budget.
 */
export function retryAfter(response: Response): number | undefined {
  if (response.status !== 429) {
    return undefined;
  }
  const value = response.headers.get("Retry-After")?.trim();
  if (value === undefined) {
    return undefined;
  }
  if (/^\d+$/.test(value)) {
    return Number(value);
  }
  if (!HTTP_DATE.test(value)) {
    return undefined;
  }
  return Math.max(Math.ceil((Date.parse(value) - Date.now()) / 1000), 0);
}
