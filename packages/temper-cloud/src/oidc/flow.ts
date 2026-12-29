// The OIDC upstream's per-flow secrets on `kb_oauth_flow`: the nonce and PKCE verifier this
// authorization server presents to the upstream provider. Written at /oauth/oidc/login, read at
// /oauth/oidc/callback, and cleared by `bindCodeToFlow` when the flow's code is bound.
import type { NeonClient } from "../db.js";

export interface UpstreamSecrets {
  nonce: string;
  codeVerifier: string;
}

/** The client a flow was started for, and what an answer to that client carries. */
export interface FlowClient {
  clientId: string;
  redirectUri: string;
  /** The `state` the client sent, returned to it unchanged. */
  oauthState: string;
}

/** A stamped flow as the callback reads it: its secrets and the client it was started for. */
export type PendingUpstreamFlow = UpstreamSecrets & FlowClient;

interface FlowClientRow {
  client_id: string;
  redirect_uri: string;
  oauth_state: string;
}

function flowClient(row: FlowClientRow): FlowClient {
  return {
    clientId: row.client_id,
    redirectUri: row.redirect_uri,
    oauthState: row.oauth_state,
  };
}

/** The client a live `pending_oidc` flow was started for, or `null` when there is no such flow. */
export async function readFlowClient(
  db: NeonClient,
  relayState: string,
): Promise<FlowClient | null> {
  const rows = await db`
    SELECT client_id, redirect_uri, oauth_state
    FROM kb_oauth_flow
    WHERE relay_state = ${relayState} AND status = 'pending_oidc' AND expires_at > now()
  `;
  const row = rows[0] as FlowClientRow | undefined;
  return row ? flowClient(row) : null;
}

/**
 * Stamps a fresh nonce and PKCE verifier on a live `pending_oidc` flow and answers the client the
 * flow was started for. Answers `null` when no such flow exists: the relay state is unknown or
 * expired, or the flow is a SAML flow or has already been bound. A second visit replaces the first
 * visit's secrets, so only the newest upstream round trip can complete.
 */
export async function stampUpstreamSecrets(
  db: NeonClient,
  relayState: string,
  secrets: UpstreamSecrets,
): Promise<FlowClient | null> {
  const rows = await db`
    UPDATE kb_oauth_flow
    SET upstream_nonce = ${secrets.nonce}, upstream_code_verifier = ${secrets.codeVerifier}
    WHERE relay_state = ${relayState} AND status = 'pending_oidc' AND expires_at > now()
    RETURNING client_id, redirect_uri, oauth_state
  `;
  const row = rows[0] as FlowClientRow | undefined;
  return row ? flowClient(row) : null;
}

/**
 * A live `pending_oidc` flow's stamped secrets and its client, or `null` when there is no such flow
 * or it was never stamped.
 */
export async function readUpstreamFlow(
  db: NeonClient,
  relayState: string,
): Promise<PendingUpstreamFlow | null> {
  const rows = await db`
    SELECT upstream_nonce, upstream_code_verifier, client_id, redirect_uri, oauth_state
    FROM kb_oauth_flow
    WHERE relay_state = ${relayState} AND status = 'pending_oidc' AND expires_at > now()
      AND upstream_nonce IS NOT NULL AND upstream_code_verifier IS NOT NULL
  `;
  const row = rows[0] as
    | (FlowClientRow & { upstream_nonce: string; upstream_code_verifier: string })
    | undefined;
  return row
    ? {
        nonce: row.upstream_nonce,
        codeVerifier: row.upstream_code_verifier,
        ...flowClient(row),
      }
    : null;
}
