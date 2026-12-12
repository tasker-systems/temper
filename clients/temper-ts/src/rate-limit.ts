/**
 * The largest wait read, in seconds: `Number.MAX_SAFE_INTEGER` (2^53 - 1), the largest integer a
 * number holds exactly. temper-py and temper-rb share the bound, and a larger value names no wait in
 * each.
 */
const MAX_RETRY_AFTER_SECONDS = Number.MAX_SAFE_INTEGER;

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const MONTH = `(${MONTHS.join("|")})`;
const CLOCK = "(\\d{2}):(\\d{2}):(\\d{2})";
const IMF_FIXDATE = new RegExp(`^(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun), (\\d{2}) ${MONTH} (\\d{4}) ${CLOCK} GMT$`);
const RFC850_DATE = new RegExp(
  `^(?:Monday|Tuesday|Wednesday|Thursday|Friday|Saturday|Sunday), (\\d{2})-${MONTH}-(\\d{2}) ${CLOCK} GMT$`,
);
const ASCTIME_DATE = new RegExp(`^(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun) ${MONTH} ( \\d|\\d{2}) ${CLOCK} (\\d{4})$`);
const DAYS_IN_MONTH = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

/**
 * The wait, in whole seconds, a 429's `Retry-After` named; `undefined` when the response is not a
 * 429 or named no wait.
 *
 * This package never re-sends a 429, read or write: sent again inside the server's `Retry-After`, a
 * request meets the same refusal. The 429 comes back in `response`, as any other answer does, and
 * this reads its wait. RFC 9110 allows delay-seconds, which temper's server sends, or an HTTP-date
 * in any of its three forms (IMF-fixdate, RFC 850, asctime), which an intermediary may send and
 * which counts down from now (a part-second rounds up, a date already past is `0`). Anything else
 * names no wait: a negative or fractional number, prose, a date that is not an HTTP-date or not a
 * calendar date, delay-seconds over `Number.MAX_SAFE_INTEGER`, and a missing header, which a 429
 * from in front of the API (an edge limit, a proxy) may carry. Send the request again no sooner than
 * this many seconds from now. The value is the server's, or an intermediary's: a caller that waits on
 * it should hold it to a ceiling of its own (`setTimeout` fires at once past about 24.8 days).
 *
 * Branch on `response.status`, not on `error`: an edge or proxy 429 may carry an empty or non-JSON
 * body, so `error` may be a string. On temper's own per-principal budget refusal,
 * `error.error.code` is `"TOO_MANY_REQUESTS"`.
 */
export function retryAfter(response: Response): number | undefined {
  if (response.status !== 429) {
    return undefined;
  }
  const header = response.headers.get("Retry-After");
  if (header === null) {
    return undefined;
  }
  const value = trimSpacesAndTabs(header);
  if (/^\d+$/.test(value)) {
    const seconds = Number(value);
    return Number.isSafeInteger(seconds) && seconds <= MAX_RETRY_AFTER_SECONDS ? seconds : undefined;
  }
  const at = httpDate(value);
  return at === undefined ? undefined : Math.max(Math.ceil((at - Date.now()) / 1000), 0);
}

/**
 * RFC 9110's optional whitespace, spaces and tabs, off both ends; `trim()` would also take Unicode
 * whitespace. A scan from each end, so a long run of blanks costs linear time, where a trailing
 * `/[ \t]+$/` can backtrack quadratically on a run followed by anything else.
 */
function trimSpacesAndTabs(value: string): string {
  const blank = (c: string | undefined) => c === " " || c === "\t";
  let start = 0;
  let end = value.length;
  while (start < end && blank(value[start])) {
    start += 1;
  }
  while (end > start && blank(value[end - 1])) {
    end -= 1;
  }
  return value.slice(start, end);
}

/** An HTTP-date as epoch milliseconds: IMF-fixdate, RFC 850 or asctime, and a real calendar date. */
function httpDate(value: string): number | undefined {
  const fields = dateFields(value);
  if (fields === undefined) {
    return undefined;
  }
  const [year, month, day, hour, minute, second] = fields;
  // A second of 60 is a leap second, which counts as the next minute's first.
  if (year < 1 || day < 1 || day > daysInMonth(year, month) || hour > 23 || minute > 59 || second > 60) {
    return undefined;
  }
  // setUTCFullYear, not Date.UTC, which reads a year below 100 as 19xx.
  const at = new Date(0);
  at.setUTCFullYear(year, month, day);
  at.setUTCHours(hour, minute, 0, 0);
  return at.getTime() + second * 1000;
}

type DateFields = [year: number, month: number, day: number, hour: number, minute: number, second: number];

/** The fields of whichever HTTP-date form `value` matches, with `month` counted from 0. */
function dateFields(value: string): DateFields | undefined {
  const imf = IMF_FIXDATE.exec(value);
  if (imf) {
    const [, day, month, year, hour, minute, second] = imf;
    return fieldsOf(Number(year), month, day, hour, minute, second);
  }
  const rfc850 = RFC850_DATE.exec(value);
  if (rfc850) {
    const [, day, month, twoDigit, hour, minute, second] = rfc850;
    // A two-digit year below 50 is 20xx, and 19xx otherwise, as Ruby's Time.httpdate reads it.
    const year = Number(twoDigit);
    return fieldsOf(year + (year < 50 ? 2000 : 1900), month, day, hour, minute, second);
  }
  const asctime = ASCTIME_DATE.exec(value);
  if (asctime) {
    const [, month, day, hour, minute, second, year] = asctime;
    return fieldsOf(Number(year), month, day, hour, minute, second);
  }
  return undefined;
}

function fieldsOf(
  year: number,
  month?: string,
  day?: string,
  hour?: string,
  minute?: string,
  second?: string,
): DateFields {
  return [year, MONTHS.indexOf(month ?? ""), Number(day?.trim()), Number(hour), Number(minute), Number(second)];
}

function daysInMonth(year: number, month: number): number {
  const leap = (year % 4 === 0 && year % 100 !== 0) || year % 400 === 0;
  return month === 1 && leap ? 29 : (DAYS_IN_MONTH[month] as number);
}
