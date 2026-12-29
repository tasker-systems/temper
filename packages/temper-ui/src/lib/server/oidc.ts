/**
 * Provider-agnostic OIDC server-side helpers (Authorization Code + PKCE).
 *
 * Endpoints are resolved at runtime from the issuer's discovery document,
 * fetched by default from `/.well-known/openid-configuration` (or from
 * `OIDC_DISCOVERY_URL` when set — e.g. a Temper AS instance serves RFC 8414
 * metadata at `/.well-known/oauth-authorization-server`), so any OIDC/OAuth
 * provider works — the canonical deployment runs against Auth0, a self-hosted
 * install can point at a Temper AS, Okta, Keycloak, etc. purely through env.
 * Config is read from `OIDC_*` keys with a fallback to the canonical
 * deployment's existing `AUTH0_*` keys (see `resolveOidcConfig`), so
 * temperkb.io keeps working with no env changes.
 *
 * The flow:
 *   1. /auth/login generates state + PKCE verifier, stashes them in a
 *      short-lived cookie, and redirects to `authorizeUrl()`.
 *   2. The provider sends the user back to /auth/callback with `code` + `state`.
 *   3. The callback verifies state, calls `exchangeCode()`, and writes the
 *      session cookie via `lib/server/session.ts`.
 *   4. `hooks.server.ts` refreshes (`session-refresh.ts`, over `refreshAccessToken()`)
 *      when the cached token is within REFRESH_THRESHOLD_SECONDS of expiring.
 *
 * Pure helpers (config resolution, URL building, token decode) live in
 * `oidc-core.ts` and are unit-tested directly; this module owns the env read,
 * the discovery fetch + memoisation, and the public async API.
 */

import { env } from '$env/dynamic/private';
import {
	buildAuthorizeUrl,
	buildEndSessionRevocation,
	buildLogoutUrl,
	decodeIdToken,
	identityClaimsFromTokens,
	type OidcConfig,
	type OidcEndpoints,
	type OidcIdTokenClaims,
	type OidcTokenResponse,
	parseDiscovery,
	resolveOidcConfig,
} from './oidc-core';

export type { OidcIdTokenClaims, OidcTokenResponse };
export { decodeIdToken, identityClaimsFromTokens };

export const REFRESH_THRESHOLD_SECONDS = 60;

/** The longest one request to the provider may take, so a silent provider fails it instead of hanging it. */
const PROVIDER_TIMEOUT_MS = 10_000;

const config: OidcConfig = resolveOidcConfig(env);
export const APP_BASE_URL = env.APP_URL ?? '';
export const OIDC_REDIRECT_URI = `${APP_BASE_URL}/auth/callback`;

/**
 * Memoised discovery lookup. The document is immutable for the lifetime of the
 * server process, so we fetch it once and reuse the promise.
 */
let discoveryPromise: Promise<OidcEndpoints> | null = null;
export function discovery(): Promise<OidcEndpoints> {
	if (!discoveryPromise) {
		const url = config.discoveryUrl ?? `${config.issuer}/.well-known/openid-configuration`;
		discoveryPromise = fetch(url, { signal: AbortSignal.timeout(PROVIDER_TIMEOUT_MS) })
			.then(async (res) => {
				if (!res.ok) {
					throw new Error(`OIDC discovery failed (${res.status}) at ${url}`);
				}
				return parseDiscovery(await res.json());
			})
			.catch((err) => {
				// Don't cache a failed lookup — let the next request retry.
				discoveryPromise = null;
				throw err;
			});
	}
	return discoveryPromise;
}

/**
 * Build the `/authorize` URL for the start of the OIDC flow. `state` is a CSRF
 * token; `codeChallenge` is the SHA-256 hash of the PKCE verifier the caller
 * stores in a cookie until the callback runs.
 */
export async function authorizeUrl(state: string, codeChallenge: string): Promise<string> {
	const { authorization_endpoint } = await discovery();
	return buildAuthorizeUrl(
		authorization_endpoint,
		{ clientId: config.clientId, redirectUri: OIDC_REDIRECT_URI, audience: config.audience },
		state,
		codeChallenge,
	);
}

/**
 * Build the RP-initiated logout URL. The provider redirects the user back to
 * `returnTo` after logout (which must be a registered post-logout redirect URI).
 * `idToken`, when supplied, is passed as `id_token_hint` per the spec.
 */
export async function logoutUrl(returnTo: string, idToken?: string): Promise<string> {
	const { end_session_endpoint } = await discovery();
	return buildLogoutUrl(end_session_endpoint, { clientId: config.clientId, returnTo, idToken });
}

/** How long sign-out waits for the authorization server to end the refresh chain. */
export const END_SESSION_TIMEOUT_MS = 3000;

