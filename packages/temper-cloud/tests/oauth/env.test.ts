import { readdirSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { afterEach, describe, expect, it, vi } from "vitest";
import { isTemperAsMode, optionalEnv, requireEnv, servedAudiences } from "../../src/oauth/env.js";

/**
 * The served audience set is the ONE fact three readers must agree on — the authorize handler's
 * fail-closed check, the PRM's advertisement, and the refresh chain's write-time validation —
 * so its shape is pinned here: what is served, what the unset fallback collapses to, and that
 * an empty MCP_AUDIENCE means "absent", never a literal empty audience.
 */

describe("servedAudiences", () => {
  const original = { as: process.env.AS_AUDIENCE, mcp: process.env.MCP_AUDIENCE };

  afterEach(() => {
    if (original.as === undefined) delete process.env.AS_AUDIENCE;
    else process.env.AS_AUDIENCE = original.as;
    if (original.mcp === undefined) delete process.env.MCP_AUDIENCE;
    else process.env.MCP_AUDIENCE = original.mcp;
  });

  it("serves the instance audience and the MCP resource when both are configured", () => {
    process.env.AS_AUDIENCE = "https://inst.test/api";
    process.env.MCP_AUDIENCE = "https://inst.test/mcp";
    expect(servedAudiences()).toEqual(["https://inst.test/api", "https://inst.test/mcp"]);
  });

  it("collapses to the one instance audience when MCP_AUDIENCE is unset", () => {
    process.env.AS_AUDIENCE = "https://inst.test/api";
    delete process.env.MCP_AUDIENCE;
    expect(servedAudiences()).toEqual(["https://inst.test/api"]);
  });

  it("treats an empty MCP_AUDIENCE as absent, never as a literal empty audience", () => {
    process.env.AS_AUDIENCE = "https://inst.test/api";
    process.env.MCP_AUDIENCE = "  ";
    expect(servedAudiences()).toEqual(["https://inst.test/api"]);
  });

  it("names the missing variable when AS_AUDIENCE is unset rather than serving nothing", () => {
    delete process.env.AS_AUDIENCE;
    delete process.env.MCP_AUDIENCE;
    expect(() => servedAudiences()).toThrow(/AS_AUDIENCE/);
  });
});

describe("optionalEnv and requireEnv", () => {
  afterEach(() => vi.unstubAllEnvs());

  it.each(["value", " value", "value\n", "\t value \r\n"])("read %j as the value alone", (raw) => {
    vi.stubEnv("AS_ISSUER", raw);
    expect(optionalEnv("AS_ISSUER")).toBe("value");
    expect(requireEnv("AS_ISSUER")).toBe("value");
  });

  it.each([undefined, "", " ", "\n"])("read %j as unset", (raw) => {
    vi.stubEnv("AS_ISSUER", raw);
    expect(optionalEnv("AS_ISSUER")).toBeUndefined();
    expect(() => requireEnv("AS_ISSUER")).toThrow(/AS_ISSUER/);
    expect(isTemperAsMode()).toBe(false);
  });

  // FAILS IF: a module reads a variable around the two readers, and so with its whitespace.
  it("are the only way the authorization server's modules read the environment", () => {
    const src = fileURLToPath(new URL("../../src/", import.meta.url));
    const files = ["oauth", "oidc", "saml"].flatMap((dir) =>
      readdirSync(`${src}${dir}`, { recursive: true, encoding: "utf8" })
        .filter((file) => file.endsWith(".ts"))
        .map((file) => `${dir}/${file}`),
    );
    expect(files).toContain("oauth/env.ts");
    const direct = files.filter((file) =>
      readFileSync(`${src}${file}`, "utf8").includes("process.env"),
    );
    expect(direct).toEqual(["oauth/env.ts"]);
  });
});

/**
 * Each value below is one the Rust surfaces also read, or one sent to another party, so the padded
 * form must behave exactly as the bare one, or be refused where the API reads it as written.
 */
describe("a value set with a trailing newline", () => {
  afterEach(() => {
    vi.unstubAllEnvs();
    vi.unstubAllGlobals();
  });

  it("signs internal calls with the secret the API verifies with", async () => {
    const { NONCE_HEADER, RESOLVE_DOOR, SIGNATURE_V2_HEADER, signRequestV2, TIMESTAMP_HEADER } =
      await import("../../src/oauth/reconcile.js");
    const { resolvePrincipal } = await import("../../src/oauth/resolve.js");
    const url = "https://api.internal/internal/principal/resolve";
    vi.stubEnv("INTERNAL_RESOLVE_URL", `${url}\n`);
    vi.stubEnv("INTERNAL_RECONCILE_SECRET", "s3cr3t\n");
    const profileId = "0190a000-0000-7000-8000-000000000001";
    const fetchMock = vi.fn(async () => Response.json({ profile_id: profileId }));
    vi.stubGlobal("fetch", fetchMock);

    await resolvePrincipal({ external_user_id: "u1", email: "a@corp.io", email_verified: true });

    const [calledUrl, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    const headers = init.headers as Record<string, string>;
    expect(calledUrl).toBe(url);
    expect(headers[SIGNATURE_V2_HEADER]).toBe(
      signRequestV2(
        "s3cr3t",
        "POST",
        RESOLVE_DOOR,
        Number(headers[TIMESTAMP_HEADER]),
        headers[NONCE_HEADER],
        init.body as string,
      ),
    );
  });

  it("serves the connector with the upstream's client secret, or refuses a blank one", async () => {
    const { servableConnector } = await import("../../src/oidc/connector.js");
    const connector = {
      connector_key: "idp",
      issuer: "https://idp.example.com/",
      client_id: "upstream",
      provider_tag: "example_idp",
      verified_email_sub_prefixes: [],
    };
    vi.stubEnv("AUTH_PROVIDER_NAME", "example_idp");
    vi.stubEnv("AS_OIDC_CLIENT_SECRET", "upstream-secret\n");
    expect(servableConnector(connector)).toEqual({
      servable: { connector, clientSecret: "upstream-secret" },
    });
    vi.stubEnv("AS_OIDC_CLIENT_SECRET", " \n");
    expect(servableConnector(connector)).toEqual({
      refused: "AS_OIDC_CLIENT_SECRET is not set",
    });
  });

  it("refuses the connector when AUTH_PROVIDER_NAME is padded, naming the setting and not its value", async () => {
    const { servableConnector } = await import("../../src/oidc/connector.js");
    const connector = {
      connector_key: "idp",
      issuer: "https://idp.example.com/",
      client_id: "upstream",
      provider_tag: "example_idp",
      verified_email_sub_prefixes: [],
    };
    vi.stubEnv("AS_OIDC_CLIENT_SECRET", "upstream-secret");
    for (const padded of ["example_idp\n", " example_idp", " \n"]) {
      vi.stubEnv("AUTH_PROVIDER_NAME", padded);
      expect(servableConnector(connector)).toEqual({
        refused: "AUTH_PROVIDER_NAME has surrounding whitespace",
      });
    }
  });

  it("recognizes the shared MCP client id", async () => {
    const { upstreamPrompt } = await import("../../src/oidc/endpoints.js");
    vi.stubEnv("MCP_CLIENT_ID", "mcp-1\n");
    vi.stubEnv("AS_CLIENTS", '{"mcp-1":["https://remote.example.com/callback"]}');
    const flow = { clientId: "mcp-1", redirectUri: "https://remote.example.com/callback" };
    expect(upstreamPrompt(flow as Parameters<typeof upstreamPrompt>[0])).toBe("login");
    // Any other client on the same address is told apart, so the setting was read as "mcp-1".
    const other = { ...flow, clientId: "ui" };
    expect(upstreamPrompt(other as Parameters<typeof upstreamPrompt>[0])).toBeUndefined();
  });
});
