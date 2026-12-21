import { afterEach, describe, expect, it } from "vitest";
import {
  Ambient,
  BearerToken,
  ClientCredentials,
  createTemperClient,
  credentialsFromEnv,
  isAmbient,
} from "../src/index.js";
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

  it("a plaintext token URL off loopback is refused naming the variable", () => {
    const err = refusal({ ...M2M, TEMPER_M2M_TOKEN_URL: "http://issuer.example/oauth/token" });

    expect(err.message).toContain("TEMPER_M2M_TOKEN_URL");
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

  it("a value that is not valid text is refused, not read as unset", () => {
    const err = refusal({ TEMPER_TOKEN: "abc\uD800def" });

    expect(err.message).toContain("TEMPER_TOKEN");
    expect(err.message).not.toContain("abc");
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
  const NAMES = ["TEMPER_AUTH", ...M2M_NAMES] as const;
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
    for (const name of NAMES) {
      saved.set(name, process.env[name]);
    }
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
});
