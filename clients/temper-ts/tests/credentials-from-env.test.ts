import { inspect } from "node:util";
import { afterEach, describe, expect, it } from "vitest";
import {
  Ambient,
  BearerToken,
  ClientCredentials,
  createTemperClient,
  credentialsFromEnv,
  isAmbient,
} from "../src/index.js";
import { constructorRefusal } from "../src/credentials-from-env.js";
import { type MockApi, type MockIssuer, startMockApi, startMockIssuer } from "../src/testing/index.js";

let issuer: MockIssuer | undefined;
let api: MockApi | undefined;

afterEach(async () => {
  await issuer?.close();
  await api?.close();
  issuer = undefined;
  api = undefined;
});

const SECRET = "s3cr3t-VALUE-that-must-never-appear";
const TOKEN = "bearer-VALUE-that-must-never-appear";

/** A complete machine set against a loopback token URL that nothing listens on — no test here mints with it. */
const M2M = {
  TEMPER_M2M_CLIENT_ID: "tmpr_a",
  TEMPER_M2M_CLIENT_SECRET: SECRET,
  TEMPER_M2M_TOKEN_URL: "http://127.0.0.1:9/oauth/token",
} as const;

const M2M_NAMES = [
  "TEMPER_M2M_CLIENT_ID",
  "TEMPER_M2M_CLIENT_SECRET",
  "TEMPER_M2M_TOKEN_URL",
  "TEMPER_M2M_AUDIENCE",
] as const;

const REQUIRED_M2M = ["TEMPER_M2M_CLIENT_ID", "TEMPER_M2M_CLIENT_SECRET", "TEMPER_M2M_TOKEN_URL"] as const;

/** The refusal `credentialsFromEnv(env)` throws; fails the test if it returns instead. */
function refusal(env: Record<string, string | undefined>): Error {
  try {
    credentialsFromEnv(env);
  } catch (err) {
    expect(err).toBeInstanceOf(TypeError);
    return err as Error;
  }
  throw new Error("credentialsFromEnv returned a credential where a refusal was expected");
}

/** Every way an error can be rendered, so a value is proven absent from all of them. */
function renderings(err: Error): string[] {
  return [err.message, String(err), JSON.stringify(err), JSON.stringify(err, Object.getOwnPropertyNames(err))];
}

function expectAbsent(err: Error, value: string): void {
  for (const rendered of renderings(err)) {
    expect(rendered).not.toContain(value);
  }
}

describe("credentialsFromEnv: TEMPER_AUTH", () => {
  it("ambient with a device id gives Ambient: the device id is not a custody claim", () => {
    const { credentials, deviceId } = credentialsFromEnv({ TEMPER_AUTH: "ambient", TEMPER_DEVICE_ID: "d" });

    expect(credentials).toBeInstanceOf(Ambient);
    expect(deviceId).toBe("d");
  });

  it.each([
    ["a 32-character name, the longest echoed", "abcdefghijklmnopqrstuvwxyz012345"],
    ["a name with digits, an underscore and a hyphen", "ambient_v2-x"],
  ])("an unknown mode shaped like a mode name (%s) is echoed", (_label, value) => {
    const err = refusal({ TEMPER_AUTH: value });

    expect(err.message).toContain(JSON.stringify(value));
  });

  it("ambient alone gives Ambient", () => {
    const { credentials, deviceId } = credentialsFromEnv({ TEMPER_AUTH: "ambient" });

    expect(credentials).toBeInstanceOf(Ambient);
    expect(isAmbient(credentials)).toBe(true);
    expect(deviceId).toBeUndefined();
  });

  it("ambient with TEMPER_TOKEN is refused: two custody claims, and the token is never echoed", () => {
    const err = refusal({ TEMPER_AUTH: "ambient", TEMPER_TOKEN: TOKEN });

    expect(err.message).toContain("TEMPER_AUTH");
    expect(err.message).toContain("TEMPER_TOKEN");
    expectAbsent(err, TOKEN);
  });

  it.each(M2M_NAMES)("ambient with %s set is refused: two custody claims", (name) => {
    const value = name === "TEMPER_M2M_CLIENT_SECRET" ? SECRET : "some-value";
    const err = refusal({ TEMPER_AUTH: "ambient", [name]: value });

    expect(err.message).toContain("TEMPER_AUTH");
    expect(err.message).toContain(name);
    expectAbsent(err, SECRET);
  });

  it("an unknown mode-shaped value is refused and echoed, so the typo is visible", () => {
    const err = refusal({ TEMPER_AUTH: "ambiant" });

    expect(err.message).toContain("ambiant");
    expect(err.message).toContain("ambient");
  });

  it.each([
    ["a mixed-case token", "tmpr_SecretLooking_ABC123"],
    ["a value with a separator a mode name never has", "Bearer.eyJhbGciOi"],
    ["a lowercase value of 33 characters", "abcdefghijklmnopqrstuvwxyz0123456"],
    ["a lowercase value longer than 32 characters", "abcdefghijklmnopqrstuvwxyz0123456789"],
  ])("an unknown value shaped like a secret (%s) is withheld from every rendering", (_label, value) => {
    const err = refusal({ TEMPER_AUTH: value });

    expect(err.message).toContain("TEMPER_AUTH");
    expectAbsent(err, value);
  });

  it("an empty TEMPER_AUTH is unset, not an unknown mode", () => {
    const { credentials } = credentialsFromEnv({ TEMPER_AUTH: "", TEMPER_TOKEN: TOKEN });

    expect(credentials).toBeInstanceOf(BearerToken);
  });
});

