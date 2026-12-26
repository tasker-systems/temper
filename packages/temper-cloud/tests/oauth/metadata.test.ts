import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { buildAsMetadata, buildAuth0AsMetadata } from "../../src/oauth/metadata.js";

describe("buildAsMetadata", () => {
  it("builds the Temper AS's own metadata, single-slashing every endpoint", () => {
    const meta = buildAsMetadata("https://saml.example.com/");

    expect(meta).toEqual({
      issuer: "https://saml.example.com/",
      authorization_endpoint: "https://saml.example.com/oauth/authorize",
      token_endpoint: "https://saml.example.com/oauth/token",
      registration_endpoint: "https://saml.example.com/oauth/clients",
      jwks_uri: "https://saml.example.com/oauth/jwks",
      scopes_supported: ["openid", "profile", "email", "offline_access"],
      response_types_supported: ["code"],
      grant_types_supported: ["authorization_code", "refresh_token", "client_credentials"],
      code_challenge_methods_supported: ["S256"],
      token_endpoint_auth_methods_supported: ["none", "client_secret_basic", "client_secret_post"],
      client_id_metadata_document_supported: false,
      end_session_endpoint: "https://saml.example.com/oauth/logout",
      temper_end_session_ends_refresh_chain: true,
    });
  });

  // This AS has minted machine tokens since Phase B1, but advertised only two grants — so a
  // conformant client reading this document would conclude M2M was impossible against temper's
  // own issuer, while the Auth0-fronted metadata (below) advertised it correctly.
  it("advertises the client_credentials grant it actually implements", () => {
    const meta = buildAsMetadata("https://saml.example.com");

    expect(meta.grant_types_supported).toContain("client_credentials");
    expect(meta.token_endpoint_auth_methods_supported).toContain("client_secret_post");
    expect(meta.token_endpoint_auth_methods_supported).toContain("client_secret_basic");
  });

  // RFC 8414 §3.3 and the PRM: the protected-resource metadata names `AS_ISSUER` verbatim as its
  // authorization server (`discovery::authorization_server`, temper-mcp-server), and the tokens
  // this AS mints carry `AS_ISSUER` verbatim as `iss` (`mintAccessToken`). The document a client
  // fetches must carry that same string, trailing slash or not, or strict clients abort discovery.
  it.each(["https://saml.example.com", "https://saml.example.com/"])(
    "serves AS_ISSUER verbatim as issuer (%s)",
    (asIssuer) => {
      const meta = buildAsMetadata(asIssuer);

      expect(meta.issuer).toBe(asIssuer);
      expect(meta.authorization_endpoint).toBe("https://saml.example.com/oauth/authorize");
      expect(meta.jwks_uri).toBe("https://saml.example.com/oauth/jwks");
    },
  );

  it("points registration_endpoint at the real DCR handler, not the MCP thin proxy", () => {
    // `/oauth/register` routes to the MCP service's thin Auth0-echo proxy (vercel.json
    // catch-all), which mints no client — a Connect DCR against it cannot persist one. AS mode
    // advertises its own registration door at `/oauth/clients` (api/oauth/clients.ts), while
    // the Auth0-fronted instances keep `/oauth/register` (asserted below). MCP clients on SAML
    // instances DCR through the new door too — its MCP-compat class returns the same
    // pre-registered client_id the proxy did (tests/oauth/register.test.ts).
    const meta = buildAsMetadata("https://saml.example.com/");
    expect(meta.registration_endpoint).toBe("https://saml.example.com/oauth/clients");
    // Vercel Connect reads this flag to decide whether CIMD is available; an absent field is
    // not an honest `no`, so AS mode declares it false while CIMD is unsupported.
    expect(meta.client_id_metadata_document_supported).toBe(false);
  });

  it("advertises offline_access so conformant clients get a refresh token", () => {
    const meta = buildAsMetadata("https://saml.example.com");
    expect(meta.scopes_supported).toContain("offline_access");
  });
});

