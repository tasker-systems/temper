import { describe, expect, it } from "vitest";
import type { OidcConnector } from "../../src/oidc/connector.js";
import { mapIdTokenToClaims } from "../../src/oidc/upstream.js";

const connector: OidcConnector = {
  connector_key: "upstream",
  issuer: "https://upstream.example.com/",
  client_id: "client",
  provider_tag: "neon_auth",
  verified_email_sub_prefixes: ["google-oauth2|"],
};

const email = "member@example.com";

describe("mapIdTokenToClaims", () => {
  it("passes the sub through unchanged", () => {
    for (const sub of ["google-oauth2|1234", "auth0|abcd", "samlp|x|y"]) {
      expect(mapIdTokenToClaims({ sub, email }, connector).sub).toBe(sub);
    }
  });

  it("believes email_verified only when the upstream asserts it for an allowlisted sub prefix", () => {
    const verified = (sub: string, email_verified: unknown, prefixes = ["google-oauth2|"]) =>
      mapIdTokenToClaims(
        { sub, email, email_verified },
        { ...connector, verified_email_sub_prefixes: prefixes },
      ).email_verified;

    expect(verified("google-oauth2|1234", true)).toBe(true);
    // Absent counts as false, and so does anything but the boolean true.
    expect(verified("google-oauth2|1234", undefined)).toBe(false);
    expect(verified("google-oauth2|1234", false)).toBe(false);
    expect(verified("google-oauth2|1234", "true")).toBe(false);
    // A subject outside the allowlist is never believed, whatever the upstream says.
    expect(verified("auth0|abcd", true)).toBe(false);
    expect(verified("xgoogle-oauth2|1234", true)).toBe(false);
    expect(verified("google-oauth2|1234", true, [])).toBe(false);
    // An empty prefix matches nothing, and any one of several prefixes is enough.
    expect(verified("auth0|abcd", true, [""])).toBe(false);
    expect(verified("google-oauth2|1234", true, ["github|", "google-oauth2|"])).toBe(true);
  });

  it("refuses an id_token without a sub or an email", () => {
    expect(() => mapIdTokenToClaims({ email }, connector)).toThrow(/no sub/);
    expect(() => mapIdTokenToClaims({ sub: "google-oauth2|1" }, connector)).toThrow(/no email/);
  });
});
