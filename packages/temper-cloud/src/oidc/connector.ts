// The active upstream OpenID Connect sign-in connector, read from `kb_oidc_idp`. The row is written
// only through the operator door (`/api/admin/oidc/connectors`); this module only reads it.
import type { NeonClient } from "../db.js";
import { hasSurroundingWhitespace, optionalEnv } from "../oauth/env.js";

/** The `kb_oidc_idp` columns sign-in reads. */
export interface OidcConnector {
  connector_key: string;
  /** The upstream issuer, pinned byte for byte: discovery and every id_token must name exactly it. */
  issuer: string;
  /** The client id this authorization server presents to the upstream provider. */
  client_id: string;
  /** The provider tag upstream subjects resolve under. Must equal `AUTH_PROVIDER_NAME`. */
  provider_tag: string;
  /** `sub` prefixes whose upstream `email_verified` is believed. */
  verified_email_sub_prefixes: string[];
}

/**
 * The active connector, or `null` when none is. At most one row is active (a partial unique index
 * holds it), so this reads that row or nothing.
 */
export async function loadActiveConnector(db: NeonClient): Promise<OidcConnector | null> {
  const rows = await db`
    SELECT connector_key, issuer, client_id, provider_tag, verified_email_sub_prefixes
    FROM kb_oidc_idp
    WHERE is_active
  `;
  return (rows[0] as OidcConnector | undefined) ?? null;
}

/** The upstream client secret's environment variable. It is never stored in the connector row. */
export const CLIENT_SECRET_ENV = "AS_OIDC_CLIENT_SECRET";

/** What a connector needs from the deployment before it may serve a sign-in. */
export interface ServableConnector {
  connector: OidcConnector;
  clientSecret: string;
}

/**
 * The connector together with its client secret, or the reason it may not serve a sign-in. The two
 * answers carry different keys (`servable`, `refused`) so that an `in` check tells them apart even
 * where `strictNullChecks` is off, as it is in Vercel's per-entrypoint type check.
 *
 * Its `provider_tag` must equal this deployment's `AUTH_PROVIDER_NAME`, the provider label
 * temper-api resolves subjects under. A connector whose subjects would resolve under another
 * label would sign members in as new, empty principals, so it is refused rather than served. An
 * unset `AUTH_PROVIDER_NAME` is refused too: there is no default to fall back on. So is one written
 * with surrounding whitespace, because temper-api resolves subjects under the value as written.
 */
export function servableConnector(
  connector: OidcConnector,
): { servable: ServableConnector } | { refused: string } {
  if (hasSurroundingWhitespace("AUTH_PROVIDER_NAME")) {
    return { refused: "AUTH_PROVIDER_NAME has surrounding whitespace" };
  }
  const provider = optionalEnv("AUTH_PROVIDER_NAME");
  if (!provider) {
    return { refused: "AUTH_PROVIDER_NAME is not set" };
  }
  if (provider !== connector.provider_tag) {
    return { refused: "the connector's provider_tag differs from AUTH_PROVIDER_NAME" };
  }
  const clientSecret = optionalEnv(CLIENT_SECRET_ENV);
  if (!clientSecret) {
    return { refused: `${CLIENT_SECRET_ENV} is not set` };
  }
  return { servable: { connector, clientSecret } };
}