describe("buildAuth0AsMetadata", () => {
  it("points authorize and token at the instance (proxied), not Auth0 directly", () => {
    const meta = buildAuth0AsMetadata({
      base: "https://temperkb.io",
      audience: "https://api.temperkb.io",
    });

    expect(meta).toEqual({
      issuer: "https://temperkb.io/",
      authorization_endpoint: "https://temperkb.io/oauth/authorize",
      token_endpoint: "https://temperkb.io/oauth/token",
      registration_endpoint: "https://temperkb.io/oauth/register",
      scopes_supported: ["openid", "profile", "email", "offline_access"],
      response_types_supported: ["code"],
      grant_types_supported: ["authorization_code", "refresh_token", "client_credentials"],
      code_challenge_methods_supported: ["S256"],
      resource: "https://api.temperkb.io",
    });
  });

  it("advertises client_credentials for M2M agent principals (Stage 4a)", () => {
    const meta = buildAuth0AsMetadata({
      base: "https://temperkb.io",
      audience: "https://api.temperkb.io",
    });
    expect(meta.grant_types_supported).toContain("client_credentials");
    expect(meta.grant_types_supported).toContain("authorization_code");
    expect(meta.grant_types_supported).toContain("refresh_token");
  });

  // RFC 8414 §3.3: the PRM names `${base}/` as the authorization server, so the document a
  // client fetches from that origin must carry exactly that issuer. Advertising the Auth0 domain
  // here made strict MCP clients (opencode) abort fresh auth with "Issuer mismatch".
  it("advertises the instance as issuer, byte-equal to the PRM's authorization_servers entry", () => {
    const meta = buildAuth0AsMetadata({
      base: "https://temperkb.io",
      audience: "https://api.temperkb.io",
    });
    expect(meta.issuer).toBe("https://temperkb.io/");
  });

  it("trims a trailing slash from base before building the issuer and endpoints", () => {
    const meta = buildAuth0AsMetadata({
      base: "https://temperkb.io/",
      audience: "https://api.temperkb.io",
    });

    expect(meta.issuer).toBe("https://temperkb.io/");
    expect(meta.authorization_endpoint).toBe("https://temperkb.io/oauth/authorize");
    expect(meta.token_endpoint).toBe("https://temperkb.io/oauth/token");
    expect(meta.registration_endpoint).toBe("https://temperkb.io/oauth/register");
  });

  // The temper CLI tells the two documents apart by `jwks_uri` alone (`describes_temper_as` in
  // crates/temper-client/src/discovery.rs): present means the instance issues its own tokens, so
  // the CLI signs in at its endpoints and refreshes only credentials it issued. A `jwks_uri` here
  // would tell every hosted CLI that its credential came from a sign-in server the instance no
  // longer uses: each would be asked to sign in again, and could not refresh after doing so.
  it("carries no jwks_uri, which the CLI reads as the instance issuing its own tokens", () => {
    const fronted = buildAuth0AsMetadata({
      base: "https://temperkb.io",
      audience: "https://api.temperkb.io",
    });
    const own = buildAsMetadata("https://temperkb.io");

    expect(fronted).not.toHaveProperty("jwks_uri");
    expect(own.jwks_uri).toBe("https://temperkb.io/oauth/jwks");
  });
});

describe("handleJwks", () => {
  const originalAsIssuer = process.env.AS_ISSUER;

  beforeEach(() => {
    delete process.env.AS_ISSUER;
  });

  afterEach(() => {
    if (originalAsIssuer === undefined) {
      delete process.env.AS_ISSUER;
    } else {
      process.env.AS_ISSUER = originalAsIssuer;
    }
  });

  it("returns 404 when AS_ISSUER is unset (Auth0 instances host JWKS at Auth0)", async () => {
    const { handleJwks } = await import("../../src/oauth/metadata.js");
    const res = await handleJwks(new Request("https://example.com/oauth/jwks"));

    expect(res.status).toBe(404);
  });
});

