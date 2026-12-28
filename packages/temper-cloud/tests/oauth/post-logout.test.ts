import { afterEach, describe, expect, it } from "vitest";
import {
  isPostLogoutRedirectRegistered,
  loadPostLogoutRedirects,
  parsePostLogoutRedirects,
} from "../../src/oauth/post-logout.js";

const REGISTERED = ["temper-ui", "temper-cli"];

describe("parsePostLogoutRedirects", () => {
  it("reads unset and empty as no client registered", () => {
    expect(parsePostLogoutRedirects(undefined, REGISTERED)).toEqual({});
    expect(parsePostLogoutRedirects("", REGISTERED)).toEqual({});
  });

  it("accepts https addresses and http on a loopback host", () => {
    const parsed = parsePostLogoutRedirects(
      JSON.stringify({
        "temper-ui": ["https://temper.example.com", "https://temper.example.com/signed-out?x=1"],
        "temper-cli": ["http://127.0.0.1:8123/done", "http://localhost/done", "http://[::1]/done"],
      }),
      REGISTERED,
    );
    expect(parsed["temper-ui"]).toHaveLength(2);
    expect(parsed["temper-cli"]).toHaveLength(3);
  });

  it.each([
    ["not JSON", "{temper-ui: []}", /must be JSON/],
    ["an array", "[]", /must be JSON/],
    ["a bare string entry", '{"temper-ui": "https://temper.example.com"}', /must be JSON/],
    ["a non-string address", '{"temper-ui": [42]}', /must be JSON/],
    ["plain http off loopback", '{"temper-ui": ["http://temper.example.com"]}', /https/],
    ["a relative address", '{"temper-ui": ["/signed-out"]}', /https/],
    ["a fragment", '{"temper-ui": ["https://temper.example.com/#x"]}', /fragment/],
    ["a script address", '{"temper-ui": ["javascript:alert(1)"]}', /https/],
    [
      "an unregistered client",
      '{"temper-iu": ["https://temper.example.com"]}',
      /does not register/,
    ],
    [
      "__proto__ unregistered",
      '{"__proto__": ["https://temper.example.com"]}',
      /does not register/,
    ],
  ])("refuses the whole value for %s", (_label, raw, message) => {
    expect(() => parsePostLogoutRedirects(raw, REGISTERED)).toThrow(message);
  });

  it("never echoes a configured address in a refusal", () => {
    try {
      parsePostLogoutRedirects('{"temper-ui": ["http://secret-host.example/x"]}', REGISTERED);
      expect.unreachable("a plain-http address must be refused");
    } catch (err) {
      expect((err as Error).message).toContain("AS_POST_LOGOUT_REDIRECTS");
      expect((err as Error).message).not.toContain("secret-host");
    }
  });
});

describe("isPostLogoutRedirectRegistered", () => {
  const redirects = parsePostLogoutRedirects(
    JSON.stringify({ "temper-ui": ["https://temper.example.com"] }),
    REGISTERED,
  );

  it("matches exactly, for the named client only", () => {
    expect(
      isPostLogoutRedirectRegistered(redirects, "temper-ui", "https://temper.example.com"),
    ).toBe(true);
    for (const near of [
      "https://temper.example.com/",
      "https://temper.example.com?x=1",
      "https://temper.example.com.evil.test",
      "https://TEMPER.example.com",
    ]) {
      expect(isPostLogoutRedirectRegistered(redirects, "temper-ui", near), near).toBe(false);
    }
    expect(
      isPostLogoutRedirectRegistered(redirects, "temper-cli", "https://temper.example.com"),
    ).toBe(false);
    expect(
      isPostLogoutRedirectRegistered(redirects, "toString", "https://temper.example.com"),
    ).toBe(false);
  });
});

describe("loadPostLogoutRedirects", () => {
  const saved = { value: process.env.AS_POST_LOGOUT_REDIRECTS, clients: process.env.AS_CLIENTS };
  afterEach(() => {
    if (saved.value === undefined) delete process.env.AS_POST_LOGOUT_REDIRECTS;
    else process.env.AS_POST_LOGOUT_REDIRECTS = saved.value;
    if (saved.clients === undefined) delete process.env.AS_CLIENTS;
    else process.env.AS_CLIENTS = saved.clients;
  });

  it("does not read AS_CLIENTS when nothing is registered", () => {
    delete process.env.AS_POST_LOGOUT_REDIRECTS;
    process.env.AS_CLIENTS = "not json";
    expect(loadPostLogoutRedirects()).toEqual({});
  });

  it("checks keys against the AS_CLIENTS the instance registers", () => {
    process.env.AS_CLIENTS = JSON.stringify({ "temper-ui": ["https://temper.example.com/cb"] });
    process.env.AS_POST_LOGOUT_REDIRECTS = JSON.stringify({
      "temper-ui": ["https://temper.example.com"],
    });
    expect(loadPostLogoutRedirects()).toEqual({ "temper-ui": ["https://temper.example.com"] });
    process.env.AS_POST_LOGOUT_REDIRECTS = JSON.stringify({
      "temper-cli": ["https://temper.example.com"],
    });
    expect(() => loadPostLogoutRedirects()).toThrow(/does not register/);
  });
});