describe("credentialsFromEnv: the machine set", () => {
  it("a full set without an audience mints with no audience", async () => {
    issuer = await startMockIssuer({ flavor: "temper-as", clientId: "tmpr_a", clientSecret: SECRET });
    const { credentials, deviceId } = credentialsFromEnv({ ...M2M, TEMPER_M2M_TOKEN_URL: issuer.url });

    expect(credentials).toBeInstanceOf(ClientCredentials);
    expect(deviceId).toBeUndefined();
    expect(await (credentials as ClientCredentials).token()).toBe("temper-as-token-1");
    expect(issuer.requests[0]?.params.audience).toBeUndefined();
  });

  it("a full set with an audience mints with that audience", async () => {
    issuer = await startMockIssuer({
      flavor: "auth0",
      clientId: "tmpr_a",
      clientSecret: SECRET,
      audience: "https://temperkb.io/api",
    });
    const { credentials } = credentialsFromEnv({
      ...M2M,
      TEMPER_M2M_TOKEN_URL: issuer.url,
      TEMPER_M2M_AUDIENCE: "https://temperkb.io/api",
    });

    expect(await (credentials as ClientCredentials).token()).toBe("auth0-token-1");
    expect(issuer.requests[0]?.params.audience).toBe("https://temperkb.io/api");
  });

  it("an empty audience is no audience, never an empty one on the wire", async () => {
    issuer = await startMockIssuer({ flavor: "temper-as", clientId: "tmpr_a", clientSecret: SECRET });
    const { credentials } = credentialsFromEnv({
      ...M2M,
      TEMPER_M2M_TOKEN_URL: issuer.url,
      TEMPER_M2M_AUDIENCE: "",
    });

    expect(await (credentials as ClientCredentials).token()).toBe("temper-as-token-1");
    expect(issuer.requests[0]?.params.audience).toBeUndefined();
  });

  it.each(REQUIRED_M2M)("a set missing %s is refused naming it, and never the secret", (missing) => {
    const env: Record<string, string> = { ...M2M };
    delete env[missing];
    const err = refusal(env);

    expect(err.message).toContain(missing);
    for (const present of REQUIRED_M2M.filter((name) => name !== missing)) {
      expect(err.message).not.toContain(present);
    }
    expectAbsent(err, SECRET);
  });

  it("an audience alone is a partial set: every required variable is named", () => {
    const err = refusal({ TEMPER_M2M_AUDIENCE: "https://temperkb.io/api" });

    for (const name of REQUIRED_M2M) {
      expect(err.message).toContain(name);
    }
  });

  it("a partial set is refused even when TEMPER_TOKEN could have served", () => {
    const err = refusal({ TEMPER_M2M_CLIENT_SECRET: SECRET, TEMPER_TOKEN: TOKEN });

    expect(err.message).toContain("TEMPER_M2M_CLIENT_ID");
    expect(err.message).toContain("TEMPER_M2M_TOKEN_URL");
    expectAbsent(err, SECRET);
    expectAbsent(err, TOKEN);
  });

  it("a full set with TEMPER_TOKEN is refused: two custody claims, neither value echoed", () => {
    const err = refusal({ ...M2M, TEMPER_TOKEN: TOKEN });

    expect(err.message).toContain("TEMPER_TOKEN");
    expect(err.message).toContain("TEMPER_M2M_");
    expectAbsent(err, SECRET);
    expectAbsent(err, TOKEN);
  });

  it.each([
    ["plaintext http off loopback", "http://issuer.example/oauth/token"],
    ["userinfo carrying the secret", `https://tmpr_a:${SECRET}@issuer.example/oauth/token`],
    ["a query carrying the secret", `https://issuer.example/oauth/token?client_secret=${SECRET}`],
    ["a scheme that is not http(s)", `ftp://issuer.example/${SECRET}`],
    ["an unparseable value", `not-a-url-${SECRET}`],
    ["whitespace", `https://issuer.example/oauth token-${SECRET}`],
  ])("a token URL with %s is refused naming the variable, never the URL", (_label, url) => {
    const err = refusal({ ...M2M, TEMPER_M2M_TOKEN_URL: url });

    expect(err.message).toContain("TEMPER_M2M_TOKEN_URL");
    expectAbsent(err, url);
    expectAbsent(err, SECRET);
    // The helper takes no insecure-http opt-out, so its refusal must not offer one.
    expect(err.message).not.toContain("allowInsecureHttp");
  });

  it("the userinfo refusal is the helper's own sentence, pointing at the variables", () => {
    const err = refusal({ ...M2M, TEMPER_M2M_TOKEN_URL: `https://tmpr_a:${SECRET}@issuer.example/oauth/token` });

    expect(err.message).toBe(
      "TEMPER_M2M_TOKEN_URL must not carry userinfo (user:password@); the client id and secret belong " +
        "in TEMPER_M2M_CLIENT_ID and TEMPER_M2M_CLIENT_SECRET",
    );
  });

  it("the plaintext refusal says what the variable must hold", () => {
    const err = refusal({ ...M2M, TEMPER_M2M_TOKEN_URL: "http://issuer.example/oauth/token" });

    expect(err.message).toContain("https");
    expect(err.message).toContain("loopback");
  });

  it("an empty TEMPER_TOKEN beside a full set is unset, not a second custody claim", () => {
    const { credentials } = credentialsFromEnv({ ...M2M, TEMPER_TOKEN: "" });

    expect(credentials).toBeInstanceOf(ClientCredentials);
  });
});