describe("handleAuthorizationServer (RFC 8414 §3.1 path-suffixed form)", () => {
  const originalAsIssuer = process.env.AS_ISSUER;
  const originalAuthIssuer = process.env.AUTH_ISSUER;
  const originalMcpBaseUrl = process.env.MCP_BASE_URL;
  const originalAuthAudience = process.env.AUTH_AUDIENCE;

  function requestFor(suffix: string): Request {
    // The route hands the suffix over as a query param because a routes rewrite need not
    // preserve the original path in req.url — the handler must read it there.
    return new Request(
      `https://temper.example.com/api/oauth/authorization-server?issuer_path=${suffix}`,
    );
  }

  beforeEach(() => {
    process.env.AS_ISSUER = "https://temper.example.com";
    process.env.AUTH_ISSUER = "https://tenant.auth0.com";
    process.env.MCP_BASE_URL = "https://temper.example.com";
    process.env.AUTH_AUDIENCE = "https://api.temper.example.com";
  });

  afterEach(() => {
    for (const [name, value] of [
      ["AS_ISSUER", originalAsIssuer],
      ["AUTH_ISSUER", originalAuthIssuer],
      ["MCP_BASE_URL", originalMcpBaseUrl],
      ["AUTH_AUDIENCE", originalAuthAudience],
    ] as const) {
      if (value === undefined) {
        delete process.env[name];
      } else {
        process.env[name] = value;
      }
    }
  });

  it.each(["https://temper.example.com", "https://temper.example.com/"])(
    "serves AS_ISSUER verbatim as the document's issuer (%s)",
    async (asIssuer) => {
      process.env.AS_ISSUER = asIssuer;
      const { handleAuthorizationServer } = await import("../../src/oauth/metadata.js");
      const res = await handleAuthorizationServer(requestFor(""));
      const body = (await res.json()) as { issuer: string };

      expect(res.status).toBe(200);
      expect(body.issuer).toBe(asIssuer);
    },
  );

  it("serves the bare well-known for a pathless issuer (unchanged behavior)", async () => {
    const { handleAuthorizationServer } = await import("../../src/oauth/metadata.js");
    const res = await handleAuthorizationServer(requestFor(""));
    const body = (await res.json()) as { issuer: string };

    expect(res.status).toBe(200);
    expect(res.headers.get("content-type")).toBe("application/json");
    expect(body.issuer).toBe("https://temper.example.com");
  });

  it("serves the matching suffix when the issuer bears a path", async () => {
    process.env.AS_ISSUER = "https://host.example.com/tenants/acme";
    const { handleAuthorizationServer } = await import("../../src/oauth/metadata.js");
    const res = await handleAuthorizationServer(requestFor("tenants/acme"));
    const body = (await res.json()) as { issuer: string };

    expect(res.status).toBe(200);
    expect(body.issuer).toBe("https://host.example.com/tenants/acme");
  });

  it("404s a suffix the pathless issuer never claimed", async () => {
    const { handleAuthorizationServer } = await import("../../src/oauth/metadata.js");
    const res = await handleAuthorizationServer(requestFor("tenants/acme"));

    expect(res.status).toBe(404);
  });

  it("404s every suffix but the issuer's own when the issuer bears a path", async () => {
    process.env.AS_ISSUER = "https://host.example.com/tenants/acme";
    const { handleAuthorizationServer } = await import("../../src/oauth/metadata.js");
    const res = await handleAuthorizationServer(requestFor("tenants/other"));

    expect(res.status).toBe(404);
  });

  // The security-relevant invariant, locked as a table: suffix matching is pure string
  // equality after one searchParams decode and a slash-trim — no path normalization, no
  // case folding, no encoding games. A traversal-shaped or encoded suffix selects nothing
  // but its own equality, so none of these may serve the document.
  it("404s adversarial suffixes — no normalization but the slash-trim (security pass, 2026-08-29)", async () => {
    process.env.AS_ISSUER = "https://host.example.com/tenants/acme";
    const { handleAuthorizationServer } = await import("../../src/oauth/metadata.js");
    for (const suffix of [
      "tenants/Acme", // case
      "tenants/acme/..", // traversal suffix — inert: nothing is resolved
      "%252Ftenants%252Facme", // double-encoded slash decodes once, stays literal %2F
      "tenants//acme", // inner double slash
      "tenants%5Cacme", // backslash is not a separator here
      "tenants%20acme", // percent-encoded space
      "+", // form-encoded space
      "tenants/acme%00", // trailing null byte
      "％2F", // fullwidth slash
    ]) {
      const res = await handleAuthorizationServer(requestFor(suffix));
      expect(res.status, `suffix ${suffix}`).toBe(404);
    }
  });

  it("serves slash-padded aliases of the claimed path (same path, semantically)", async () => {
    process.env.AS_ISSUER = "https://host.example.com/tenants/acme";
    const { handleAuthorizationServer } = await import("../../src/oauth/metadata.js");
    for (const suffix of ["/tenants/acme/", "/tenants/acme", "tenants/acme/"]) {
      const res = await handleAuthorizationServer(requestFor(suffix));
      expect(res.status, `suffix ${suffix}`).toBe(200);
    }
  });

  it("serves the bare well-known in AS mode without any AUTH_* env (?? short-circuits)", async () => {
    delete process.env.AUTH_ISSUER;
    delete process.env.MCP_BASE_URL;
    delete process.env.AUTH_AUDIENCE;
    const { handleAuthorizationServer } = await import("../../src/oauth/metadata.js");
    const res = await handleAuthorizationServer(requestFor(""));
    const body = (await res.json()) as { issuer: string };

    expect(res.status).toBe(200);
    expect(body.issuer).toBe("https://temper.example.com");
  });

  it("serves the instance (MCP_BASE_URL) as issuer on the Auth0 arm, not AUTH_ISSUER", async () => {
    delete process.env.AS_ISSUER;
    // The route no longer reads AUTH_ISSUER at all; unset, it must still serve.
    delete process.env.AUTH_ISSUER;
    const { handleAuthorizationServer } = await import("../../src/oauth/metadata.js");
    const res = await handleAuthorizationServer(requestFor(""));
    const body = (await res.json()) as { issuer: string };

    expect(res.status).toBe(200);
    expect(body.issuer).toBe("https://temper.example.com/");
  });

  // The suffix is derived from MCP_BASE_URL — the issuer this arm serves — not AUTH_ISSUER. A
  // pathless AUTH_ISSUER beside a path-bearing base is the witness: deriving from AUTH_ISSUER
  // would serve the bare well-known and 404 the suffix the advertised issuer implies.
  it("derives the Auth0 arm's well-known suffix from MCP_BASE_URL, not AUTH_ISSUER", async () => {
    delete process.env.AS_ISSUER;
    process.env.MCP_BASE_URL = "https://host.example.com/tenants/acme";
    const { handleAuthorizationServer } = await import("../../src/oauth/metadata.js");

    expect((await handleAuthorizationServer(requestFor(""))).status).toBe(404);
    const res = await handleAuthorizationServer(requestFor("tenants/acme"));
    const body = (await res.json()) as { issuer: string };
    expect(res.status).toBe(200);
    expect(body.issuer).toBe("https://host.example.com/tenants/acme/");
  });

  it("404s suffixed requests on the Auth0 arm (the instance base is pathless)", async () => {
    delete process.env.AS_ISSUER;
    const { handleAuthorizationServer } = await import("../../src/oauth/metadata.js");
    const res = await handleAuthorizationServer(requestFor("tenants/acme"));

    expect(res.status).toBe(404);
  });
});