/**
 * Ask the provider to end the refresh chain `refreshToken` belongs to, when it advertises that it
 * can (temper's own authorization server). Does nothing for any other provider. Throws when the
 * request fails or times out; the error never carries the token.
 */
export async function endRefreshChain(refreshToken: string): Promise<void> {
	const request = buildEndSessionRevocation(await discovery(), config.clientId, refreshToken);
	if (!request) {
		return;
	}
	const res = await fetch(request.url, {
		...request.init,
		signal: AbortSignal.timeout(END_SESSION_TIMEOUT_MS),
	});
	if (!res.ok) {
		throw new Error(`end-session request failed (${res.status})`);
	}
}

/**
 * Exchange the authorization code received at /auth/callback for tokens. The
 * `codeVerifier` must be the plaintext PKCE verifier that produced the
 * `code_challenge` originally sent to /authorize.
 */
export async function exchangeCode(code: string, codeVerifier: string): Promise<OidcTokenResponse> {
	const { token_endpoint } = await discovery();
	return tokenRequest(token_endpoint, {
		grant_type: 'authorization_code',
		client_id: config.clientId,
		...(config.clientSecret ? { client_secret: config.clientSecret } : {}),
		code,
		redirect_uri: OIDC_REDIRECT_URI,
		code_verifier: codeVerifier,
	});
}

/**
 * Use the cached refresh_token to get a fresh access_token + id_token. The
 * provider may rotate the refresh token; the caller must persist whichever one
 * comes back in the response.
 */
export async function refreshAccessToken(refreshToken: string): Promise<OidcTokenResponse> {
	const { token_endpoint } = await discovery();
	return tokenRequest(token_endpoint, {
		grant_type: 'refresh_token',
		client_id: config.clientId,
		...(config.clientSecret ? { client_secret: config.clientSecret } : {}),
		refresh_token: refreshToken,
	});
}

/**
 * The token endpoint answered with an error. `code` is the OAuth `error` it named (RFC 6749 §5.2),
 * or `null` when the body was not an OAuth error. Any other failure of a token request (network,
 * timeout, an unusable success body) is an ordinary error.
 */
export class TokenRequestError extends Error {
	constructor(
		message: string,
		readonly status: number,
		readonly code: string | null,
	) {
		super(message);
		this.name = 'TokenRequestError';
	}
}

/** The errors that say the grant itself is no good, so asking again cannot help. */
const REFUSALS = new Set([
	'invalid_grant',
	'access_denied',
	// Auth0's answer for a blocked user.
	'unauthorized',
	'login_required',
	'interaction_required',
	'consent_required',
	'mfa_required',
]);

/**
 * Whether the provider refused the grant (the code or refresh token), as opposed to failing to
 * answer or refusing this deployment's configuration. Auth0 answers `invalid_grant` with 403 and
 * others with 400, so the named error decides, never the status.
 */
export function isGrantRefused(err: unknown): boolean {
	return err instanceof TokenRequestError && err.code !== null && REFUSALS.has(err.code);
}

function oauthErrorCode(body: string): string | null {
	try {
		const code = (JSON.parse(body) as { error?: unknown } | null)?.error;
		return typeof code === 'string' ? code : null;
	} catch {
		return null;
	}
}

/** How long an access token is used when the provider does not say how long it is good for. */
const UNSTATED_LIFETIME_SECONDS = 5 * 60;

async function tokenRequest(
	endpoint: string,
	body: Record<string, string>,
): Promise<OidcTokenResponse> {
	const res = await fetch(endpoint, {
		method: 'POST',
		headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
		body: new URLSearchParams(body),
		signal: AbortSignal.timeout(PROVIDER_TIMEOUT_MS),
	});
	if (!res.ok) {
		const answer = await res.text().catch(() => '');
		// Bounded: this body is the IdP's, its length is not ours to trust, and the
		// message reaches both the log stream and the exported span (recordException).
		throw new TokenRequestError(
			`OIDC token request failed (${res.status}): ${answer.slice(0, 512)}`,
			res.status,
			oauthErrorCode(answer),
		);
	}
	const tokens = (await res.json().catch(() => null)) as Partial<OidcTokenResponse> | null;
	if (typeof tokens?.access_token !== 'string') {
		// Never the body: it may hold credentials.
		throw new Error('OIDC token request answered without a usable access token');
	}
	// Some providers send the number as a string, and RFC 6749 §5.1 lets one leave it out.
	const seconds = Number.parseInt(String(tokens.expires_in), 10);
	return {
		...(tokens as OidcTokenResponse),
		expires_in: Number.isNaN(seconds) ? UNSTATED_LIFETIME_SECONDS : seconds,
	};
}
