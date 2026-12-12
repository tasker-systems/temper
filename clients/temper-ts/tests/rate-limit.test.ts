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

describe("retryAfter", () => {
  it("reads an HTTP-date as the seconds until it, and a past one as zero", () => {
    const soon = new Date(Date.now() + 90_000).toUTCString();
    const wait = retryAfter(refusal({ "Retry-After": soon }));
    expect(wait).toBeGreaterThanOrEqual(88);
    expect(wait).toBeLessThanOrEqual(90);

    const past = new Date(Date.now() - 90_000).toUTCString();
    expect(retryAfter(refusal({ "Retry-After": past }))).toBe(0);
  });

  it("is undefined when the 429 named no readable wait", () => {
    expect(retryAfter(refusal({}))).toBeUndefined();
    for (const raw of ["-1", "1.5", "soon", ""]) {
      expect(retryAfter(refusal({ "Retry-After": raw }))).toBeUndefined();
    }
  });

  it("is undefined on any status but 429", () => {
    expect(retryAfter(refusal({ "Retry-After": "7" }, 503))).toBeUndefined();
    expect(retryAfter(refusal({ "Retry-After": "7" }, 200))).toBeUndefined();
  });
});
