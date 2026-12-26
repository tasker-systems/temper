import { afterEach, describe, expect, it } from "vitest";
import {
  loadClientLifetimes,
  MAX_LIFETIME_SECONDS,
  parseClientLifetimes,
} from "../../src/oauth/lifetimes.js";

const REGISTERED = ["temper-cli", "temper-ui", "temper-slack-link", "temper-mcp"];

describe("parseClientLifetimes", () => {
  it("reads unset and empty as no per-client configuration", () => {
    expect(parseClientLifetimes(undefined, REGISTERED)).toEqual({});
    expect(parseClientLifetimes("", REGISTERED)).toEqual({});
  });

  it("expresses distinct lifetimes for four first-party clients at once", () => {
    // A long-lived CLI access token; a UI and a Slack link with different idle and absolute refresh
    // bounds; and the MCP client named, so its access lifetime can be lengthened too.
    const configured = parseClientLifetimes(
      JSON.stringify({
        "temper-cli": { access_ttl_seconds: 86400 },
        "temper-ui": { refresh_ttl_seconds: 1296000, refresh_chain_max_seconds: 2592000 },
        "temper-slack-link": { refresh_ttl_seconds: 2592000, refresh_chain_max_seconds: 31536000 },
        "temper-mcp": { access_ttl_seconds: 86400 },
      }),
      REGISTERED,
    );
    expect(configured).toEqual({
      "temper-cli": { accessTtlSeconds: 86400 },
      "temper-ui": { refreshTtlSeconds: 1296000, refreshChainMaxSeconds: 2592000 },
      "temper-slack-link": { refreshTtlSeconds: 2592000, refreshChainMaxSeconds: 31536000 },
      "temper-mcp": { accessTtlSeconds: 86400 },
    });
  });

  it("accepts the ten-year ceiling and refuses one second past it", () => {
    const at = JSON.stringify({
      "temper-cli": { refresh_chain_max_seconds: MAX_LIFETIME_SECONDS },
    });
    expect(parseClientLifetimes(at, REGISTERED)["temper-cli"]?.refreshChainMaxSeconds).toBe(
      MAX_LIFETIME_SECONDS,
    );
    const past = JSON.stringify({
      "temper-cli": { refresh_chain_max_seconds: MAX_LIFETIME_SECONDS + 1 },
    });
    expect(() => parseClientLifetimes(past, REGISTERED)).toThrow(/refresh_chain_max_seconds/);
  });

  it.each([
    ["not JSON", "{temper-cli: 1}", /must be JSON/],
    ["an array", "[]", /must be JSON/],
    ["null", "null", /must be JSON/],
    ["an entry that is not an object", '{"temper-cli": 86400}', /must be an object/],
    ["a misspelled field", '{"temper-cli": {"acess_ttl_seconds": 86400}}', /unknown field/],
    ["an inherited property name", '{"temper-cli": {"toString": 86400}}', /unknown field/],
    ["a string of seconds", '{"temper-cli": {"access_ttl_seconds": "86400"}}', /whole number/],
    ["a duration with a unit", '{"temper-cli": {"access_ttl_seconds": "1d"}}', /whole number/],
    ["zero", '{"temper-cli": {"access_ttl_seconds": 0}}', /whole number/],
    ["a negative value", '{"temper-cli": {"access_ttl_seconds": -1}}', /whole number/],
    ["a fraction", '{"temper-cli": {"access_ttl_seconds": 1.5}}', /whole number/],
    ["milliseconds", '{"temper-cli": {"access_ttl_seconds": 86400000000}}', /whole number/],
    ["null seconds", '{"temper-cli": {"access_ttl_seconds": null}}', /whole number/],
    [
      "an unregistered client",
      '{"temper-cil": {"access_ttl_seconds": 86400}}',
      /does not register/,
    ],
    ["a machine client", '{"tmpr_abc": {"access_ttl_seconds": 86400}}', /does not register/],
    ["__proto__ as a client", '{"__proto__": {"access_ttl_seconds": 86400}}', /does not register/],
  ])("refuses the whole value for %s", (_label, raw, message) => {
    expect(() => parseClientLifetimes(raw, REGISTERED)).toThrow(message);
  });

  it("keeps a registered client named __proto__ an ordinary key", () => {
    const parsed = parseClientLifetimes('{"__proto__": {"access_ttl_seconds": 60}}', ["__proto__"]);
    expect(Object.hasOwn(parsed, "__proto__")).toBe(true);
    expect(Object.getOwnPropertyDescriptor(parsed, "__proto__")?.value).toEqual({
      accessTtlSeconds: 60,
    });
    expect(Object.getPrototypeOf(parsed)).toBeNull();
  });

  it("refuses a value whose valid entries sit beside one bad one", () => {
    const raw = JSON.stringify({
      "temper-cli": { access_ttl_seconds: 86400 },
      "temper-ui": { refresh_ttl_seconds: "15d" },
    });
    expect(() => parseClientLifetimes(raw, REGISTERED)).toThrow(/temper-ui/);
  });

  it("names the variable and never echoes a configured value", () => {
    try {
      parseClientLifetimes('{"temper-cli": {"access_ttl_seconds": 123456789123}}', REGISTERED);
      expect.unreachable("an out-of-range value must be refused");
    } catch (err) {
      const message = (err as Error).message;
      expect(message).toContain("AS_CLIENT_LIFETIMES");
      expect(message).not.toContain("123456789123");
    }
  });
});

describe("loadClientLifetimes", () => {
  const saved = { lifetimes: process.env.AS_CLIENT_LIFETIMES, clients: process.env.AS_CLIENTS };
  afterEach(() => {
    process.env.AS_CLIENT_LIFETIMES = saved.lifetimes;
    process.env.AS_CLIENTS = saved.clients;
    if (saved.lifetimes === undefined) delete process.env.AS_CLIENT_LIFETIMES;
    if (saved.clients === undefined) delete process.env.AS_CLIENTS;
  });

  it("does not read AS_CLIENTS when no lifetimes are set", () => {
    delete process.env.AS_CLIENT_LIFETIMES;
    process.env.AS_CLIENTS = "not json";
    expect(loadClientLifetimes()).toEqual({});
  });

  it("checks keys against the AS_CLIENTS the instance actually registers", () => {
    process.env.AS_CLIENTS = JSON.stringify({ "temper-cli": ["https://x/cb"] });
    process.env.AS_CLIENT_LIFETIMES = JSON.stringify({ "temper-cli": { access_ttl_seconds: 60 } });
    expect(loadClientLifetimes()).toEqual({ "temper-cli": { accessTtlSeconds: 60 } });

    process.env.AS_CLIENT_LIFETIMES = JSON.stringify({ "temper-ui": { access_ttl_seconds: 60 } });
    expect(() => loadClientLifetimes()).toThrow(/does not register/);
  });
});