/**
 * Every constructor refusal is restated against the variable that carried the value. Only the token
 * URL can be refused today (the helper hands the constructor non-empty values only), so the other
 * options are driven through the mapping directly, with the message shape the constructor uses.
 */
describe("constructorRefusal", () => {
  it.each([
    ["tokenUrl", "TEMPER_M2M_TOKEN_URL"],
    ["clientId", "TEMPER_M2M_CLIENT_ID"],
    ["clientSecret", "TEMPER_M2M_CLIENT_SECRET"],
    ["audience", "TEMPER_M2M_AUDIENCE"],
  ])("a refusal of %s names %s and never the value", (option, variable) => {
    const err = constructorRefusal(new TypeError(`${option} must be a non-empty string`));

    expect(err).toBeInstanceOf(TypeError);
    expect(err.message).toBe(`${variable} must be a non-empty string`);
    for (const other of M2M_NAMES.filter((name) => name !== variable)) {
      expect(err.message).not.toContain(other);
    }
  });

  // A constructor refusal that someday quoted the value it refused: the helper restates only
  // refusals it knows, word for word, so any extra text, the value included, gets the generic one.
  it.each([
    ["clientSecret", `clientSecret must be a non-empty string (got ${JSON.stringify(SECRET)})`],
    ["clientSecret", `clientSecret has trailing whitespace: ${SECRET}`],
    ["tokenUrl", `tokenUrl is not a parseable URL: https://tmpr_a:${SECRET}@issuer.example`],
    ["audience", `audience ${SECRET} is not accepted`],
  ])("a %s refusal carrying a value does not pass the value through", (_option, message) => {
    const err = constructorRefusal(new TypeError(message));

    expect(err.message).toBe("TEMPER_M2M_* could not build a client-credentials strategy");
    expectAbsent(err, SECRET);
  });

  it("a refusal carrying a value is not kept as the cause either", () => {
    const err = constructorRefusal(new TypeError(`clientSecret has trailing whitespace: ${SECRET}`));

    expect(err.cause).toBeUndefined();
    expect(inspect(err, { showHidden: true, depth: 5 })).not.toContain(SECRET);
  });

  it("a thrown value that is not an Error gets the generic text", () => {
    const err = constructorRefusal(SECRET);

    expect(err.message).toBe("TEMPER_M2M_* could not build a client-credentials strategy");
    expectAbsent(err, SECRET);
  });

  it("a message that names no known option is not repeated", () => {
    const err = constructorRefusal(new TypeError(`unexpected ${SECRET}`));

    expect(err.message).toContain("TEMPER_M2M_");
    expectAbsent(err, SECRET);
  });
});

