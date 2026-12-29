// The page and the OAuth error a failed upstream sign-in is answered with.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { failSignIn, failurePage } from "../../src/oidc/failure.js";

const WEBSITE = "https://ui.example.test/auth/callback";

function clients(registry: Record<string, string[]> | string) {
  vi.stubEnv("AS_CLIENTS", typeof registry === "string" ? registry : JSON.stringify(registry));
}
const linkOn = async () => (await failurePage("expired").text()).match(/href="([^"]*)"/)?.[1];

beforeEach(() => vi.stubEnv("MCP_CLIENT_ID", undefined as unknown as string));
afterEach(() => vi.unstubAllEnvs());

describe("the page", () => {
  it("is not stored, runs nothing and cannot be framed", async () => {
    clients({});
    const res = failurePage("rejected");
    expect(res.status).toBe(400);
    expect(res.headers.get("cache-control")).toBe("no-store");
    expect(res.headers.get("content-security-policy")).toBe(
      "default-src 'none'; frame-ancestors 'none'",
    );
    expect(await res.text()).toContain("go back to the app you were signing in to");
  });

  it("answers 503 in its own words when the provider failed", async () => {
    clients({});
    const res = failurePage("unavailable");
    expect(res.status).toBe(503);
    const page = await res.text();
    expect(page).toContain("not available right now");
    expect(page).not.toMatch(/rejected|refused|not accepted/i);
  });

  it("links to the website's sign-in when exactly one website is registered", async () => {
    clients({ "temper-ui": [WEBSITE], cli: ["https://api.example.test/api/auth/cli-callback"] });
    expect(await linkOn()).toBe("https://ui.example.test/auth/login");
  });

  it.each<[string, Record<string, string[]> | string]>([
    ["none is", { cli: ["https://api.example.test/api/auth/cli-callback"] }],
    ["several are", { a: [WEBSITE], b: ["https://other.example.test/auth/callback"] }],
    ["only the shared MCP client has such an address", { mcp: [WEBSITE] }],
    ["the address is not a web address", { a: ["javascript://x/auth/callback"] }],
    ["the registry cannot be read", "not json"],
  ])("has no link when %s", async (_why, registry) => {
    vi.stubEnv("MCP_CLIENT_ID", "mcp");
    clients(registry);
    expect(await linkOn()).toBeUndefined();
  });
});

describe("the client's answer", () => {
  const flow = { clientId: "ui", redirectUri: `${WEBSITE}?keep=1`, oauthState: "a&b=c" };

  it("keeps the registered address whole and returns the client's state", () => {
    clients({ ui: [flow.redirectUri] });
    const res = failSignIn("unavailable", flow);
    expect(res.status).toBe(302);
    const location = new URL(res.headers.get("location") as string);
    expect(Object.fromEntries(location.searchParams)).toEqual({
      keep: "1",
      error: "temporarily_unavailable",
      error_description: "Sign-in is not available right now",
      state: "a&b=c",
    });
  });

  it("is the page when the address is another client's", () => {
    clients({ other: [flow.redirectUri] });
    const res = failSignIn("unavailable", flow);
    expect(res.status).toBe(503);
    expect(res.headers.get("location")).toBeNull();
  });
});
