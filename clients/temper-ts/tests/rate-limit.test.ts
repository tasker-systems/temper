import { describe, expect, it } from "vitest";

import { createTemperClient } from "../src/client.js";
import { BearerToken } from "../src/credentials.js";
import { retryAfter } from "../src/index.js";

function refusal(headers: Record<string, string>, status = 429): Response {
  return new Response(JSON.stringify({ error: { code: "TOO_MANY_REQUESTS", message: "budget spent" } }), {
    status,
    headers: { "Content-Type": "application/json", ...headers },
  });
}

describe("a 429", () => {
  // Re-sent inside the server's Retry-After, a request meets the same refusal; the caller gets the
  // wait instead, and decides.
  it("comes back after one send, and retryAfter reads the wait its Retry-After named", async () => {
    let sends = 0;
    const client = createTemperClient({
      baseUrl: "https://temper.example",
      credentials: new BearerToken("tok"),
      fetch: async () => {
        sends += 1;
        return refusal({ "Retry-After": "7" });
      },
    });

    const { response, error } = await client.GET("/api/profile");

    expect(sends).toBe(1);
    expect(response.status).toBe(429);
    expect(error).toEqual({ error: { code: "TOO_MANY_REQUESTS", message: "budget spent" } });
    expect(retryAfter(response)).toBe(7);
  });
});

const WEEKDAYS = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/** `at` in each of the three HTTP-date forms RFC 9110 has a recipient accept. */
function httpDates(at: Date): Record<string, string> {
  const two = (n: number) => String(n).padStart(2, "0");
  const weekday = WEEKDAYS[at.getUTCDay()] as string;
  const month = MONTHS[at.getUTCMonth()] as string;
  const clock = `${two(at.getUTCHours())}:${two(at.getUTCMinutes())}:${two(at.getUTCSeconds())}`;
  return {
    "IMF-fixdate": at.toUTCString(),
    "RFC 850": `${weekday}, ${two(at.getUTCDate())}-${month}-${two(at.getUTCFullYear() % 100)} ${clock} GMT`,
    asctime: `${weekday.slice(0, 3)} ${month} ${String(at.getUTCDate()).padStart(2, " ")} ${clock} ${at.getUTCFullYear()}`,
  };
}

/** A 429 whose Retry-After reads back exactly as given, untouched by Headers' own trimming. */
function rawRetryAfter(raw: string): Response {
  return { status: 429, headers: { get: (name: string) => (name === "Retry-After" ? raw : null) } } as unknown as Response;
}

function wait(raw: string): number | undefined {
  return retryAfter(refusal({ "Retry-After": raw }));
}

describe("retryAfter", () => {
  it("reads each HTTP-date form as the seconds until it, and a past one as zero", () => {
    for (const [form, raw] of Object.entries(httpDates(new Date(Date.now() + 90_000)))) {
      const seconds = wait(raw);
      expect(seconds, `${form}: ${raw}`).toBeGreaterThanOrEqual(88);
      expect(seconds, `${form}: ${raw}`).toBeLessThanOrEqual(90);
    }
    for (const [form, raw] of Object.entries(httpDates(new Date(Date.now() - 90_000)))) {
      expect(wait(raw), `${form}: ${raw}`).toBe(0);
    }
    // RFC 9110's own example dates. A two-digit RFC 850 year is read with a fixed pivot, as Ruby's
    // Time.httpdate reads it: below 50 is 20xx, 50 or more is 19xx. RFC 9110 instead reads a year
    // more than 50 years ahead as the most recent past year with those digits. asctime pads a
    // one-digit day with a space.
    expect(wait("Sunday, 06-Nov-94 08:49:37 GMT")).toBe(0);
    expect(wait("Sun Nov  6 08:49:37 1994")).toBe(0);
  });

  it("is undefined when the 429 named no readable wait", () => {
    expect(retryAfter(refusal({}))).toBeUndefined();
    for (const raw of [
      "-1",
      "1.5",
      "soon",
      "",
      // Over the bound.
      "9007199254740992",
      "9".repeat(400),
      // Date-shaped, but no date.
      "Mon, 99 Jan 2030 99:99:99 GMT",
      "Mon, 31 Feb 2030 00:00:00 GMT",
      // RFC 5322 dates that are not HTTP-dates.
      "12 Dec 2030 12:00:10",
      "Thu, 12 Dec 2030 12:00:10 +0200",
      "Thu, 12 Dec 2030 12:00:10 XYZ",
    ]) {
      expect(wait(raw), raw).toBeUndefined();
    }
  });

  it("reads delta-seconds up to the largest safe integer", () => {
    expect(wait("9007199254740991")).toBe(Number.MAX_SAFE_INTEGER);
    expect(wait("0007")).toBe(7);
  });

  it("reads delta-seconds with any run of leading zeros", () => {
    expect(wait("0".repeat(5000))).toBe(0);
    expect(wait(`${"0".repeat(4300)}7`)).toBe(7);
  });

  // A Headers object already strips spaces and tabs from both ends of a value, so these hand
  // retryAfter a stand-in that returns the raw value, as a caller's own fetch may. A header cannot
  // carry a NUL (undici refuses it), so "7\x00" is py's and rb's case only.
  it("trims only spaces and tabs around the value", () => {
    expect(retryAfter(rawRetryAfter(" \t7\t "))).toBe(7);
    for (const raw of ["\u00a07", "\x1c7", "\x857"]) {
      expect(retryAfter(rawRetryAfter(raw)), JSON.stringify(raw)).toBeUndefined();
    }
  });

  it("trims a long run of tabs in linear time", () => {
    const run = "\t".repeat(100_000);
    expect(retryAfter(rawRetryAfter(`${run}x`))).toBeUndefined();
    expect(retryAfter(rawRetryAfter(`${run}7${run}`))).toBe(7);
  });

  it("is undefined on any status but 429", () => {
    expect(retryAfter(refusal({ "Retry-After": "7" }, 503))).toBeUndefined();
    expect(retryAfter(refusal({ "Retry-After": "7" }, 200))).toBeUndefined();
  });
});