describe("credentialsFromEnv: TEMPER_TOKEN and nothing", () => {
  it("TEMPER_TOKEN alone gives a BearerToken holding it", async () => {
    const { credentials } = credentialsFromEnv({ TEMPER_TOKEN: TOKEN });

    expect(credentials).toBeInstanceOf(BearerToken);
    expect(await (credentials as BearerToken).token()).toBe(TOKEN);
  });

  it("TEMPER_DEVICE_ID comes back alongside the credential", () => {
    const { deviceId } = credentialsFromEnv({ TEMPER_TOKEN: TOKEN, TEMPER_DEVICE_ID: "dev-1" });

    expect(deviceId).toBe("dev-1");
  });

  it("nothing set throws rather than returning no credential", () => {
    const err = refusal({});

    expect(err.message).toContain("no Temper credential in the environment");
  });

  it("every variable empty is the same as nothing set", () => {
    const err = refusal({
      TEMPER_AUTH: "",
      TEMPER_TOKEN: "",
      TEMPER_DEVICE_ID: "",
      TEMPER_M2M_CLIENT_ID: "",
      TEMPER_M2M_CLIENT_SECRET: "",
      TEMPER_M2M_TOKEN_URL: "",
      TEMPER_M2M_AUDIENCE: "",
    });

    expect(err.message).toContain("no Temper credential in the environment");
  });

  it.each([
    ["a lone high surrogate", "abc\uD800def"],
    ["a lone low surrogate", "abc\uDC00def"],
  ])("a value with %s is not valid text: refused, not read as unset", (_label, value) => {
    const err = refusal({ TEMPER_TOKEN: value });

    expect(err.message).toContain("TEMPER_TOKEN");
    expect(err.message).not.toContain("abc");
  });

  it("a value that is not a string is refused, not read as unset", () => {
    const err = refusal({ TEMPER_TOKEN: 42 as unknown as string });

    expect(err.message).toContain("TEMPER_TOKEN");
  });

  it("a valid surrogate pair is text", () => {
    const { deviceId } = credentialsFromEnv({ TEMPER_TOKEN: TOKEN, TEMPER_DEVICE_ID: "dev-\u{1F600}" });

    expect(deviceId).toBe("dev-\u{1F600}");
  });

  it("the result is frozen", () => {
    const result = credentialsFromEnv({ TEMPER_TOKEN: TOKEN });

    expect(Object.isFrozen(result)).toBe(true);
  });
});

/**
 * The one test that touches the real process environment: the helper is the only reader, so a
 * client handed a credential explicitly must not consult TEMPER_AUTH or TEMPER_M2M_* on its own.
 */
describe("a client built with an explicit credential", () => {
  const NAMES = ["TEMPER_AUTH", "TEMPER_TOKEN", "TEMPER_DEVICE_ID", ...M2M_NAMES] as const;

  function saveAndClear(): void {
    for (const name of NAMES) {
      saved.set(name, process.env[name]);
      delete process.env[name];
    }
  }
  const saved = new Map<string, string | undefined>();

  afterEach(() => {
    for (const [name, value] of saved) {
      if (value === undefined) {
        delete process.env[name];
      } else {
        process.env[name] = value;
      }
    }
    saved.clear();
  });

  it("ignores TEMPER_AUTH and TEMPER_M2M_* in process.env", async () => {
    issuer = await startMockIssuer({ flavor: "temper-as", clientId: "tmpr_a", clientSecret: SECRET });
    api = await startMockApi();
    saveAndClear();
    process.env.TEMPER_AUTH = "ambient";
    process.env.TEMPER_M2M_CLIENT_ID = "tmpr_a";
    process.env.TEMPER_M2M_CLIENT_SECRET = SECRET;
    process.env.TEMPER_M2M_TOKEN_URL = issuer.url;
    process.env.TEMPER_M2M_AUDIENCE = "https://temperkb.io/api";

    const client = createTemperClient({
      baseUrl: new URL(api.url).origin,
      credentials: new BearerToken("held-token"),
    });
    await client.GET("/api/profile");

    expect(api.authorizations).toEqual(["Bearer held-token"]);
    expect(issuer.requests).toHaveLength(0);
  });

  // The default `env` is the process environment, read at the call: the variable is set here, after
  // this module and the helper's were imported, so a default captured at import would miss it.
  it("credentialsFromEnv() with no argument reads process.env at the call", async () => {
    saveAndClear();
    process.env.TEMPER_TOKEN = "process-env-token";
    process.env.TEMPER_DEVICE_ID = "process-env-device";

    const { credentials, deviceId } = credentialsFromEnv();

    expect(credentials).toBeInstanceOf(BearerToken);
    expect(await (credentials as BearerToken).token()).toBe("process-env-token");
    expect(deviceId).toBe("process-env-device");
  });
});
