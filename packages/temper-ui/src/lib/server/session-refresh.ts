/**
 * Refreshing a session's tokens, once per refresh token.
 *
 * A browser sends several requests at once, all carrying the same session cookie. A provider that
 * rotates refresh tokens (temper's own authorization server does) accepts each one once, so within
 * this server instance those requests share one refresh and its answer. Other instances share no
 * memory: a request there can still present a token that was just spent and be refused. That is why
 * a refusal is not proof that the session is over (`hooks.server.ts`).
 */

import { createHash } from 'node:crypto';
import { isGrantRefused, type OidcTokenResponse, refreshAccessToken } from './oidc';

export type RefreshOutcome =
	/** `expiresAt` is when the new access token expires, in Unix seconds. */
	| { kind: 'refreshed'; tokens: OidcTokenResponse; expiresAt: number }
	/** The provider refused the refresh token. */
	| { kind: 'refused' }
	/** The provider did not answer, or could not. The refresh token may still be good. */
	| { kind: 'unavailable' };

/**
 * How long an answer is reused after it arrives. A request sent before the browser received the
 * renewed cookie still carries the spent token, and presenting that again would be refused.
 */
export const REUSE_MS = 30_000;

interface Refresh {
	outcome: Promise<RefreshOutcome>;
	/** When the answer stops being reused, in Unix milliseconds. Never, while it is awaited. */
	reuseUntil: number;
}

/**
 * Keyed by the hash of the whole refresh token. A refresh token belongs to one session, so only
 * requests that already hold that session's cookie can reach its entry.
 */
const refreshes = new Map<string, Refresh>();

export function refreshOnce(refreshToken: string): Promise<RefreshOutcome> {
	// Swept here rather than by a timer: a suspended instance runs its timers late.
	for (const [key, { reuseUntil }] of refreshes) {
		if (reuseUntil <= Date.now()) refreshes.delete(key);
	}

	const key = createHash('sha256').update(refreshToken).digest('base64url');
	const known = refreshes.get(key);
	if (known) return known.outcome;

	const refresh: Refresh = {
		reuseUntil: Number.POSITIVE_INFINITY,
		outcome: attempt(refreshToken).then((outcome) => {
			// An unavailable provider is asked again by the next request.
			refresh.reuseUntil = outcome.kind === 'unavailable' ? 0 : Date.now() + REUSE_MS;
			return outcome;
		}),
	};
	refreshes.set(key, refresh);
	return refresh.outcome;
}

/** Never rejects: a refusal and a failure are answers. */
async function attempt(refreshToken: string): Promise<RefreshOutcome> {
	try {
		const tokens = await refreshAccessToken(refreshToken);
		return {
			kind: 'refreshed',
			tokens,
			expiresAt: Math.floor(Date.now() / 1000) + tokens.expires_in,
		};
	} catch (err) {
		const kind = isGrantRefused(err) ? 'refused' : 'unavailable';
		console.error(
			`OIDC token refresh ${kind}`,
			err instanceof Error ? `${err.name}: ${err.message}` : String(err),
		);
		return { kind };
	}
}
